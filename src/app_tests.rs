#![allow(
    clippy::panic_in_result_fn,
    reason = "Assertions intentionally fail integration tests; Result propagates fixture and HTTP setup errors."
)]

use std::{
    collections::HashMap,
    convert::Infallible,
    error::Error,
    fs,
    path::Path,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Path as RoutePath, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response as AxumResponse},
    routing::{get, post},
};
use reqwest::{Client, Response, redirect::Policy};
use serde_json::{Value, json};
use sqlx::{Connection, SqliteConnection, sqlite::SqliteConnectOptions};
use tempfile::TempDir;
use tokio::{
    sync::{Mutex, mpsc},
    task::JoinHandle,
};
use tokio_stream::wrappers::ReceiverStream;
use url::Url;
use uuid::Uuid;

use crate::{
    archive::SevenZip,
    config::{Config, Limits, Paths},
    db::{Database, ItemState, Job, JobState, Step},
    fichier::FichierClient,
    identify::{Candidate, Metadata},
    importer::{self, Conflict, FileVersion, ImportError, Publication, Recovery},
    jellyfin::{Administrator, AdministratorLogin, JellyfinClient, UserToken},
    jobs::JobError,
    media::MediaKind,
    staging,
    storage::{Storage, StorageError, Volume},
    test_support::MockServer,
    web::{AppState, router},
};

const ADMIN_ID: Uuid = Uuid::from_u128(101);
const OTHER_ID: Uuid = Uuid::from_u128(102);
const PASSWORD: &str = "fake-password";

#[derive(Clone, Debug)]
struct MockFile {
    name: String,
    content: Vec<u8>,
    declared_size: Option<u64>,
    failures: usize,
    delay: Duration,
    chunk_delay: Duration,
}

impl MockFile {
    fn new(name: &str, content: &[u8]) -> Self {
        Self {
            name: name.to_owned(),
            content: content.to_vec(),
            declared_size: None,
            failures: 0,
            delay: Duration::ZERO,
            chunk_delay: Duration::ZERO,
        }
    }
}

#[derive(Clone, Debug)]
struct Provider {
    files: Arc<HashMap<String, MockFile>>,
    address: Arc<OnceLock<Url>>,
    transfers: Arc<Mutex<HashMap<String, usize>>>,
    active: Arc<AtomicUsize>,
    maximum: Arc<AtomicUsize>,
}

impl Provider {
    fn new(files: HashMap<String, MockFile>) -> Self {
        Self {
            files: Arc::new(files),
            address: Arc::new(OnceLock::new()),
            transfers: Arc::new(Mutex::new(HashMap::new())),
            active: Arc::new(AtomicUsize::new(0)),
            maximum: Arc::new(AtomicUsize::new(0)),
        }
    }

    async fn start(&self) -> Result<MockServer, Box<dyn Error>> {
        let server = MockServer::start(
            Router::new()
                .route("/file/info.cgi", post(file_info))
                .route("/download/get_token.cgi", post(token))
                .route("/data/{id}", get(download))
                .with_state(self.clone()),
        )
        .await?;
        assert!(self.address.set(server.url.clone()).is_ok());
        Ok(server)
    }

    async fn transfers(&self, id: &str) -> usize {
        self.transfers
            .lock()
            .await
            .get(id)
            .copied()
            .unwrap_or_default()
    }
}

fn provider_id(body: &Value) -> &str {
    body.get("url")
        .and_then(Value::as_str)
        .and_then(|url| url.strip_prefix("https://1fichier.com/?"))
        .unwrap_or_default()
}

async fn file_info(
    State(provider): State<Provider>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    assert_eq!(
        headers
            .get(header::AUTHORIZATION)
            .and_then(|header| header.to_str().ok()),
        Some("Bearer fake-premium-key")
    );
    let Some(file) = provider.files.get(provider_id(&body)) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"status":"KO","message":"not found #469"})),
        );
    };
    (
        StatusCode::OK,
        Json(json!({
            "filename": file.name,
            "size": file.declared_size.unwrap_or_else(|| u64::try_from(file.content.len()).unwrap_or_default()),
            "pass": 0
        })),
    )
}

async fn token(
    State(provider): State<Provider>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    assert_eq!(
        headers
            .get(header::AUTHORIZATION)
            .and_then(|header| header.to_str().ok()),
        Some("Bearer fake-premium-key")
    );
    let id = provider_id(&body);
    assert!(provider.files.contains_key(id));
    let address = provider.address.get().expect("mock server started");
    Json(json!({"status":"OK", "url": format!("{address}data/{id}")}))
}

struct TransferGuard(Arc<AtomicUsize>);

impl Drop for TransferGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn download(
    State(provider): State<Provider>,
    RoutePath(id): RoutePath<String>,
    headers: HeaderMap,
) -> AxumResponse {
    assert!(headers.get(header::AUTHORIZATION).is_none());
    let file = provider.files.get(&id).expect("known mock file");
    let attempt = {
        let mut transfers = provider.transfers.lock().await;
        let attempt = transfers.entry(id).or_default();
        *attempt = attempt.saturating_add(1);
        let attempt = *attempt;
        drop(transfers);
        attempt
    };
    let active = provider
        .active
        .fetch_add(1, Ordering::SeqCst)
        .saturating_add(1);
    let guard = TransferGuard(Arc::clone(&provider.active));
    provider.maximum.fetch_max(active, Ordering::SeqCst);
    if !file.delay.is_zero() {
        tokio::time::sleep(file.delay).await;
    }
    if attempt <= file.failures {
        StatusCode::SERVICE_UNAVAILABLE.into_response()
    } else if file.chunk_delay.is_zero() {
        (StatusCode::OK, file.content.clone()).into_response()
    } else {
        let length = file.content.len().to_string();
        let body = throttled_body(file.content.clone(), file.chunk_delay, guard);
        ([(header::CONTENT_LENGTH, length)], body).into_response()
    }
}

fn throttled_body(content: Vec<u8>, delay: Duration, guard: TransferGuard) -> Body {
    let (sender, receiver) = mpsc::channel::<Result<Bytes, Infallible>>(1);
    drop(tokio::spawn(async move {
        let _guard = guard;
        for chunk in content.chunks(256 * 1024) {
            tokio::time::sleep(delay).await;
            if sender
                .send(Ok(Bytes::copy_from_slice(chunk)))
                .await
                .is_err()
            {
                break;
            }
        }
    }));
    Body::from_stream(ReceiverStream::new(receiver))
}

#[derive(Clone, Debug, Default)]
struct Jellyfin {
    revoked: Arc<AtomicBool>,
    notifications: Arc<Mutex<Vec<String>>>,
    fail_notifications: Arc<AtomicUsize>,
    fail_remote: Arc<AtomicBool>,
    library: Arc<Mutex<HashMap<String, Value>>>,
}

impl Jellyfin {
    async fn start(&self) -> Result<MockServer, Box<dyn Error>> {
        MockServer::start(
            Router::new()
                .route("/Users/AuthenticateByName", post(authenticate))
                .route("/Users/Me", get(current_administrator))
                .route(
                    "/Sessions/Logout",
                    post(|| async { StatusCode::NO_CONTENT }),
                )
                .route("/Items", get(library_search))
                .route("/Items/RemoteSearch/{kind}", post(remote_search))
                .route("/Library/Media/Updated", post(notify))
                .with_state(self.clone()),
        )
        .await
    }
}

fn user(name: &str, id: Uuid, admin: bool) -> Value {
    json!({"Id":id, "Name":name, "Policy":{"IsAdministrator":admin,"IsDisabled":false}})
}

async fn authenticate(Json(body): Json<Value>) -> (StatusCode, Json<Value>) {
    if body.get("Pw").and_then(Value::as_str) != Some(PASSWORD) {
        return (StatusCode::UNAUTHORIZED, Json(json!({})));
    }
    let name = body
        .get("Username")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let user = match name {
        "admin" => user(name, ADMIN_ID, true),
        "other" => user(name, OTHER_ID, true),
        "viewer" => user(name, Uuid::from_u128(103), false),
        _ => return (StatusCode::UNAUTHORIZED, Json(json!({}))),
    };
    (
        StatusCode::OK,
        Json(json!({"AccessToken":format!("fake-token-{name}"),"User":user})),
    )
}

async fn current_administrator(
    State(jellyfin): State<Jellyfin>,
    headers: HeaderMap,
) -> (StatusCode, Json<Value>) {
    match headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    {
        Some("MediaBrowser Token=\"fake-token-admin\"") => {
            (StatusCode::OK, Json(user("admin", ADMIN_ID, true)))
        }
        Some("MediaBrowser Token=\"fake-token-other\"")
            if !jellyfin.revoked.load(Ordering::SeqCst) =>
        {
            (StatusCode::OK, Json(user("other", OTHER_ID, true)))
        }
        _ => (StatusCode::UNAUTHORIZED, Json(json!({}))),
    }
}

async fn library_search(
    State(jellyfin): State<Jellyfin>,
    Query(query): Query<HashMap<String, String>>,
) -> Json<Value> {
    let library = jellyfin.library.lock().await;
    Json(
        query
            .get("SearchTerm")
            .and_then(|title| library.get(title))
            .cloned()
            .unwrap_or_else(|| json!({"Items":[],"TotalRecordCount":0})),
    )
}

async fn remote_search(
    State(jellyfin): State<Jellyfin>,
    RoutePath(kind): RoutePath<String>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    if jellyfin.fail_remote.load(Ordering::SeqCst) {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({})));
    }
    let title = body
        .get("SearchInfo")
        .and_then(|search| search.get("Name"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let year = body
        .get("SearchInfo")
        .and_then(|search| search.get("Year"))
        .and_then(Value::as_u64);
    if title.eq_ignore_ascii_case("video") || title.is_empty() {
        return (StatusCode::OK, Json(json!([])));
    }
    if title.eq_ignore_ascii_case("Dune") && year.is_none() {
        return (
            StatusCode::OK,
            Json(
                json!([{"Name":"Dune","ProductionYear":1984,"ProviderIds":{"Tmdb":"1"}},
                          {"Name":"Dune","ProductionYear":2021,"ProviderIds":{"Tmdb":"2"}}]),
            ),
        );
    }
    let year = year.unwrap_or(if kind == "Series" { 2018 } else { 2021 });
    (
        StatusCode::OK,
        Json(
            json!([{"Name":title, "ProductionYear":year,"ProviderIds":{"Tmdb":format!("{kind}-{title}-{year}")}}]),
        ),
    )
}

async fn notify(State(jellyfin): State<Jellyfin>, Json(body): Json<Value>) -> StatusCode {
    if jellyfin
        .fail_notifications
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
            count.checked_sub(1)
        })
        .is_ok()
    {
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    let path = body
        .pointer("/Updates/0/Path")
        .and_then(Value::as_str)
        .expect("notification path");
    jellyfin.notifications.lock().await.push(path.to_owned());
    StatusCode::NO_CONTENT
}

struct TestApp {
    state: AppState,
    server: MockServer,
    provider: Provider,
    jellyfin: Jellyfin,
    worker: JoinHandle<Result<(), JobError>>,
    _provider_server: MockServer,
    _jellyfin_server: MockServer,
    _temp: TempDir,
    _main: TempDir,
}

impl Drop for TestApp {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

impl TestApp {
    async fn start(files: HashMap<String, MockFile>) -> Result<Self, Box<dyn Error>> {
        Self::start_recovering(files, &[]).await
    }

    async fn start_recovering(
        files: HashMap<String, MockFile>,
        interrupted: &[(&str, bool)],
    ) -> Result<Self, Box<dyn Error>> {
        Self::start_configured(
            files,
            interrupted,
            Limits {
                main_min_free: 0,
                media_min_free: 0,
                concurrent_downloads: 2,
                ..Limits::default()
            },
            0,
        )
        .await
    }

    async fn start_configured(
        files: HashMap<String, MockFile>,
        interrupted: &[(&str, bool)],
        limits: Limits,
        port: u16,
    ) -> Result<Self, Box<dyn Error>> {
        let provider = Provider::new(files);
        let provider_server = provider.start().await?;
        let jellyfin = Jellyfin::default();
        let jellyfin_server = jellyfin.start().await?;
        let temp = tempfile::tempdir()?;
        // Use the project filesystem for download staging when available, so
        // the tests also exercise cross-filesystem copies on typical Linux hosts.
        let main = tempfile::Builder::new()
            .prefix("downfin-test-")
            .tempdir_in("target")
            .or_else(|_| tempfile::tempdir())?;
        let paths = fixture_paths(temp.path(), main.path())?;
        if !interrupted.is_empty() {
            seed_interrupted(&paths, &provider, interrupted).await?;
        }
        let config = Config {
            paths,
            limits,
            listen: ([127, 0, 0, 1], port).into(),
            secure_cookies: false,
            jellyfin: JellyfinClient::new(jellyfin_server.url.as_str(), "fake-service-key", "en")?,
            fichier: FichierClient::local_mock(provider_server.url.clone())?,
            seven_zip: SevenZip::new(std::env::var_os("SEVEN_ZIP").unwrap_or_else(|| "7zz".into())),
        };
        let state = AppState::new(config).await?;
        let jobs = state.jobs.clone();
        let worker = tokio::spawn(async move { jobs.run().await });
        let server = MockServer::start_on_port(router(state.clone()), port).await?;
        Ok(Self {
            state,
            server,
            provider,
            jellyfin,
            worker,
            _provider_server: provider_server,
            _jellyfin_server: jellyfin_server,
            _temp: temp,
            _main: main,
        })
    }

    async fn wait(&self, id: &str, expected: JobState) -> Result<Job, Box<dyn Error>> {
        let source = format!("https://1fichier.com/?{id}");
        let result = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let jobs = [
                    self.state.db.jobs(false).await?,
                    self.state.db.jobs(true).await?,
                ]
                .concat();
                if let Some(job) = jobs.into_iter().find(|job| job.source_url == source) {
                    if job.state == expected {
                        return Ok::<Job, Box<dyn Error + Send + Sync>>(job);
                    }
                    if job.state.terminal() {
                        return Err(
                            format!("job {id} reached {:?}: {:?}", job.state, job.detail).into(),
                        );
                    }
                }
                if self.worker.is_finished() {
                    return Err("scheduler stopped unexpectedly".into());
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        })
        .await;
        match result {
            Ok(result) => result.map_err(|error| error as Box<dyn Error>),
            Err(error) => {
                let jobs = self.state.db.jobs(false).await?;
                Err(format!("{error}; expected {expected:?}; jobs {jobs:?}").into())
            }
        }
    }

    fn browser(&self) -> Result<Browser, Box<dyn Error>> {
        Ok(Browser {
            client: Client::builder()
                .no_proxy()
                .redirect(Policy::none())
                .build()?,
            base: self.server.url.clone(),
            cookie: String::new(),
            csrf: Uuid::nil(),
        })
    }
}

async fn seed_interrupted(
    paths: &Paths,
    provider: &Provider,
    interrupted: &[(&str, bool)],
) -> Result<(), Box<dyn Error>> {
    let db = Database::open(&paths.data).await?;
    let user = Administrator {
        id: ADMIN_ID,
        name: "admin".to_owned(),
    };
    for (id, complete) in interrupted {
        let file = provider.files.get(*id).ok_or("missing mock file")?;
        let size = u64::try_from(file.content.len())?;
        db.enqueue(&user, &[format!("https://1fichier.com/?{id}").parse()?])
            .await?;
        let job = db
            .claim(Step::Download)
            .await?
            .ok_or("missing interrupted claim")?;
        db.info(job.id, &file.name, size, size).await?;
        db.downloading(job.id).await?;
        let folder = staging::ensure_job_dir(&paths.downloads, job.id).await?;
        if *complete {
            fs::write(folder.join(staging::SOURCE), &file.content)?;
        } else {
            fs::write(folder.join(staging::PARTIAL_SOURCE), b"bad")?;
        }
    }
    Ok(())
}

fn fixture_paths(temp: &Path, main: &Path) -> Result<Paths, crate::config::ConfigError> {
    Paths {
        data: temp.join("data"),
        downloads: main.join("downloads"),
        extraction: temp.join("extracted"),
        movies: temp.join("movies"),
        series: temp.join("series"),
    }
    .initialize()
}

struct Browser {
    client: Client,
    base: Url,
    cookie: String,
    csrf: Uuid,
}

impl Browser {
    async fn get(&self, path: &str) -> Result<Response, Box<dyn Error>> {
        Ok(self
            .client
            .get(self.base.join(path)?)
            .header(header::COOKIE, &self.cookie)
            .send()
            .await?)
    }

    async fn form(
        &self,
        path: &str,
        csrf: Uuid,
        fields: &[(&str, &str)],
    ) -> Result<Response, Box<dyn Error>> {
        let encoded = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("csrf", &csrf.to_string())
            .extend_pairs(fields.iter().copied())
            .finish();
        Ok(self
            .client
            .post(self.base.join(path)?)
            .header(header::COOKIE, &self.cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(encoded)
            .send()
            .await?)
    }

    async fn login(&mut self, user: &str) -> Result<Response, Box<dyn Error>> {
        let page = self.get("login").await?;
        assert_eq!(page.status(), StatusCode::OK);
        self.cookie = cookie(&page)?;
        let csrf = form_csrf(&page.text().await?)?;
        let response = self
            .form("login", csrf, &[("username", user), ("password", PASSWORD)])
            .await?;
        if response.status() == StatusCode::SEE_OTHER {
            self.cookie = cookie(&response)?;
            let page = self.get("").await?;
            assert_eq!(page.status(), StatusCode::OK);
            self.csrf = form_csrf(&page.text().await?)?;
        }
        Ok(response)
    }

    async fn submit(&self, links: &str) -> Result<(), Box<dyn Error>> {
        let response = self.form("jobs", self.csrf, &[("links", links)]).await?;
        assert_eq!(
            response.status(),
            StatusCode::SEE_OTHER,
            "{}",
            response.text().await?
        );
        Ok(())
    }
}

fn cookie(response: &Response) -> Result<String, Box<dyn Error>> {
    Ok(response
        .headers()
        .get(header::SET_COOKIE)
        .ok_or("missing cookie")?
        .to_str()?
        .split(';')
        .next()
        .ok_or("invalid cookie")?
        .to_owned())
}

fn form_csrf(html: &str) -> Result<Uuid, Box<dyn Error>> {
    let value = html
        .split_once("name=\"csrf\" value=\"")
        .ok_or("missing CSRF input")?
        .1
        .split_once('"')
        .ok_or("invalid CSRF input")?
        .0;
    Ok(Uuid::parse_str(value)?)
}

#[tokio::test]
async fn administrator_sessions_and_direct_import_survive_transient_provider_failure()
-> Result<(), Box<dyn Error>> {
    let mut movie = MockFile::new("Demo.Movie.2021.1080p.mkv", b"fixture movie");
    movie.failures = 1;
    let app = TestApp::start(HashMap::from([("shared123".to_owned(), movie)])).await?;
    app.jellyfin.fail_notifications.store(1, Ordering::SeqCst);
    let mut browser = app.browser()?;
    assert_eq!(browser.get("").await?.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        browser.login("viewer").await?.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        browser.login("admin").await?.status(),
        StatusCode::SEE_OTHER
    );
    assert!(browser.cookie.starts_with("downfin="));
    let invalid_csrf = browser
        .form(
            "jobs",
            Uuid::nil(),
            &[("links", "https://1fichier.com/?shared123")],
        )
        .await?;
    assert_eq!(invalid_csrf.status(), StatusCode::FORBIDDEN);
    browser
        .submit("https://www.1fichier.com/?shared123&af=123 https://1fichier.com/?shared123")
        .await?;
    let job = app.wait("shared123", JobState::Completed).await?;
    assert_eq!(job.submitter_id, ADMIN_ID);
    assert_eq!(app.provider.transfers("shared123").await, 2);
    let path = app
        .state
        .config
        .paths
        .movies
        .join("Demo Movie (2021)/Demo Movie (2021).mkv");
    assert_eq!(fs::read(&path)?, b"fixture movie");
    assert_eq!(app.state.jobs.staged_sizes(job.id).await?, (0, 0));
    let items = app.state.db.items(job.id).await?;
    assert_eq!(items.len(), 1);
    assert!(
        items
            .first()
            .is_some_and(|item| item.state == ItemState::Imported && item.notification_pending)
    );
    let mut other = app.browser()?;
    assert_eq!(other.login("other").await?.status(), StatusCode::SEE_OTHER);
    let details = other.get(&format!("jobs/{}", job.id)).await?.text().await?;
    assert!(details.contains("Submitted by admin"));
    assert!(details.contains("Retry Jellyfin notification"));
    let response = other
        .form(&format!("jobs/{}/notify", job.id), other.csrf, &[])
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        app.jellyfin.notifications.lock().await.as_slice(),
        [path.to_string_lossy()]
    );
    assert_eq!(fs::read(&path)?, b"fixture movie");
    app.jellyfin.revoked.store(true, Ordering::SeqCst);
    let response = other
        .form(
            "jobs",
            other.csrf,
            &[("links", "https://1fichier.com/?shared123")],
        )
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response
            .headers()
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok()),
        Some("/login")
    );
    let logout = browser.form("logout", browser.csrf, &[]).await?;
    assert_eq!(logout.status(), StatusCode::SEE_OTHER);
    assert_eq!(browser.get("").await?.status(), StatusCode::SEE_OTHER);
    Ok(())
}

#[tokio::test]
async fn duplicate_replacement_rechecks_the_existing_file_version() -> Result<(), Box<dyn Error>> {
    let app = TestApp::start(HashMap::from([(
        "replace123".to_owned(),
        MockFile::new("Demo.Movie.2021.1080p.mp4", b"replacement video"),
    )]))
    .await?;
    let directory = app.state.config.paths.movies.join("Demo Movie (2021)");
    fs::create_dir(&directory)?;
    let existing = directory.join("Demo Movie (2021).mkv");
    fs::write(&existing, b"old movie")?;
    let mut browser = app.browser()?;
    browser.login("admin").await?;
    browser.submit("https://1fichier.com/?replace123").await?;
    let job = app.wait("replace123", JobState::NeedsReview).await?;
    let item = app
        .state
        .db
        .items(job.id)
        .await?
        .into_iter()
        .next()
        .ok_or("missing item")?;
    assert_eq!(item.state, ItemState::Conflict);
    let route = format!("jobs/{}/items/{}/replace", job.id, item.id);
    let first = item.conflict.ok_or("missing conflict")?;
    fs::write(&existing, b"changed old movie")?;
    assert_eq!(
        browser
            .form(&route, browser.csrf, &[("conflict", &first)])
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    app.wait("replace123", JobState::NeedsReview).await?;
    assert_eq!(fs::read(&existing)?, b"changed old movie");
    let item = app
        .state
        .db
        .item(job.id, item.id)
        .await?
        .ok_or("missing item")?;
    let second = item.conflict.ok_or("missing fresh conflict")?;
    assert_ne!(first, second);
    assert_eq!(
        browser
            .form(&route, browser.csrf, &[("conflict", &second)])
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    app.wait("replace123", JobState::Completed).await?;
    assert!(!existing.exists());
    assert_eq!(
        fs::read(directory.join("Demo Movie (2021).mp4"))?,
        b"replacement video"
    );
    assert_eq!(fs::read_dir(&directory)?.count(), 1);
    Ok(())
}

#[tokio::test]
async fn storage_wait_releases_download_slot_and_cancellation_discards_only_staging()
-> Result<(), Box<dyn Error>> {
    let mut enormous = MockFile::new("Enormous.2021.mkv", b"unused");
    enormous.declared_size = Some(1_000_000_000_000_000);
    let mut slow = MockFile::new("Slow.2021.mkv", b"slow transfer");
    slow.delay = Duration::from_secs(5);
    let app = TestApp::start(HashMap::from([
        ("huge123".to_owned(), enormous),
        ("slow123".to_owned(), slow),
        (
            "fast123".to_owned(),
            MockFile::new("Fast.2021.mkv", b"fast transfer"),
        ),
    ]))
    .await?;
    let mut browser = app.browser()?;
    browser.login("admin").await?;
    browser.submit("https://1fichier.com/?huge123 https://1fichier.com/?slow123 https://1fichier.com/?fast123").await?;
    app.wait("huge123", JobState::WaitingForSpace).await?;
    let slow = app.wait("slow123", JobState::Downloading).await?;
    assert_eq!(
        browser
            .form(&format!("jobs/{}/cancel", slow.id), browser.csrf, &[])
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    app.wait("slow123", JobState::Cancelled).await?;
    app.wait("fast123", JobState::Completed).await?;
    assert_eq!(app.provider.transfers("huge123").await, 0);
    assert_eq!(
        browser
            .form(&format!("jobs/{}/discard", slow.id), browser.csrf, &[])
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    assert!(
        app.state
            .db
            .job(slow.id)
            .await?
            .is_some_and(|job| job.staging_discarded)
    );
    assert_eq!(
        fs::read(
            app.state
                .config
                .paths
                .movies
                .join("Fast (2021)/Fast (2021).mkv")
        )?,
        b"fast transfer"
    );
    Ok(())
}

fn zip_fixture(root: &Path, entries: &[&str]) -> Result<MockFile, Box<dyn Error>> {
    let archive = root.join("movie.zip");
    let executable = std::env::var_os("SEVEN_ZIP").unwrap_or_else(|| "7zz".into());
    let output = std::process::Command::new(executable)
        .current_dir(root)
        .args(["a", "-tzip"])
        .arg(&archive)
        .args(entries)
        .output()?;
    assert!(output.status.success());
    Ok(MockFile::new("Movie.zip", &fs::read(archive)?))
}

#[tokio::test]
#[ignore = "requires official 7zz (SEVEN_ZIP or PATH)"]
async fn nested_sample_requires_review_while_movie_imports() -> Result<(), Box<dyn Error>> {
    let fixture = tempfile::tempdir()?;
    let movie = "Example.2021.mkv";
    fs::create_dir_all(fixture.path().join("Bonus/Samples"))?;
    fs::write(fixture.path().join(movie), b"full movie")?;
    let sample = "Bonus/Samples/Example.2021.mkv";
    fs::write(fixture.path().join(sample), b"sample clip")?;
    let app = TestApp::start(HashMap::from([(
        "sample123".to_owned(),
        zip_fixture(fixture.path(), &[sample, movie])?,
    )]))
    .await?;
    let mut browser = app.browser()?;
    browser.login("admin").await?;
    browser.submit("https://1fichier.com/?sample123").await?;
    let job = app.wait("sample123", JobState::NeedsReview).await?;
    let items = app.state.db.items(job.id).await?;
    let extra = items
        .iter()
        .find(|item| item.entry_path.as_deref() == Some(sample))
        .ok_or("missing sample")?;
    assert_eq!(extra.state, ItemState::NeedsReview);
    assert!(
        extra
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("sample"))
    );
    let parsed: crate::media::ParsedMedia =
        serde_json::from_str(extra.parsed.as_deref().ok_or("missing parsed sample")?)?;
    assert_eq!(
        parsed.review,
        Some(crate::media::ReviewReason::ExtraOrCollection)
    );
    assert!(
        items
            .iter()
            .any(|item| item.entry_path.as_deref() == Some(movie)
                && item.state == ItemState::Imported)
    );
    assert_eq!(
        fs::read(
            app.state
                .config
                .paths
                .movies
                .join("Example (2021)/Example (2021).mkv")
        )?,
        b"full movie"
    );
    assert_eq!(
        browser
            .form(
                &format!("jobs/{}/items/{}/skip", job.id, extra.id),
                browser.csrf,
                &[]
            )
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    app.wait("sample123", JobState::Completed).await?;
    Ok(())
}

#[tokio::test]
async fn local_metadata_survives_remote_errors_and_ambiguity_requires_review()
-> Result<(), Box<dyn Error>> {
    let app = TestApp::start(HashMap::from([
        (
            "local123".to_owned(),
            MockFile::new("Local.2021.mkv", b"local movie"),
        ),
        (
            "ambig123".to_owned(),
            MockFile::new("Remake.1080p.mkv", b"ambiguous movie"),
        ),
        (
            "unknown123".to_owned(),
            MockFile::new("Unknown.Title.2021.mkv", b"unknown movie"),
        ),
    ]))
    .await?;
    let directory = app.state.config.paths.movies.join("Existing Local Folder");
    fs::create_dir(&directory)?;
    app.jellyfin.library.lock().await.extend([
        ("Local".to_owned(), json!({"Items":[{"Id": Uuid::new_v4(), "Name":"Local", "Type":"Movie", "ProductionYear":2021,"Path":directory}], "TotalRecordCount":1})),
        ("Remake".to_owned(), json!({"Items":[{"Id":Uuid::new_v4(),"Name":"Remake","Type":"Movie","ProductionYear":1984},{"Id":Uuid::new_v4(),"Name":"Remake","Type":"Movie","ProductionYear":2021}],"TotalRecordCount":2})),
    ]);
    app.jellyfin.fail_remote.store(true, Ordering::SeqCst);
    let mut browser = app.browser()?;
    browser.login("admin").await?;
    browser.submit("https://1fichier.com/?local123 https://1fichier.com/?ambig123 https://1fichier.com/?unknown123").await?;
    app.wait("local123", JobState::Completed).await?;
    assert_eq!(
        fs::read(directory.join("Local (2021).mkv"))?,
        b"local movie"
    );
    let ambiguous = app.wait("ambig123", JobState::NeedsReview).await?;
    let html = browser
        .get(&format!(
            "jobs/{}/items/{}",
            ambiguous.id,
            app.state
                .db
                .items(ambiguous.id)
                .await?
                .first()
                .ok_or("missing item")?
                .id
        ))
        .await?
        .text()
        .await?;
    assert!(html.contains("Remake (1984)") && html.contains("Remake (2021)"));
    app.wait("unknown123", JobState::NeedsReview).await?;
    Ok(())
}

#[tokio::test]
async fn yearless_local_match_still_checks_for_remote_remakes() -> Result<(), Box<dyn Error>> {
    let app = TestApp::start(HashMap::from([(
        "remake123".to_owned(),
        MockFile::new("Dune.1080p.mkv", b"ambiguous movie"),
    )]))
    .await?;
    app.jellyfin.library.lock().await.insert("Dune".to_owned(), json!({
        "Items":[{"Id":Uuid::new_v4(),"Name":"Dune","Type":"Movie","ProductionYear":2021,"ProviderIds":{"Tmdb":"2"}}],"TotalRecordCount":1
    }));
    let mut browser = app.browser()?;
    browser.login("admin").await?;
    browser.submit("https://1fichier.com/?remake123").await?;
    let job = app.wait("remake123", JobState::NeedsReview).await?;
    let items = app.state.db.items(job.id).await?;
    let item = items.first().ok_or("missing item")?;
    let candidates: Vec<Candidate> =
        serde_json::from_str(item.candidates.as_deref().ok_or("missing matches")?)?;
    assert_eq!(candidates.len(), 2);
    Ok(())
}

#[tokio::test]
#[ignore = "requires official 7zz (SEVEN_ZIP or PATH)"]
async fn downloaded_archive_has_priority_and_resumes_after_storage_wait()
-> Result<(), Box<dyn Error>> {
    const VIDEO_SIZE: u64 = 64 * 1024 * 1024;
    let fixture = tempfile::tempdir()?;
    let file = "Expanded.2021.mkv";
    fs::File::create(fixture.path().join(file))?.set_len(VIDEO_SIZE)?;
    let app = TestApp::start(HashMap::from([
        (
            "expanded123".to_owned(),
            zip_fixture(fixture.path(), &[file])?,
        ),
        (
            "new123".to_owned(),
            MockFile::new("New.2021.mkv", b"new job"),
        ),
    ]))
    .await?;
    let storage = app.state.jobs.test_storage();
    let media = storage
        .snapshot()?
        .into_iter()
        .find(|disk| disk.label.contains("Media extraction"))
        .ok_or("missing media volume")?;
    let competing = Uuid::new_v4();
    // Reserve capacity through the same accounting used by download workers;
    // leave room for the compressed archive but not its extracted video.
    storage.reserve(
        competing,
        &[(
            Volume::Extraction,
            media
                .free
                .checked_sub(VIDEO_SIZE / 2)
                .ok_or("insufficient test capacity")?,
        )],
    )?;
    let mut browser = app.browser()?;
    browser.login("admin").await?;
    browser.submit("https://1fichier.com/?expanded123").await?;
    let job = app.wait("expanded123", JobState::WaitingForSpace).await?;
    assert_eq!(job.step, Step::Extract);
    assert_eq!(app.provider.transfers("expanded123").await, 1);
    browser.submit("https://1fichier.com/?new123").await?;
    app.wait("new123", JobState::WaitingForSpace).await?;
    assert_eq!(app.provider.transfers("new123").await, 0);
    storage.release(competing)?;
    app.wait("expanded123", JobState::Completed).await?;
    app.wait("new123", JobState::Completed).await?;
    assert_eq!(app.provider.transfers("expanded123").await, 1);
    assert_eq!(
        fs::metadata(
            app.state
                .config
                .paths
                .movies
                .join("Expanded (2021)/Expanded (2021).mkv")
        )?
        .len(),
        VIDEO_SIZE
    );
    Ok(())
}

fn encrypted_fixture() -> Result<MockFile, Box<dyn Error>> {
    let fixture = tempfile::tempdir()?;
    let first = "Demo.Show.S01E01.1080p.mkv";
    let second = "Demo.Show.S01E02.1080p.mkv";
    let third = "Video.S01E03.1080p.mkv";
    fs::write(fixture.path().join(first), b"episode one")?;
    fs::write(fixture.path().join(second), b"episode two")?;
    fs::write(fixture.path().join(third), b"episode three")?;
    let archive = fixture.path().join("season.7z");
    let executable = std::env::var_os("SEVEN_ZIP").unwrap_or_else(|| "7zz".into());
    let output = std::process::Command::new(executable)
        .current_dir(fixture.path())
        .args(["a", "-t7z", "-ms=on", "-mhe=on", "-pfixture-key"])
        .arg(&archive)
        .args([first, second, third])
        .output()?;
    assert!(output.status.success());
    Ok(MockFile::new("Season.7z", &fs::read(archive)?))
}

#[tokio::test]
#[ignore = "requires official 7zz (SEVEN_ZIP or PATH)"]
async fn encrypted_archive_imports_confident_episodes_before_manual_review()
-> Result<(), Box<dyn Error>> {
    let app = TestApp::start(HashMap::from([(
        "season123".to_owned(),
        encrypted_fixture()?,
    )]))
    .await?;
    let mut browser = app.browser()?;
    browser.login("admin").await?;
    browser.submit("https://1fichier.com/?season123").await?;
    let job = app.wait("season123", JobState::WaitingForPassword).await?;
    let password_route = format!("jobs/{}/password", job.id);
    assert_eq!(
        browser
            .form(&password_route, browser.csrf, &[("password", "wrong")])
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    app.wait("season123", JobState::WaitingForPassword).await?;
    assert_eq!(
        browser
            .form(
                &password_route,
                browser.csrf,
                &[("password", "fixture-key")]
            )
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    app.wait("season123", JobState::NeedsReview).await?;
    let series = app
        .state
        .config
        .paths
        .series
        .join("Demo Show (2018)/Season 01");
    assert_eq!(
        fs::read(series.join("Demo Show - S01E01.mkv"))?,
        b"episode one"
    );
    assert_eq!(
        fs::read(series.join("Demo Show - S01E02.mkv"))?,
        b"episode two"
    );
    let item = app
        .state
        .db
        .items(job.id)
        .await?
        .into_iter()
        .find(|item| item.state == ItemState::NeedsReview)
        .ok_or("missing review item")?;
    let route = format!("jobs/{}/items/{}", job.id, item.id);
    assert!(
        browser
            .get(&route)
            .await?
            .text()
            .await?
            .contains("Identify media")
    );
    let fields = [
        ("candidate", ""),
        ("kind", "episode"),
        ("title", "Demo Show"),
        ("year", "2018"),
        ("season", "1"),
        ("episode", "3"),
        ("episode_title", "Third Chapter"),
        ("filename", ""),
    ];
    let preview = browser
        .form(&format!("{route}/preview"), browser.csrf, &fields)
        .await?;
    assert_eq!(
        preview.status(),
        StatusCode::OK,
        "{}",
        preview.text().await?
    );
    assert_eq!(
        browser
            .form(&format!("{route}/confirm"), browser.csrf, &fields)
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    app.wait("season123", JobState::Completed).await?;
    assert_eq!(
        fs::read(series.join("Demo Show - S01E03 - Third Chapter.mkv"))?,
        b"episode three"
    );
    assert_eq!(app.provider.transfers("season123").await, 1);
    assert_eq!(app.state.jobs.staged_sizes(job.id).await?, (0, 0));
    Ok(())
}

#[tokio::test]
async fn database_claims_jobs_once_and_recovers_interrupted_steps() -> Result<(), Box<dyn Error>> {
    let temp = tempfile::tempdir()?;
    let db = Database::open(temp.path()).await?;
    assert!(matches!(
        Database::open(temp.path()).await,
        Err(crate::db::DbError::Locked)
    ));
    let user = Administrator {
        id: ADMIN_ID,
        name: "admin".to_owned(),
    };
    let links = ["https://1fichier.com/?recover123".parse()?];
    assert_eq!(db.enqueue(&user, &links).await?, 1);
    let (a, b) = tokio::try_join!(db.claim(Step::Download), db.claim(Step::Download))?;
    assert_ne!(a.is_some(), b.is_some());
    let job = a.or(b).ok_or("missing job")?;
    db.info(job.id, "Demo.Movie.mkv", 10, 10).await?;
    db.downloading(job.id).await?;
    drop(db);
    let db = Database::open(temp.path()).await?;
    db.recover_jobs().await?;
    let recovered = db
        .claim(Step::Download)
        .await?
        .ok_or("missing recovered job")?;
    assert_eq!(recovered.id, job.id);
    assert_eq!(recovered.download_size, Some(10));
    assert_eq!(recovered.state, JobState::Resolving);

    let options = SqliteConnectOptions::new().filename(temp.path().join("downfin.sqlite3"));
    let mut connection = SqliteConnection::connect_with(&options).await?;
    let transaction = connection.begin_with("BEGIN IMMEDIATE").await?;
    assert!(
        tokio::time::timeout(Duration::from_secs(2), db.claim(Step::Import))
            .await??
            .is_none(),
        "an idle stage should not wait for SQLite's write lock"
    );
    transaction.rollback().await?;
    Ok(())
}

#[test]
fn reservations_coordinate_and_publication_restores_interrupted_replacements()
-> Result<(), Box<dyn Error>> {
    let temp = tempfile::tempdir()?;
    let paths = fixture_paths(temp.path(), temp.path())?;
    let limits = Limits {
        main_min_free: 0,
        media_min_free: 0,
        ..Limits::default()
    };
    let storage = Storage::new(&paths, &limits)?;
    let disk = storage
        .snapshot()?
        .into_iter()
        .next()
        .ok_or("missing disk")?;
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    let amount = disk.free.saturating_mul(3).saturating_div(4);
    storage.reserve(first, &[(Volume::Downloads, amount)])?;
    assert!(matches!(
        storage.reserve(second, &[(Volume::Extraction, amount)]),
        Err(StorageError::Waiting { .. })
    ));
    storage.release(first)?;
    storage.reserve(second, &[(Volume::Extraction, amount)])?;
    storage.release(second)?;
    assert!(matches!(
        storage.reserve_processing(first, &[(Volume::Extraction, u64::MAX)]),
        Err(StorageError::Waiting { .. })
    ));
    storage.reserve(second, &[(Volume::Downloads, 1)])?;
    storage.release(first)?;
    storage.release(second)?;
    let incoming = staging::job_dir(&paths.downloads, first);
    fs::create_dir(&incoming)?;
    let incoming = incoming.join(staging::SOURCE);
    fs::write(&incoming, b"new data")?;
    let old = paths.movies.join("old.mkv");
    fs::write(&old, b"old data")?;
    let destination = paths.movies.join("new.mp4");
    let old_version = FileVersion::at(&old)?.ok_or("old file missing")?;
    let publication = Publication::new(
        first,
        incoming.clone(),
        destination.clone(),
        8,
        Some(Conflict {
            path: old.clone(),
            version: old_version,
        }),
    )?;
    let backup = publication.backup.as_ref().ok_or("missing backup")?;
    fs::rename(&old, backup)?;
    assert_eq!(publication.recover(&paths)?, Recovery::Prepared);
    assert_eq!(fs::read(&old)?, b"old data");
    assert_eq!(fs::read(&incoming)?, b"new data");
    publication.publish(&paths)?;
    assert_eq!(publication.recover(&paths)?, Recovery::Published);
    assert_eq!(fs::read(backup)?, b"old data");
    publication.cleanup(&paths)?;
    assert_eq!(fs::read(destination)?, b"new data");
    assert!(!old.exists());
    assert!(!backup.exists());
    Ok(())
}

#[tokio::test]
async fn restarted_workers_reuse_complete_downloads_and_restart_partial_transfers()
-> Result<(), Box<dyn Error>> {
    let app = TestApp::start_recovering(
        HashMap::from([
            (
                "ready123".to_owned(),
                MockFile::new("Recovered.2021.mkv", b"validated download"),
            ),
            (
                "partial123".to_owned(),
                MockFile::new("Restarted.2021.mkv", b"fresh download"),
            ),
        ]),
        &[("ready123", true), ("partial123", false)],
    )
    .await?;
    let complete = app.wait("ready123", JobState::Completed).await?;
    let partial = app.wait("partial123", JobState::Completed).await?;
    assert_eq!(app.provider.transfers("ready123").await, 0);
    assert_eq!(app.provider.transfers("partial123").await, 1);
    let movies = &app.state.config.paths.movies;
    assert_eq!(
        fs::read(movies.join("Recovered (2021)/Recovered (2021).mkv"))?,
        b"validated download"
    );
    assert_eq!(
        fs::read(movies.join("Restarted (2021)/Restarted (2021).mkv"))?,
        b"fresh download"
    );
    assert_eq!(app.state.jobs.staged_sizes(complete.id).await?, (0, 0));
    assert_eq!(app.state.jobs.staged_sizes(partial.id).await?, (0, 0));
    Ok(())
}

#[tokio::test]
async fn concurrent_downloads_are_bounded_by_the_configured_slots() -> Result<(), Box<dyn Error>> {
    let mut files = HashMap::new();
    for (id, title) in [
        ("movie123", "First"),
        ("movie456", "Second"),
        ("movie789", "Third"),
    ] {
        let mut file = MockFile::new(&format!("{title}.2021.mkv"), b"fixture movie");
        file.delay = Duration::from_millis(750);
        files.insert(id.to_owned(), file);
    }
    let app = TestApp::start(files).await?;
    let mut browser = app.browser()?;
    browser.login("admin").await?;
    browser.submit("https://1fichier.com/?movie123 https://1fichier.com/?movie456 https://1fichier.com/?movie789").await?;
    for id in ["movie123", "movie456", "movie789"] {
        app.wait(id, JobState::Completed).await?;
    }
    assert_eq!(app.provider.maximum.load(Ordering::SeqCst), 2);
    Ok(())
}

#[tokio::test]
async fn concurrent_downloads_share_the_download_rate_limit() -> Result<(), Box<dyn Error>> {
    let mut files = HashMap::new();
    for (id, name) in [("paced123", "First"), ("paced456", "Second")] {
        let mut file = MockFile::new(&format!("{name}.2021.mkv"), &vec![7; 1024 * 1024]);
        file.chunk_delay = Duration::from_millis(100);
        files.insert(id.to_owned(), file);
    }
    let app = TestApp::start_configured(
        files,
        &[],
        Limits {
            main_min_free: 0,
            media_min_free: 0,
            concurrent_downloads: 2,
            max_download_bytes_per_second: 512 * 1024,
            ..Limits::default()
        },
        0,
    )
    .await?;
    let mut browser = app.browser()?;
    browser.login("admin").await?;
    let started = std::time::Instant::now();
    browser
        .submit("https://1fichier.com/?paced123 https://1fichier.com/?paced456")
        .await?;
    for id in ["paced123", "paced456"] {
        let job = app.wait(id, JobState::Completed).await?;
        assert_eq!(job.downloaded_bytes, 1024 * 1024);
        assert_eq!(app.provider.transfers(id).await, 1);
    }
    assert_eq!(app.provider.maximum.load(Ordering::SeqCst), 2);
    assert!(
        started.elapsed() >= Duration::from_secs(4),
        "both downloads exceeded the shared rate limit"
    );
    Ok(())
}

#[tokio::test]
async fn temporary_database_lock_does_not_restart_an_active_download() -> Result<(), Box<dyn Error>>
{
    let mut file = MockFile::new("Locked.Movie.2021.mkv", &vec![7; 2 * 1024 * 1024]);
    file.chunk_delay = Duration::from_millis(300);
    let app = TestApp::start(HashMap::from([("locked123".to_owned(), file)])).await?;
    let mut browser = app.browser()?;
    browser.login("admin").await?;
    browser.submit("https://1fichier.com/?locked123").await?;
    app.wait("locked123", JobState::Downloading).await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while app.provider.transfers("locked123").await == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;

    // Simulate a competing writer holding SQLite's lock beyond the busy timeout.
    let options =
        SqliteConnectOptions::new().filename(app.state.config.paths.data.join("downfin.sqlite3"));
    let mut connection = SqliteConnection::connect_with(&options).await?;
    let transaction = connection.begin_with("BEGIN IMMEDIATE").await?;
    tokio::time::sleep(Duration::from_secs(12)).await;
    assert!(
        !app.worker.is_finished(),
        "scheduler exited while SQLite was busy"
    );
    let response = tokio::time::timeout(Duration::from_secs(2), browser.get("live")).await??;
    assert_eq!(response.status(), StatusCode::OK);
    // The transfer reached disk even though the database could not commit the
    // completion state. The signed-in dashboard must still report its progress.
    assert!(response.text().await?.contains("value=\"100\" max=\"100\""));
    assert_eq!(
        app.state
            .db
            .jobs(false)
            .await?
            .first()
            .ok_or("missing active job")?
            .downloaded_bytes,
        0
    );
    transaction.rollback().await?;

    let job = app.wait("locked123", JobState::Completed).await?;
    assert_eq!(
        job.downloaded_bytes,
        job.download_size.ok_or("missing download size")?
    );
    assert_eq!(app.provider.transfers("locked123").await, 1);
    assert_eq!(browser.get("").await?.status(), StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn ambiguous_matches_can_be_searched_confirmed_and_remembered() -> Result<(), Box<dyn Error>>
{
    let app = TestApp::start(HashMap::from([
        (
            "dune123".to_owned(),
            MockFile::new("Dune.1080p.mkv", b"chosen movie"),
        ),
        (
            "dune456".to_owned(),
            MockFile::new("Dune.1080p.mp4", b"duplicate movie"),
        ),
    ]))
    .await?;
    let mut browser = app.browser()?;
    browser.login("admin").await?;
    browser.submit("https://1fichier.com/?dune123").await?;
    let job = app.wait("dune123", JobState::NeedsReview).await?;
    let item = app
        .state
        .db
        .items(job.id)
        .await?
        .into_iter()
        .next()
        .ok_or("missing item")?;
    let route = format!("jobs/{}/items/{}", job.id, item.id);
    let html = browser.get(&route).await?.text().await?;
    assert!(html.contains("Dune (1984)") && html.contains("Dune (2021)"));
    let search = browser
        .form(
            &format!("{route}/search"),
            browser.csrf,
            &[("kind", "movie"), ("title", "Dune"), ("year", "2021")],
        )
        .await?;
    assert_eq!(search.status(), StatusCode::SEE_OTHER);
    let item = app
        .state
        .db
        .item(job.id, item.id)
        .await?
        .ok_or("missing updated item")?;
    let candidates: Vec<Candidate> =
        serde_json::from_str(item.candidates.as_deref().ok_or("missing candidates")?)?;
    assert_eq!(candidates.len(), 1);
    let candidate = serde_json::to_string(candidates.first().ok_or("missing selected candidate")?)?;
    let select = browser.get(&format!("{route}?candidate=0")).await?;
    assert_eq!(select.status(), StatusCode::OK);
    let fields = [
        ("candidate", candidate.as_str()),
        ("kind", "movie"),
        ("title", "Dune"),
        ("year", "2021"),
    ];
    let response = browser
        .form(&format!("{route}/confirm"), browser.csrf, &fields)
        .await?;
    assert_eq!(
        response.status(),
        StatusCode::SEE_OTHER,
        "{}",
        response.text().await?
    );
    app.wait("dune123", JobState::Completed).await?;
    app.jellyfin.fail_remote.store(true, Ordering::SeqCst);
    browser.submit("https://1fichier.com/?dune456").await?;
    let duplicate = app.wait("dune456", JobState::NeedsReview).await?;
    let item = app
        .state
        .db
        .items(duplicate.id)
        .await?
        .into_iter()
        .next()
        .ok_or("missing duplicate")?;
    assert_eq!(item.state, ItemState::Conflict);
    let skip = browser
        .form(
            &format!("jobs/{}/items/{}/skip", duplicate.id, item.id),
            browser.csrf,
            &[],
        )
        .await?;
    assert_eq!(skip.status(), StatusCode::SEE_OTHER);
    app.wait("dune456", JobState::Completed).await?;
    let directory = app.state.config.paths.movies.join("Dune (2021)");
    assert_eq!(
        fs::read(directory.join("Dune (2021).mkv"))?,
        b"chosen movie"
    );
    assert!(!directory.join("Dune (2021).mp4").exists());
    Ok(())
}

#[tokio::test]
async fn expired_sessions_cannot_be_loaded() -> Result<(), Box<dyn Error>> {
    let temp = tempfile::tempdir()?;
    let db = Database::open(temp.path()).await?;
    let login = AdministratorLogin {
        user: Administrator {
            id: ADMIN_ID,
            name: "admin".to_owned(),
        },
        token: UserToken::parse("fake-expired-token".to_owned())?,
    };
    let session = db.create_session(&login, Duration::ZERO).await?;
    assert!(db.session(session.id).await?.is_none());
    assert!(!format!("{session:?}").contains("fake-expired-token"));
    Ok(())
}

#[test]
fn destination_creation_rejects_symlink_traversal_and_preserves_the_original_extension()
-> Result<(), Box<dyn Error>> {
    let temp = tempfile::tempdir()?;
    let paths = fixture_paths(temp.path(), temp.path())?;
    let metadata = Metadata::new(
        Candidate::manual(MediaKind::Movie, "A/B: C".to_owned(), 2021),
        None,
        None,
    )?;
    let destination = importer::destination(&paths, &metadata, "Original.MKV")?;
    assert_eq!(
        destination.path,
        paths.movies.join("A B C (2021)/A B C (2021).MKV")
    );
    let outside = temp.path().join("outside");
    fs::create_dir(&outside)?;
    std::os::unix::fs::symlink(&outside, destination.parent()?)?;
    assert!(matches!(
        importer::destination(&paths, &metadata, "Original.MKV"),
        Err(ImportError::UnsafePath)
    ));
    assert!(matches!(
        importer::prepare_directory(&paths, &destination),
        Err(ImportError::UnsafePath)
    ));
    assert!(matches!(
        importer::create_temporary(&paths, &destination, Uuid::new_v4()),
        Err(ImportError::UnsafePath)
    ));
    assert_eq!(fs::read_dir(outside)?.count(), 0);
    Ok(())
}

#[test]
fn storage_reserve_includes_the_filesystem_free_space_floor() -> Result<(), Box<dyn Error>> {
    let temp = tempfile::tempdir()?;
    let paths = fixture_paths(temp.path(), temp.path())?;
    let disk = Storage::new(
        &paths,
        &Limits {
            main_min_free: 0,
            media_min_free: 0,
            ..Limits::default()
        },
    )?
    .snapshot()?
    .into_iter()
    .next()
    .ok_or("missing disk")?;
    let limits = Limits {
        main_min_free: disk.total,
        media_min_free: 0,
        ..Limits::default()
    };
    let storage = Storage::new(&paths, &limits)?;
    assert!(matches!(
        storage.reserve(Uuid::new_v4(), &[(Volume::Downloads, 1)]),
        Err(StorageError::Waiting { .. })
    ));
    assert!(matches!(
        storage.reserve(Uuid::new_v4(), &[(Volume::Extraction, 1)]),
        Err(StorageError::Waiting { .. })
    ));
    assert_eq!(
        Limits::default().main_min_free,
        crate::config::MAIN_FREE_FLOOR
    );
    Ok(())
}

fn browser_demo_files() -> Result<HashMap<String, MockFile>, Box<dyn Error>> {
    let mut enormous = MockFile::new("Large.Season.7z", b"fixture");
    enormous.declared_size = Some(1_000_000_000_000_000);
    let mut retry = MockFile::new("Retry.Example.2022.mkv", b"fixture");
    retry.failures = 1;
    let mut files = HashMap::from([
        (
            "movie101".to_owned(),
            MockFile::new("Example.Movie.2021.1080p.mkv", b"synthetic movie"),
        ),
        (
            "dup101".to_owned(),
            MockFile::new("Example.Movie.2021.1080p.mp4", b"synthetic replacement"),
        ),
        (
            "match101".to_owned(),
            MockFile::new("Dune.1080p.mkv", b"synthetic ambiguous movie"),
        ),
        ("archive101".to_owned(), encrypted_fixture()?),
        ("space101".to_owned(), enormous),
        (
            "broken101".to_owned(),
            MockFile::new("Broken.Archive.7z", b"corrupt synthetic archive"),
        ),
        ("retry101".to_owned(), retry),
        (
            "video202".to_owned(),
            MockFile::new("Another.Movie.2020.mkv", b"synthetic new movie"),
        ),
    ]);
    for (id, name) in [
        ("slow101", "Slow.Movie.One.2022.mkv"),
        ("slow102", "Slow.Movie.Two.2022.mkv"),
        ("slow103", "Slow.Movie.Three.2022.mkv"),
        ("slow104", "Slow.Movie.Four.2022.mkv"),
    ] {
        let mut file = MockFile::new(name, &[]);
        file.content = vec![b'x'; 8 * 1024 * 1024];
        file.chunk_delay = Duration::from_millis(650);
        files.insert(id.to_owned(), file);
    }
    Ok(files)
}

async fn seed_browser_demo(app: &TestApp) -> Result<(), Box<dyn Error>> {
    let admin = Administrator {
        id: ADMIN_ID,
        name: "admin".to_owned(),
    };
    app.state
        .db
        .enqueue(&admin, &["https://1fichier.com/?movie101".parse()?])
        .await?;
    app.state.jobs.wake();
    app.wait("movie101", JobState::Completed).await?;
    let scenarios = [
        ("dup101", JobState::NeedsReview),
        ("match101", JobState::NeedsReview),
        ("archive101", JobState::WaitingForPassword),
        ("space101", JobState::WaitingForSpace),
        ("broken101", JobState::Failed),
    ];
    let links = scenarios
        .iter()
        .map(|(id, _)| format!("https://1fichier.com/?{id}").parse())
        .collect::<Result<Vec<_>, _>>()?;
    app.state.db.enqueue(&admin, &links).await?;
    app.state.jobs.wake();
    for (id, expected) in scenarios {
        app.wait(id, expected).await?;
    }
    Ok(())
}

/// Interactive, loopback-only browser sandbox. Ordinary and comprehensive
/// automated test runs return immediately unless explicitly enabled.
#[tokio::test]
#[ignore = "interactive browser demo; set DOWNFIN_BROWSER_DEMO=1 to run"]
async fn run_browser_demo() -> Result<(), Box<dyn Error>> {
    if std::env::var("DOWNFIN_BROWSER_DEMO").as_deref() != Ok("1") {
        return Ok(());
    }
    tracing_subscriber::fmt()
        .with_ansi(false)
        .try_init()
        .map_err(|error| error as Box<dyn Error>)?;
    let limits = Limits {
        // The temporary media volume is smaller than the production HDD.
        media_min_free: 1_000_000_000,
        ..Limits::default()
    };
    let port = std::env::var("DOWNFIN_BROWSER_DEMO_PORT")
        .unwrap_or_else(|_| "0".to_owned())
        .parse()?;
    let mut app = TestApp::start_configured(browser_demo_files()?, &[], limits, port).await?;
    seed_browser_demo(&app).await?;
    println!("Downfin browser demo is ready at {}", app.server.url);
    println!("Demo sign-in: admin / {PASSWORD} (second administrator: other)");
    println!("Archive password: fixture-key");
    println!(
        "Temporary library: {}",
        app.state.config.paths.movies.display()
    );
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result?,
        _ = terminate.recv() => (),
        result = &mut app.worker => result??,
    }
    Ok(())
}

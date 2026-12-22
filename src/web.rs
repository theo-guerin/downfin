use std::{net::SocketAddr, sync::Arc};

use askama::Template;
use axum::{
    Form, Router,
    extract::{ConnectInfo, DefaultBodyLimit, Path as RoutePath, Query, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use serde::Deserialize;
use uuid::Uuid;

use crate::{
    auth::{self, Auth, AuthError, SignedIn},
    config::Config,
    db::{Database, DbError, ItemState, Job, JobState, MediaItem},
    fichier::FileLink,
    identify::{self, Candidate, Metadata},
    importer::{self, Conflict},
    jobs::{JobError, Jobs},
    media::{MediaKind, ParsedMedia},
    storage::StorageStatus,
};

#[derive(Clone, Debug)]
pub struct AppState {
    pub config: Arc<Config>,
    pub db: Database,
    pub jobs: Jobs,
    auth: Arc<Auth>,
}

impl AppState {
    pub async fn new(config: Config) -> Result<Self, JobError> {
        let config = Arc::new(config);
        let db = Database::open(&config.paths.data).await?;
        let jobs = Jobs::new(Arc::clone(&config), db.clone()).await?;
        let auth = Arc::new(Auth::new(
            db.clone(),
            config.jellyfin.clone(),
            config.secure_cookies,
        ));
        Ok(Self {
            config,
            db,
            jobs,
            auth,
        })
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(dashboard))
        .route("/live", get(dashboard_live))
        .route("/login", get(login_page).post(login))
        .route("/logout", post(logout))
        .route("/jobs", post(submit))
        .route("/history", get(history))
        .route("/jobs/{id}", get(job_page))
        .route("/jobs/{id}/live", get(job_live))
        .route("/jobs/{id}/cancel", post(cancel))
        .route("/jobs/{id}/retry", post(retry))
        .route("/jobs/{id}/discard", post(discard))
        .route("/jobs/{id}/notify", post(retry_notification))
        .route("/jobs/{id}/password", get(password_page).post(password))
        .route("/jobs/{id}/items/{item}", get(review_page))
        .route("/jobs/{id}/items/{item}/search", post(search))
        .route("/jobs/{id}/items/{item}/preview", post(preview))
        .route("/jobs/{id}/items/{item}/confirm", post(confirm))
        .route("/jobs/{id}/items/{item}/skip", post(skip))
        .route("/jobs/{id}/items/{item}/replace", post(replace))
        .route("/static/app.css", get(css))
        .route("/static/htmx.min.js", get(htmx))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .layer(middleware::from_fn(security_headers))
        .with_state(state)
}

async fn security_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    for (name, value) in [
        ("cache-control", "no-store"),
        ("referrer-policy", "no-referrer"),
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", "DENY"),
        (
            "content-security-policy",
            "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' https:; connect-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'; object-src 'none'",
        ),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

async fn css() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        include_str!("../static/app.css"),
    )
}

async fn htmx() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        include_str!("../static/htmx.min.js"),
    )
}

#[derive(Debug)]
enum WebError {
    Auth(AuthError, bool),
    BadRequest(String),
    NotFound,
    Internal,
}

impl From<DbError> for WebError {
    fn from(error: DbError) -> Self {
        if matches!(error, DbError::DuplicateLink) {
            Self::BadRequest(error.to_string())
        } else {
            tracing::error!(%error, "database request failed");
            Self::Internal
        }
    }
}

impl From<JobError> for WebError {
    fn from(error: JobError) -> Self {
        match error {
            JobError::Database(error) => error.into(),
            JobError::InvalidData | JobError::Task(_) => {
                tracing::error!(%error, "job request failed");
                Self::Internal
            }
            _ => Self::BadRequest(error.to_string()),
        }
    }
}

impl From<askama::Error> for WebError {
    fn from(error: askama::Error) -> Self {
        tracing::error!(%error, "HTML rendering failed");
        Self::Internal
    }
}

impl From<serde_json::Error> for WebError {
    fn from(_: serde_json::Error) -> Self {
        Self::Internal
    }
}

impl IntoResponse for WebError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            Self::Auth(AuthError::Unauthenticated, true) => {
                return ([("hx-redirect", "/login")], "").into_response();
            }
            Self::Auth(AuthError::Unauthenticated, false) => {
                return Redirect::to("/login").into_response();
            }
            Self::Auth(AuthError::Database(error), _) => {
                tracing::error!(%error, "session database failed");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "The request could not be completed".to_owned(),
                )
            }
            Self::Auth(error, _) => (auth_status(&error), error.to_string()),
            Self::BadRequest(message) => (StatusCode::BAD_REQUEST, message),
            Self::NotFound => (
                StatusCode::NOT_FOUND,
                "This job or item could not be found".to_owned(),
            ),
            Self::Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "The request could not be completed".to_owned(),
            ),
        };
        let page = ErrorTemplate { message };
        page.render().map_or_else(
            |_| status.into_response(),
            |html| (status, Html(html)).into_response(),
        )
    }
}

const fn auth_status(error: &AuthError) -> StatusCode {
    match error {
        AuthError::Credentials | AuthError::Unauthenticated => StatusCode::UNAUTHORIZED,
        AuthError::AdministratorRequired | AuthError::Csrf => StatusCode::FORBIDDEN,
        AuthError::Throttled => StatusCode::TOO_MANY_REQUESTS,
        AuthError::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        AuthError::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

async fn administrator(
    state: &AppState,
    headers: &HeaderMap,
    csrf: Option<Uuid>,
) -> Result<SignedIn, WebError> {
    state
        .auth
        .authorize(headers, csrf)
        .await
        .map_err(|error| WebError::Auth(error, headers.contains_key("hx-request")))
}

fn render(template: impl Template) -> Result<Html<String>, WebError> {
    Ok(Html(template.render()?))
}

fn job_redirect(job: Uuid) -> Redirect {
    Redirect::to(&format!("/jobs/{job}"))
}

fn review_redirect(job: Uuid, item: Uuid) -> Redirect {
    Redirect::to(&format!("/jobs/{job}/items/{item}"))
}

fn require_action(changed: bool) -> Result<(), WebError> {
    if changed {
        Ok(())
    } else {
        Err(WebError::BadRequest(
            "This action is no longer available. Reload the job.".to_owned(),
        ))
    }
}

#[derive(Debug, Template)]
#[template(path = "error.html")]
struct ErrorTemplate {
    message: String,
}

#[derive(Template)]
#[template(path = "login.html")]
struct LoginTemplate {
    csrf: Uuid,
    username: String,
    message: Option<String>,
}

async fn login_page(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, WebError> {
    if state.auth.authorize(&headers, None).await.is_ok() {
        return Ok(Redirect::to("/").into_response());
    }
    login_form(&state, StatusCode::OK, String::new(), None)
}

fn login_form(
    state: &AppState,
    status: StatusCode,
    username: String,
    message: Option<String>,
) -> Result<Response, WebError> {
    let (csrf, cookie) = state.auth.login_challenge();
    Ok((
        status,
        [(header::SET_COOKIE, cookie)],
        render(LoginTemplate {
            csrf,
            username,
            message,
        })?,
    )
        .into_response())
}

#[derive(Deserialize)]
struct LoginForm {
    csrf: Uuid,
    username: String,
    password: String,
}

async fn login(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Form(form): Form<LoginForm>,
) -> Result<Response, WebError> {
    match state
        .auth
        .login(
            &headers,
            peer.ip(),
            form.csrf,
            &form.username,
            &form.password,
        )
        .await
    {
        Ok(cookie) => Ok(([(header::SET_COOKIE, cookie)], Redirect::to("/")).into_response()),
        Err(error @ AuthError::Database(_)) => Err(WebError::Auth(error, false)),
        Err(error) => login_form(
            &state,
            auth_status(&error),
            form.username,
            Some(error.to_string()),
        ),
    }
}

#[derive(Deserialize)]
struct CsrfForm {
    csrf: Uuid,
}

async fn logout(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<CsrfForm>,
) -> Result<Response, WebError> {
    let cookie = state
        .auth
        .logout(&headers, form.csrf)
        .await
        .map_err(|error| WebError::Auth(error, false))?;
    Ok(([(header::SET_COOKIE, cookie)], Redirect::to("/login")).into_response())
}

#[derive(Debug, Default, Deserialize)]
struct DashboardQuery {
    #[serde(default)]
    submitted: usize,
    #[serde(default)]
    duplicates: usize,
}

#[derive(Template)]
#[template(path = "dashboard.html")]
struct DashboardTemplate {
    user: String,
    csrf: Uuid,
    live: DashboardData,
    submitted: usize,
    duplicates: usize,
}

#[derive(Template)]
#[template(path = "dashboard_live.html")]
struct DashboardLiveTemplate {
    csrf: Uuid,
    live: DashboardData,
}

#[derive(Debug)]
struct DashboardData {
    jobs: Vec<JobView>,
    storage: Vec<DiskView>,
    storage_error: Option<String>,
    downloading: usize,
    download_limit: usize,
    extracting: usize,
}

async fn dashboard(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<DashboardQuery>,
) -> Result<Html<String>, WebError> {
    let session = administrator(&state, &headers, None).await?;
    let live = dashboard_data(&state).await?;
    render(DashboardTemplate {
        user: session.administrator.name,
        csrf: session.csrf,
        live,
        submitted: query.submitted,
        duplicates: query.duplicates,
    })
}

async fn dashboard_live(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Html<String>, WebError> {
    let session = administrator(&state, &headers, None).await?;
    render(DashboardLiveTemplate {
        csrf: session.csrf,
        live: dashboard_data(&state).await?,
    })
}

async fn dashboard_data(state: &AppState) -> Result<DashboardData, WebError> {
    let jobs = state.db.jobs(false).await?;
    let downloading = jobs
        .iter()
        .filter(|job| matches!(job.state, JobState::Resolving | JobState::Downloading))
        .count();
    let extracting = jobs
        .iter()
        .filter(|job| job.state == JobState::Extracting)
        .count();
    let (storage, storage_error) = match state.jobs.storage() {
        Ok(disks) => (disks.into_iter().map(DiskView::from).collect(), None),
        Err(error) => (Vec::new(), Some(error.to_string())),
    };
    Ok(DashboardData {
        jobs: job_views(state, jobs).await?,
        storage,
        storage_error,
        downloading,
        extracting,
        download_limit: state.config.limits.concurrent_downloads,
    })
}

#[derive(Deserialize)]
struct SubmitForm {
    csrf: Uuid,
    links: String,
}

async fn submit(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<SubmitForm>,
) -> Result<Redirect, WebError> {
    let session = administrator(&state, &headers, Some(form.csrf)).await?;
    let mut links = Vec::new();
    for (index, link) in form.links.split_whitespace().enumerate() {
        if index >= 100 {
            return Err(WebError::BadRequest(
                "Submit up to 100 file links at a time.".to_owned(),
            ));
        }
        let link: FileLink = link.parse().map_err(|error| {
            WebError::BadRequest(format!(
                "Link {} is invalid: {error}",
                index.saturating_add(1)
            ))
        })?;
        links.push(link);
    }
    if links.is_empty() {
        return Err(WebError::BadRequest(
            "Enter at least one 1fichier file link.".to_owned(),
        ));
    }
    let count = state.db.enqueue(&session.administrator, &links).await?;
    state.jobs.wake();
    Ok(Redirect::to(&format!(
        "/?submitted={count}&duplicates={}",
        links.len().saturating_sub(count)
    )))
}

#[derive(Debug)]
struct DiskView {
    label: String,
    free: String,
    total: String,
    floor: String,
    reserved: String,
    usable: String,
    used_percent: u64,
}

impl From<StorageStatus> for DiskView {
    fn from(status: StorageStatus) -> Self {
        Self {
            label: status.label,
            free: size_text(status.free),
            total: size_text(status.total),
            floor: size_text(status.floor),
            reserved: size_text(status.reserved),
            usable: size_text(status.usable),
            used_percent: percent(status.total.saturating_sub(status.free), status.total),
        }
    }
}

#[derive(Debug)]
struct JobView {
    id: Uuid,
    name: String,
    source_url: String,
    submitter: String,
    status: &'static str,
    state: JobState,
    step: &'static str,
    badge: &'static str,
    detail: Option<String>,
    elapsed: String,
    progress: Option<Progress>,
    staged_download: String,
    staged_media: String,
    items: usize,
    imported: usize,
    review: usize,
    skipped: usize,
    cancelled: bool,
    staging_discarded: bool,
    notify_pending: bool,
}

impl JobView {
    const fn cancellable(&self) -> bool {
        !self.state.terminal() && !self.cancelled
    }

    const fn retryable(&self) -> bool {
        self.state.retryable() && !self.staging_discarded
    }

    const fn waiting_password(&self) -> bool {
        matches!(self.state, JobState::WaitingForPassword)
    }

    const fn terminal(&self) -> bool {
        self.state.terminal()
    }
}

#[derive(Debug)]
struct Progress {
    downloaded: String,
    total: String,
    percentage: u64,
    rate: Option<String>,
    eta: Option<String>,
}

impl Progress {
    fn for_job(job: &Job, staged_bytes: u64) -> Option<Self> {
        if job.state != JobState::Downloading {
            return None;
        }
        let total = u64::try_from(job.download_size?).ok()?;
        let downloaded = staged_bytes.min(total);
        let seconds = u64::try_from(auth::now().saturating_sub(job.download_started_at?)).ok()?;
        let rate = downloaded.checked_div(seconds).filter(|rate| *rate > 0);
        Some(Self {
            downloaded: size_text(downloaded),
            total: size_text(total),
            percentage: percent(downloaded, total),
            rate: rate.map(|rate| format!("{}/s", size_text(rate))),
            eta: rate
                .and_then(|rate| total.saturating_sub(downloaded).checked_div(rate))
                .map(duration_text),
        })
    }
}

async fn job_views(state: &AppState, jobs: Vec<Job>) -> Result<Vec<JobView>, WebError> {
    let mut result = Vec::with_capacity(jobs.len());
    for job in jobs {
        let items = state.db.items(job.id).await?;
        result.push(job_view(state, &job, &items).await?);
    }
    Ok(result)
}

async fn job_view(state: &AppState, job: &Job, items: &[MediaItem]) -> Result<JobView, WebError> {
    let staged = state.jobs.staged_sizes(job.id).await.ok();
    let (downloads, media) = staged.map_or_else(
        || ("Unavailable".to_owned(), "Unavailable".to_owned()),
        |(downloads, media)| (size_text(downloads), size_text(media)),
    );
    let imported = items
        .iter()
        .filter(|item| item.state == ItemState::Imported)
        .count();
    let skipped = items
        .iter()
        .filter(|item| item.state == ItemState::Skipped)
        .count();
    let review = items
        .iter()
        .filter(|item| matches!(item.state, ItemState::NeedsReview | ItemState::Conflict))
        .count();
    let badge = match job.state {
        JobState::Completed => "success",
        JobState::Failed | JobState::Cancelled => "error",
        JobState::NeedsReview | JobState::WaitingForPassword | JobState::WaitingForSpace => {
            "warning"
        }
        _ => "active",
    };
    let terminal = job.state.terminal();
    let end = if terminal {
        job.updated_at
    } else {
        auth::now()
    };
    Ok(JobView {
        id: job.id,
        name: job
            .filename
            .clone()
            .unwrap_or_else(|| job.source_url.clone()),
        source_url: job.source_url.clone(),
        submitter: job.submitter_name.clone(),
        status: job.state.label(),
        state: job.state,
        step: job.step.label(),
        badge,
        detail: job.detail.clone(),
        elapsed: duration_text(end.saturating_sub(job.created_at).unsigned_abs()),
        progress: staged.and_then(|(downloads, _)| Progress::for_job(job, downloads)),
        staged_download: downloads,
        staged_media: media,
        items: items.len(),
        imported,
        review,
        skipped,
        cancelled: job.cancel_requested,
        staging_discarded: job.staging_discarded,
        notify_pending: items.iter().any(|item| item.notification_pending),
    })
}

#[derive(Debug)]
struct ItemView {
    id: Uuid,
    filename: String,
    status: &'static str,
    size: String,
    title: Option<String>,
    destination: Option<String>,
    detail: Option<String>,
    review: bool,
}

impl ItemView {
    fn new(item: MediaItem, review_available: bool) -> Self {
        let title = item
            .selected
            .as_deref()
            .and_then(|data| serde_json::from_str::<Metadata>(data).ok())
            .map(|metadata| {
                let title = metadata.identity.title;
                if let (Some(season), Some(episode)) = (metadata.season, metadata.episode) {
                    format!("{title} · S{season:02}E{episode:02}")
                } else {
                    title
                }
            });
        Self {
            id: item.id,
            filename: item.filename,
            status: item.state.label(),
            size: size_text(item.size.unsigned_abs()),
            title,
            destination: item.destination,
            detail: item.detail,
            review: review_available
                && matches!(item.state, ItemState::NeedsReview | ItemState::Conflict),
        }
    }
}

#[derive(Debug)]
struct JobDetails {
    job: JobView,
    items: Vec<ItemView>,
}

#[derive(Template)]
#[template(path = "job.html")]
struct JobTemplate {
    user: String,
    csrf: Uuid,
    live: JobDetails,
}

#[derive(Template)]
#[template(path = "job_live.html")]
struct JobLiveTemplate {
    csrf: Uuid,
    live: JobDetails,
}

async fn job_details(state: &AppState, id: Uuid) -> Result<JobDetails, WebError> {
    let job = state.db.job(id).await?.ok_or(WebError::NotFound)?;
    let items = state.db.items(id).await?;
    let view = job_view(state, &job, &items).await?;
    Ok(JobDetails {
        job: view,
        items: items
            .into_iter()
            .map(|item| ItemView::new(item, job.state == JobState::NeedsReview))
            .collect(),
    })
}

async fn job_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    RoutePath(id): RoutePath<Uuid>,
) -> Result<Html<String>, WebError> {
    let session = administrator(&state, &headers, None).await?;
    render(JobTemplate {
        user: session.administrator.name,
        csrf: session.csrf,
        live: job_details(&state, id).await?,
    })
}

async fn job_live(
    State(state): State<AppState>,
    headers: HeaderMap,
    RoutePath(id): RoutePath<Uuid>,
) -> Result<Html<String>, WebError> {
    let session = administrator(&state, &headers, None).await?;
    render(JobLiveTemplate {
        csrf: session.csrf,
        live: job_details(&state, id).await?,
    })
}

async fn cancel(
    State(state): State<AppState>,
    headers: HeaderMap,
    RoutePath(id): RoutePath<Uuid>,
    Form(form): Form<CsrfForm>,
) -> Result<Redirect, WebError> {
    administrator(&state, &headers, Some(form.csrf)).await?;
    require_action(state.jobs.cancel(id).await?)?;
    Ok(job_redirect(id))
}

async fn retry(
    State(state): State<AppState>,
    headers: HeaderMap,
    RoutePath(id): RoutePath<Uuid>,
    Form(form): Form<CsrfForm>,
) -> Result<Redirect, WebError> {
    administrator(&state, &headers, Some(form.csrf)).await?;
    require_action(state.jobs.retry(id).await?)?;
    Ok(job_redirect(id))
}

async fn discard(
    State(state): State<AppState>,
    headers: HeaderMap,
    RoutePath(id): RoutePath<Uuid>,
    Form(form): Form<CsrfForm>,
) -> Result<Redirect, WebError> {
    administrator(&state, &headers, Some(form.csrf)).await?;
    require_action(state.jobs.discard(id).await?)?;
    Ok(job_redirect(id))
}

async fn retry_notification(
    State(state): State<AppState>,
    headers: HeaderMap,
    RoutePath(id): RoutePath<Uuid>,
    Form(form): Form<CsrfForm>,
) -> Result<Redirect, WebError> {
    administrator(&state, &headers, Some(form.csrf)).await?;
    state.jobs.retry_notifications(id).await?;
    Ok(job_redirect(id))
}

#[derive(Default, Deserialize)]
struct HistoryQuery {
    #[serde(default)]
    page: u32,
}

#[derive(Template)]
#[template(path = "history.html")]
struct HistoryTemplate {
    user: String,
    csrf: Uuid,
    jobs: Vec<JobView>,
    previous: Option<u32>,
    next: Option<u32>,
}

async fn history(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HistoryQuery>,
) -> Result<Html<String>, WebError> {
    let session = administrator(&state, &headers, None).await?;
    let jobs = state.db.history(query.page).await?;
    let next = if jobs.len() == 50 {
        query.page.checked_add(1)
    } else {
        None
    };
    render(HistoryTemplate {
        user: session.administrator.name,
        csrf: session.csrf,
        jobs: job_views(&state, jobs).await?,
        previous: query.page.checked_sub(1),
        next,
    })
}

#[derive(Template)]
#[template(path = "password.html")]
struct PasswordTemplate {
    user: String,
    csrf: Uuid,
    job: Uuid,
    filename: String,
    detail: Option<String>,
}

async fn password_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    RoutePath(id): RoutePath<Uuid>,
) -> Result<Html<String>, WebError> {
    let session = administrator(&state, &headers, None).await?;
    let job = state.db.job(id).await?.ok_or(WebError::NotFound)?;
    require_action(job.state == JobState::WaitingForPassword)?;
    render(PasswordTemplate {
        user: session.administrator.name,
        csrf: session.csrf,
        job: id,
        filename: job.filename.unwrap_or_default(),
        detail: job.detail,
    })
}

#[derive(Deserialize)]
struct PasswordForm {
    csrf: Uuid,
    password: String,
}

async fn password(
    State(state): State<AppState>,
    headers: HeaderMap,
    RoutePath(id): RoutePath<Uuid>,
    Form(form): Form<PasswordForm>,
) -> Result<Redirect, WebError> {
    administrator(&state, &headers, Some(form.csrf)).await?;
    require_action(state.jobs.password(id, form.password).await?)?;
    Ok(job_redirect(id))
}

#[derive(Default, Deserialize)]
struct ReviewQuery {
    candidate: Option<usize>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct Edit {
    #[serde(default)]
    candidate: String,
    kind: String,
    title: String,
    year: String,
    #[serde(default)]
    season: String,
    #[serde(default)]
    episode: String,
    #[serde(default)]
    episode_title: String,
    #[serde(default)]
    filename: String,
}

#[derive(Deserialize)]
struct EditForm {
    csrf: Uuid,
    #[serde(flatten)]
    edit: Edit,
}

#[derive(Template)]
#[template(path = "review.html")]
struct ReviewTemplate {
    user: String,
    csrf: Uuid,
    job: Uuid,
    item: Uuid,
    filename: String,
    detail: Option<String>,
    parsed: String,
    candidates: Vec<Candidate>,
    edit: Edit,
    preview: Option<String>,
}

#[derive(Template)]
#[template(path = "conflict.html")]
struct ConflictTemplate {
    user: String,
    csrf: Uuid,
    job: Uuid,
    item: Uuid,
    filename: String,
    destination: String,
    existing: String,
    existing_size: String,
    incoming_size: String,
    conflict: String,
}

async fn review_item(state: &AppState, job: Uuid, item: Uuid) -> Result<MediaItem, WebError> {
    let current = state.db.job(job).await?.ok_or(WebError::NotFound)?;
    require_action(current.state == JobState::NeedsReview)?;
    let item = state.db.item(job, item).await?.ok_or(WebError::NotFound)?;
    require_action(matches!(
        item.state,
        ItemState::NeedsReview | ItemState::Conflict
    ))?;
    Ok(item)
}

fn candidates(item: &MediaItem) -> Result<Vec<Candidate>, WebError> {
    Ok(item
        .candidates
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or_default())
}

fn parsed(item: &MediaItem) -> Result<Option<ParsedMedia>, WebError> {
    Ok(item
        .parsed
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?)
}

fn initial_edit(
    item: &MediaItem,
    candidate: Option<usize>,
    candidates: &[Candidate],
) -> Result<Edit, WebError> {
    let parsed = parsed(item)?;
    let mut edit = Edit {
        kind: parsed
            .as_ref()
            .map_or("movie", |parsed| identify::kind_name(parsed.kind))
            .to_owned(),
        title: parsed
            .as_ref()
            .map_or_else(String::new, |parsed| parsed.title.clone()),
        year: parsed
            .as_ref()
            .and_then(|parsed| parsed.year)
            .map_or_else(String::new, |year| year.to_string()),
        ..Edit::default()
    };
    if let Some(parsed) = &parsed {
        let (season, episode) = identify::numbering(parsed);
        edit.season = season.map_or_else(String::new, |season| season.to_string());
        edit.episode = episode.map_or_else(String::new, |episode| episode.to_string());
    }
    if let Some(index) = candidate {
        let candidate = candidates.get(index).ok_or(WebError::NotFound)?;
        edit.candidate = serde_json::to_string(candidate)?;
        identify::kind_name(candidate.kind).clone_into(&mut edit.kind);
        edit.title.clone_from(&candidate.title);
        edit.year = candidate
            .year
            .map_or_else(String::new, |year| year.to_string());
    }
    Ok(edit)
}

fn review_template(
    session: SignedIn,
    item: MediaItem,
    edit: Edit,
    candidates: Vec<Candidate>,
    preview: Option<String>,
) -> Result<Html<String>, WebError> {
    let parsed = parsed(&item)?.map_or_else(
        || "No filename hints available".to_owned(),
        |parsed| {
            let (season, episode) = identify::numbering(&parsed);
            let year = parsed
                .year
                .map_or_else(String::new, |year| format!(" ({year})"));
            let numbering = if let (Some(season), Some(episode)) = (season, episode) {
                format!(" · S{season:02}E{episode:02}")
            } else {
                String::new()
            };
            format!("{}{year}{numbering}", parsed.title)
        },
    );
    render(ReviewTemplate {
        user: session.administrator.name,
        csrf: session.csrf,
        job: item.job_id,
        item: item.id,
        filename: item.filename,
        detail: item.detail,
        parsed,
        candidates,
        edit,
        preview,
    })
}

async fn review_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    RoutePath((job, item)): RoutePath<(Uuid, Uuid)>,
    Query(query): Query<ReviewQuery>,
) -> Result<Html<String>, WebError> {
    let session = administrator(&state, &headers, None).await?;
    let item = review_item(&state, job, item).await?;
    if item.state == ItemState::Conflict {
        let serialized = item.conflict.ok_or(WebError::Internal)?;
        let conflict: Conflict = serde_json::from_str(&serialized)?;
        return render(ConflictTemplate {
            user: session.administrator.name,
            csrf: session.csrf,
            job,
            item: item.id,
            filename: item.filename,
            destination: item.destination.unwrap_or_default(),
            existing: conflict.path.to_string_lossy().into_owned(),
            existing_size: size_text(conflict.version.size),
            incoming_size: size_text(item.size.unsigned_abs()),
            conflict: serialized,
        });
    }
    let candidates = candidates(&item)?;
    let edit = initial_edit(&item, query.candidate, &candidates)?;
    review_template(session, item, edit, candidates, None)
}

#[derive(Deserialize)]
struct SearchForm {
    csrf: Uuid,
    kind: String,
    title: String,
    year: String,
}

fn media_kind(kind: &str) -> Result<MediaKind, WebError> {
    match kind {
        "movie" => Ok(MediaKind::Movie),
        "episode" => Ok(MediaKind::Episode),
        _ => Err(WebError::BadRequest(
            "Choose movie or series episode.".to_owned(),
        )),
    }
}

fn optional_number(value: &str, name: &str) -> Result<Option<u16>, WebError> {
    if value.trim().is_empty() {
        Ok(None)
    } else {
        value
            .trim()
            .parse::<u16>()
            .map(Some)
            .map_err(|_| WebError::BadRequest(format!("Enter a valid {name}.")))
    }
}

async fn search(
    State(state): State<AppState>,
    headers: HeaderMap,
    RoutePath((job, id)): RoutePath<(Uuid, Uuid)>,
    Form(form): Form<SearchForm>,
) -> Result<Redirect, WebError> {
    administrator(&state, &headers, Some(form.csrf)).await?;
    let item = review_item(&state, job, id).await?;
    require_action(item.state == ItemState::NeedsReview)?;
    let title = form.title.trim();
    if title.is_empty() || title.len() > 500 {
        return Err(WebError::BadRequest("Enter a search title.".to_owned()));
    }
    let year = optional_number(&form.year, "year")?;
    let results = identify::search(
        &state.config.jellyfin,
        media_kind(&form.kind)?,
        &[title],
        year,
    )
    .await
    .map_err(|error| WebError::BadRequest(error.to_string()))?;
    require_action(state.db.search_results(job, id, &results).await?)?;
    Ok(review_redirect(job, id))
}

async fn edited_metadata(
    state: &AppState,
    item: &MediaItem,
    edit: &Edit,
) -> Result<Metadata, WebError> {
    let kind = media_kind(&edit.kind)?;
    let year = optional_number(&edit.year, "year")?
        .ok_or_else(|| WebError::BadRequest("Enter a release year.".to_owned()))?;
    let mut identity = Candidate::manual(kind, edit.title.trim().to_owned(), year);
    if !edit.candidate.is_empty() {
        let candidates = candidates(item)?;
        let candidate = candidates
            .iter()
            .find(|candidate| {
                serde_json::to_string(candidate).is_ok_and(|value| value == edit.candidate)
            })
            .ok_or_else(|| {
                WebError::BadRequest("The suggested matches changed. Reload the review.".to_owned())
            })?;
        if candidate.kind == kind
            && candidate.title == identity.title
            && candidate.year == Some(year)
        {
            identity = candidate.clone();
        }
    }
    let mut metadata = Metadata::new(
        identity,
        optional_number(&edit.season, "season")?,
        optional_number(&edit.episode, "episode")?,
    )
    .map_err(|error| WebError::BadRequest(error.to_string()))?;
    metadata
        .enrich_episode(&state.config.jellyfin)
        .await
        .map_err(|error| WebError::BadRequest(error.to_string()))?;
    if !edit.episode_title.trim().is_empty() {
        metadata.episode_title = Some(edit.episode_title.trim().to_owned());
    }
    if !edit.filename.trim().is_empty() {
        metadata.filename_override = Some(edit.filename.trim().to_owned());
    }
    Ok(metadata)
}

async fn preview(
    State(state): State<AppState>,
    headers: HeaderMap,
    RoutePath((job, id)): RoutePath<(Uuid, Uuid)>,
    Form(form): Form<EditForm>,
) -> Result<Html<String>, WebError> {
    let session = administrator(&state, &headers, Some(form.csrf)).await?;
    let item = review_item(&state, job, id).await?;
    require_action(item.state == ItemState::NeedsReview)?;
    let metadata = edited_metadata(&state, &item, &form.edit).await?;
    let destination = importer::destination(&state.config.paths, &metadata, &item.filename)
        .map_err(|error| WebError::BadRequest(error.to_string()))?;
    let candidates = candidates(&item)?;
    review_template(
        session,
        item,
        form.edit,
        candidates,
        Some(destination.path.to_string_lossy().into_owned()),
    )
}

async fn confirm(
    State(state): State<AppState>,
    headers: HeaderMap,
    RoutePath((job, id)): RoutePath<(Uuid, Uuid)>,
    Form(form): Form<EditForm>,
) -> Result<Redirect, WebError> {
    let session = administrator(&state, &headers, Some(form.csrf)).await?;
    let item = review_item(&state, job, id).await?;
    require_action(item.state == ItemState::NeedsReview)?;
    let metadata = edited_metadata(&state, &item, &form.edit).await?;
    let destination = importer::destination(&state.config.paths, &metadata, &item.filename)
        .map_err(|error| WebError::BadRequest(error.to_string()))?;
    let path = destination.path.to_str().ok_or(WebError::Internal)?;
    require_action(
        state
            .db
            .manual_match(
                job,
                id,
                &metadata,
                path,
                session.administrator.id,
                parsed(&item)?.as_ref(),
            )
            .await?,
    )?;
    state.jobs.wake();
    Ok(job_redirect(job))
}

async fn skip(
    State(state): State<AppState>,
    headers: HeaderMap,
    RoutePath((job, item)): RoutePath<(Uuid, Uuid)>,
    Form(form): Form<CsrfForm>,
) -> Result<Redirect, WebError> {
    let session = administrator(&state, &headers, Some(form.csrf)).await?;
    require_action(
        state
            .db
            .skip_item(job, item, session.administrator.id)
            .await?,
    )?;
    state.jobs.wake();
    Ok(job_redirect(job))
}

#[derive(Deserialize)]
struct ReplaceForm {
    csrf: Uuid,
    conflict: String,
}

async fn replace(
    State(state): State<AppState>,
    headers: HeaderMap,
    RoutePath((job, item)): RoutePath<(Uuid, Uuid)>,
    Form(form): Form<ReplaceForm>,
) -> Result<Redirect, WebError> {
    let session = administrator(&state, &headers, Some(form.csrf)).await?;
    require_action(
        state
            .db
            .replace_item(job, item, session.administrator.id, &form.conflict)
            .await?,
    )?;
    state.jobs.wake();
    Ok(job_redirect(job))
}

fn percent(part: u64, whole: u64) -> u64 {
    part.saturating_mul(100)
        .checked_div(whole)
        .unwrap_or_default()
        .min(100)
}

fn size_text(bytes: u64) -> String {
    for (unit, divisor) in [("GB", 1_000_000_000), ("MB", 1_000_000), ("KB", 1_000)] {
        if bytes >= divisor {
            let tenths = bytes
                .saturating_mul(10)
                .checked_div(divisor)
                .unwrap_or_default();
            return format!(
                "{}.{:01} {unit}",
                tenths.saturating_div(10),
                tenths.checked_rem(10).unwrap_or_default()
            );
        }
    }
    format!("{bytes} B")
}

fn duration_text(seconds: u64) -> String {
    if seconds >= 3600 {
        format!(
            "{}h {}m",
            seconds.saturating_div(3600),
            seconds
                .saturating_div(60)
                .checked_rem(60)
                .unwrap_or_default()
        )
    } else if seconds >= 60 {
        format!(
            "{}m {}s",
            seconds.saturating_div(60),
            seconds.checked_rem(60).unwrap_or_default()
        )
    } else {
        format!("{seconds}s")
    }
}

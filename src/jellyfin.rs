use std::{collections::BTreeMap, fmt, path::Path, time::Duration};

use reqwest::{
    Client, Response, StatusCode,
    header::{AUTHORIZATION, HeaderValue},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use thiserror::Error;
use url::Url;
use uuid::Uuid;

use crate::{
    http::{self, HttpError},
    media::MediaKind,
};

const RESPONSE_LIMIT: usize = 8 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum JellyfinError {
    #[error("invalid Jellyfin API base URL")]
    InvalidBaseUrl,
    #[error("invalid Jellyfin token")]
    InvalidToken,
    #[error("invalid metadata language")]
    InvalidLanguage,
    #[error("Jellyfin rejected the credentials or session")]
    Unauthorized,
    #[error("an enabled Jellyfin administrator account is required")]
    AdministratorRequired,
    #[error("Jellyfin returned incomplete user information")]
    InvalidUser,
    #[error("Jellyfin returned HTTP {0}")]
    Status(StatusCode),
    #[error("invalid library notification path")]
    InvalidPath,
    #[error(transparent)]
    Http(#[from] HttpError),
}

#[derive(Clone, Eq, PartialEq)]
pub struct UserToken(String);

impl UserToken {
    pub fn parse(token: String) -> Result<Self, JellyfinError> {
        // Jellyfin tokens are opaque, but must be safe inside its quoted auth parameter.
        if token.is_empty()
            || !token.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~')
            })
        {
            return Err(JellyfinError::InvalidToken);
        }
        Ok(Self(token))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn header(&self) -> HeaderValue {
        let mut header = HeaderValue::from_str(&format!("MediaBrowser Token=\"{}\"", self.0))
            .expect("validated Jellyfin token");
        header.set_sensitive(true);
        header
    }
}

impl fmt::Debug for UserToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("UserToken([redacted])")
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Administrator {
    pub id: Uuid,
    pub name: String,
}

#[derive(Debug)]
pub struct AdministratorLogin {
    pub user: Administrator,
    pub token: UserToken,
}

type ProviderIds = BTreeMap<String, Option<String>>;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct RemoteMatch {
    pub name: Option<String>,
    pub production_year: Option<i32>,
    pub provider_ids: Option<ProviderIds>,
    pub image_url: Option<String>,
    pub overview: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct LibraryItem {
    pub id: Uuid,
    pub name: Option<String>,
    #[serde(rename = "Type")]
    pub item_type: Option<String>,
    pub production_year: Option<i32>,
    pub provider_ids: Option<ProviderIds>,
    pub path: Option<String>,
    pub overview: Option<String>,
    pub index_number: Option<i32>,
    pub index_number_end: Option<i32>,
    pub parent_index_number: Option<i32>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ItemPage {
    pub items: Vec<LibraryItem>,
    pub total_record_count: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct JellyfinClient {
    http: Client,
    base_url: Url,
    service_authorization: HeaderValue,
    metadata_language: String,
}

impl JellyfinClient {
    pub fn new(
        base_url: &str,
        service_key: &str,
        metadata_language: &str,
    ) -> Result<Self, JellyfinError> {
        let mut base_url = Url::parse(base_url).map_err(|_| JellyfinError::InvalidBaseUrl)?;
        if !matches!(base_url.scheme(), "http" | "https")
            || base_url.host().is_none()
            || !base_url.username().is_empty()
            || base_url.password().is_some()
            || base_url.query().is_some()
            || base_url.fragment().is_some()
        {
            return Err(JellyfinError::InvalidBaseUrl);
        }
        // The API may be hosted under a reverse proxy path such as /jellyfin.
        if !base_url.path().ends_with('/') {
            base_url
                .path_segments_mut()
                .map_err(|()| JellyfinError::InvalidBaseUrl)?
                .push("");
        }
        if metadata_language.trim().is_empty() {
            return Err(JellyfinError::InvalidLanguage);
        }
        let service_authorization = UserToken::parse(service_key.to_owned())?.header();
        let http = http::client_builder()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(HttpError::from)?;
        Ok(Self {
            http,
            base_url,
            service_authorization,
            metadata_language: metadata_language.to_owned(),
        })
    }

    pub async fn login(
        &self,
        username: &str,
        password: &str,
        device_id: Uuid,
    ) -> Result<AdministratorLogin, JellyfinError> {
        let authorization = format!(
            "MediaBrowser Client=\"Downfin\", Device=\"Downfin\", DeviceId=\"{device_id}\", Version=\"{}\"",
            env!("CARGO_PKG_VERSION"),
        );
        let response = self
            .http
            .post(self.endpoint("Users/AuthenticateByName"))
            .header(AUTHORIZATION, authorization)
            .json(&json!({"Username": username, "Pw": password}))
            .send()
            .await
            .map_err(HttpError::from)?;
        let response: AuthenticationResponse = read_json(response).await?;
        let token = UserToken::parse(response.access_token)?;
        match response.user.administrator() {
            Ok(user) => Ok(AdministratorLogin { user, token }),
            Err(error) => {
                // Jellyfin may have issued a token even though Downfin denies access.
                drop(self.logout(&token).await);
                Err(error)
            }
        }
    }

    pub async fn current_administrator(
        &self,
        token: &UserToken,
    ) -> Result<Administrator, JellyfinError> {
        let response = self
            .http
            .get(self.endpoint("Users/Me"))
            .header(AUTHORIZATION, token.header())
            .send()
            .await
            .map_err(HttpError::from)?;
        if matches!(
            response.status(),
            StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND
        ) {
            return Err(JellyfinError::Unauthorized);
        }
        let user: User = read_json(response).await?;
        user.administrator()
    }

    pub async fn logout(&self, token: &UserToken) -> Result<(), JellyfinError> {
        let response = self
            .http
            .post(self.endpoint("Sessions/Logout"))
            .header(AUTHORIZATION, token.header())
            .send()
            .await
            .map_err(HttpError::from)?;
        check_status(&response)
    }

    pub async fn search_remote(
        &self,
        kind: MediaKind,
        title: &str,
        year: Option<u16>,
    ) -> Result<Vec<RemoteMatch>, JellyfinError> {
        let search_info = SearchInfo {
            name: title,
            year,
            metadata_language: &self.metadata_language,
            is_automated: true,
        };
        let response = self
            .http
            .post(self.endpoint(&format!("Items/RemoteSearch/{}", item_type(kind))))
            .header(AUTHORIZATION, self.service_authorization.clone())
            .json(&json!({"SearchInfo": search_info}))
            .send()
            .await
            .map_err(HttpError::from)?;
        read_json(response).await
    }

    pub async fn search_library(
        &self,
        kind: MediaKind,
        title: &str,
        start_index: u32,
    ) -> Result<ItemPage, JellyfinError> {
        let start_index = start_index.to_string();
        let response = self
            .http
            .get(self.endpoint("Items"))
            .header(AUTHORIZATION, self.service_authorization.clone())
            .query(&[
                ("SearchTerm", title),
                ("IncludeItemTypes", item_type(kind)),
                ("Recursive", "true"),
                ("Fields", "Path,ProviderIds,Overview"),
                ("Limit", "100"),
                ("StartIndex", start_index.as_str()),
                ("EnableTotalRecordCount", "true"),
            ])
            .send()
            .await
            .map_err(HttpError::from)?;
        read_json(response).await
    }

    pub async fn episodes(&self, series_id: Uuid, season: u16) -> Result<ItemPage, JellyfinError> {
        let season = season.to_string();
        let response = self
            .http
            .get(self.endpoint(&format!("Shows/{}/Episodes", series_id.simple())))
            .header(AUTHORIZATION, self.service_authorization.clone())
            .query(&[("Season", season.as_str()), ("Fields", "Path,ProviderIds")])
            .send()
            .await
            .map_err(HttpError::from)?;
        read_json(response).await
    }

    pub async fn notify_added(&self, path: &Path) -> Result<(), JellyfinError> {
        if !path.is_absolute() {
            return Err(JellyfinError::InvalidPath);
        }
        let path = path.to_str().ok_or(JellyfinError::InvalidPath)?;
        let response = self
            .http
            .post(self.endpoint("Library/Media/Updated"))
            .header(AUTHORIZATION, self.service_authorization.clone())
            .json(&json!({"Updates": [{"Path": path, "UpdateType": "Created"}]}))
            .send()
            .await
            .map_err(HttpError::from)?;
        check_status(&response)
    }

    fn endpoint(&self, relative: &str) -> Url {
        self.base_url
            .join(relative)
            .expect("valid relative Jellyfin endpoint")
    }
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct SearchInfo<'a> {
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    year: Option<u16>,
    metadata_language: &'a str,
    is_automated: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct AuthenticationResponse {
    user: User,
    access_token: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct User {
    id: Uuid,
    name: Option<String>,
    policy: Option<UserPolicy>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct UserPolicy {
    is_administrator: Option<bool>,
    is_disabled: Option<bool>,
}

impl User {
    fn administrator(self) -> Result<Administrator, JellyfinError> {
        if !matches!(
            self.policy,
            Some(UserPolicy {
                is_administrator: Some(true),
                is_disabled: Some(false)
            })
        ) {
            return Err(JellyfinError::AdministratorRequired);
        }
        let name = self
            .name
            .filter(|name| !name.trim().is_empty())
            .ok_or(JellyfinError::InvalidUser)?;
        if self.id.is_nil() {
            return Err(JellyfinError::InvalidUser);
        }
        Ok(Administrator { id: self.id, name })
    }
}

const fn item_type(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Movie => "Movie",
        MediaKind::Episode => "Series",
    }
}

fn check_status(response: &Response) -> Result<(), JellyfinError> {
    match response.status() {
        status if status.is_success() => Ok(()),
        StatusCode::UNAUTHORIZED => Err(JellyfinError::Unauthorized),
        StatusCode::FORBIDDEN => Err(JellyfinError::AdministratorRequired),
        status => Err(JellyfinError::Status(status)),
    }
}

async fn read_json<T: serde::de::DeserializeOwned>(response: Response) -> Result<T, JellyfinError> {
    check_status(&response)?;
    Ok(http::json(response, RESPONSE_LIMIT).await?)
}

#[cfg(test)]
#[allow(
    clippy::panic_in_result_fn,
    reason = "Test assertions intentionally fail the test, while Result propagates mock setup and request errors."
)]
mod tests {
    use std::{
        collections::HashMap,
        error::Error,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use axum::{
        Json, Router,
        extract::{Path as RoutePath, Query},
        http::HeaderMap,
        routing::{get, post},
    };
    use serde_json::Value;

    use super::*;
    use crate::test_support::MockServer;

    const USER_ID: Uuid = Uuid::from_u128(42);
    const SERIES_ID: Uuid = Uuid::from_u128(123);

    fn user(username: &str, administrator: bool, disabled: bool) -> Value {
        json!({"Id": USER_ID.simple().to_string(), "Name": username, "Policy": {"IsAdministrator": administrator, "IsDisabled": disabled}})
    }

    fn assert_service_auth(headers: &HeaderMap) {
        assert_eq!(
            headers.get(AUTHORIZATION),
            Some(&HeaderValue::from_static(
                "MediaBrowser Token=\"fake-service-key\""
            ))
        );
    }

    async fn authenticate(
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        let auth = headers
            .get(AUTHORIZATION)
            .and_then(|header| header.to_str().ok())
            .unwrap_or_default();
        assert!(auth.contains("Client=\"Downfin\""));
        assert!(auth.contains("DeviceId=\"00000000-0000-0000-0000-000000000001\""));
        assert!(!auth.contains("Token="));
        assert_eq!(body.get("Pw"), Some(&json!("mock-password")));
        let username = body
            .get("Username")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let account = match username {
            "admin" => user(username, true, false),
            "regular" => user(username, false, false),
            "disabled" => user(username, true, true),
            "unknown-policy" => {
                json!({"Id": USER_ID, "Name": username, "Policy": {"IsAdministrator": true}})
            }
            _ => return (StatusCode::UNAUTHORIZED, Json(json!({}))),
        };
        (
            StatusCode::OK,
            Json(json!({"AccessToken": format!("fake-token-{username}"), "User": account})),
        )
    }

    async fn current_user(headers: HeaderMap) -> (StatusCode, Json<Value>) {
        match headers
            .get(AUTHORIZATION)
            .and_then(|header| header.to_str().ok())
        {
            Some("MediaBrowser Token=\"fake-token-admin\"") => {
                (StatusCode::OK, Json(user("admin", true, false)))
            }
            Some("MediaBrowser Token=\"fake-token-revoked-admin\"") => {
                (StatusCode::OK, Json(user("admin", false, false)))
            }
            _ => (StatusCode::UNAUTHORIZED, Json(json!({}))),
        }
    }

    #[tokio::test]
    async fn authenticates_enabled_administrators_and_revalidates_user_tokens()
    -> Result<(), Box<dyn Error>> {
        let logout_count = Arc::new(AtomicUsize::new(0));
        let mock_count = Arc::clone(&logout_count);
        let app = Router::new()
            .route("/jellyfin/Users/AuthenticateByName", post(authenticate))
            .route("/jellyfin/Users/Me", get(current_user))
            .route(
                "/jellyfin/Sessions/Logout",
                post(move |headers: HeaderMap| {
                    let counter = Arc::clone(&mock_count);
                    async move {
                        let auth = headers
                            .get(AUTHORIZATION)
                            .and_then(|header| header.to_str().ok())
                            .unwrap_or_default();
                        assert!(auth.starts_with("MediaBrowser Token=\"fake-token-"));
                        counter.fetch_add(1, Ordering::SeqCst);
                        StatusCode::NO_CONTENT
                    }
                }),
            );
        let server = MockServer::start(app).await?;
        let base = server.url.join("jellyfin")?;
        let client = JellyfinClient::new(base.as_str(), "fake-service-key", "en")?;
        let device = Uuid::from_u128(1);
        let login = client.login("admin", "mock-password", device).await?;
        assert_eq!(
            login.user,
            Administrator {
                id: USER_ID,
                name: "admin".to_owned()
            }
        );
        assert_eq!(login.token.as_str(), "fake-token-admin");
        assert!(!format!("{login:?}").contains("fake-token-admin"));
        assert!(!format!("{client:?}").contains("fake-service-key"));
        assert_eq!(
            client.current_administrator(&login.token).await?,
            login.user
        );

        for name in ["regular", "disabled", "unknown-policy"] {
            assert!(matches!(
                client.login(name, "mock-password", device).await,
                Err(JellyfinError::AdministratorRequired)
            ));
        }
        assert_eq!(logout_count.load(Ordering::SeqCst), 3);
        assert!(matches!(
            client.login("wrong", "mock-password", device).await,
            Err(JellyfinError::Unauthorized)
        ));
        let expired = UserToken::parse("fake-token-expired".to_owned())?;
        assert!(matches!(
            client.current_administrator(&expired).await,
            Err(JellyfinError::Unauthorized)
        ));
        let revoked = UserToken::parse("fake-token-revoked-admin".to_owned())?;
        assert!(matches!(
            client.current_administrator(&revoked).await,
            Err(JellyfinError::AdministratorRequired)
        ));
        client.logout(&login.token).await?;
        assert_eq!(logout_count.load(Ordering::SeqCst), 4);
        Ok(())
    }

    async fn remote_search(
        RoutePath(kind): RoutePath<String>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> Json<Value> {
        assert_service_auth(&headers);
        if kind == "Movie" {
            assert_eq!(
                body,
                json!({"SearchInfo": {"Name": "Dune", "Year": 2021, "MetadataLanguage": "en", "IsAutomated": true}})
            );
            Json(
                json!([{"Name": "Dune", "ProductionYear": 2021, "ProviderIds": {"Tmdb":"438631"}, "Overview": "Synthetic overview", "ImageUrl": null}, {"Name": "Dune"}]),
            )
        } else {
            assert_eq!(kind, "Series");
            assert_eq!(
                body,
                json!({"SearchInfo": {"Name": "Game of Thrones", "MetadataLanguage": "en", "IsAutomated": true}})
            );
            Json(
                json!([{"Name": "Game of Thrones", "ProductionYear": 2011, "ProviderIds": {"Tvdb":"121361", "Imdb": null}}]),
            )
        }
    }

    async fn library_search(
        headers: HeaderMap,
        Query(query): Query<HashMap<String, String>>,
    ) -> Json<Value> {
        assert_service_auth(&headers);
        for (key, value) in [
            ("SearchTerm", "Game of Thrones"),
            ("IncludeItemTypes", "Series"),
            ("Recursive", "true"),
            ("Fields", "Path,ProviderIds,Overview"),
            ("StartIndex", "0"),
        ] {
            assert_eq!(query.get(key).map(String::as_str), Some(value));
        }
        Json(
            json!({"TotalRecordCount": 1, "Items": [{"Id": SERIES_ID, "Name": "Game of Thrones", "Type": "Series", "ProductionYear": 2011, "Path": "/media/series/Game of Thrones (2011)", "ProviderIds": {"Tvdb":"121361"}}]}),
        )
    }

    async fn episodes(
        RoutePath(id): RoutePath<String>,
        headers: HeaderMap,
        Query(query): Query<HashMap<String, String>>,
    ) -> Json<Value> {
        assert_service_auth(&headers);
        assert_eq!(id, SERIES_ID.simple().to_string());
        assert_eq!(query.get("Season").map(String::as_str), Some("5"));
        Json(
            json!({"TotalRecordCount": 1, "Items": [{"Id": Uuid::from_u128(124), "Name": "The Wars to Come", "Type":"Episode", "IndexNumber": 1, "ParentIndexNumber": 5}]}),
        )
    }

    #[tokio::test]
    async fn looks_up_movie_series_and_episode_metadata_and_notifies_jellyfin()
    -> Result<(), Box<dyn Error>> {
        let server = MockServer::start(Router::new()
            .route("/jellyfin/Items/RemoteSearch/{kind}", post(remote_search))
            .route("/jellyfin/Items", get(library_search))
            .route("/jellyfin/Shows/{id}/Episodes", get(episodes))
            .route("/jellyfin/Library/Media/Updated", post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_service_auth(&headers);
                assert_eq!(body, json!({"Updates": [{"Path": "/media/movie.mkv", "UpdateType": "Created"}]}));
                StatusCode::NO_CONTENT
            }))).await?;
        let client = JellyfinClient::new(
            server.url.join("jellyfin/")?.as_str(),
            "fake-service-key",
            "en",
        )?;
        let matches = client
            .search_remote(MediaKind::Movie, "Dune", Some(2021))
            .await?;
        assert_eq!(matches.len(), 2);
        let first = matches.first().ok_or("missing movie result")?;
        assert_eq!(first.production_year, Some(2021));
        assert_eq!(
            first
                .provider_ids
                .as_ref()
                .and_then(|ids| ids.get("Tmdb"))
                .and_then(Option::as_deref),
            Some("438631")
        );
        assert_eq!(matches.last().and_then(|movie| movie.production_year), None);

        let matches = client
            .search_remote(MediaKind::Episode, "Game of Thrones", None)
            .await?;
        assert_eq!(
            matches.first().and_then(|series| series.name.as_deref()),
            Some("Game of Thrones")
        );
        let page = client
            .search_library(MediaKind::Episode, "Game of Thrones", 0)
            .await?;
        assert_eq!(page.total_record_count, Some(1));
        let series = page.items.first().ok_or("missing local series")?;
        assert_eq!(series.id, SERIES_ID);
        assert_eq!(
            series.path.as_deref(),
            Some("/media/series/Game of Thrones (2011)")
        );
        let page = client.episodes(series.id, 5).await?;
        let episode = page.items.first().ok_or("missing episode")?;
        assert_eq!(episode.index_number, Some(1));
        assert_eq!(episode.parent_index_number, Some(5));
        assert_eq!(episode.name.as_deref(), Some("The Wars to Come"));
        client.notify_added(Path::new("/media/movie.mkv")).await?;
        assert!(matches!(
            client.notify_added(Path::new("relative.mkv")).await,
            Err(JellyfinError::InvalidPath)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn does_not_follow_jellyfin_redirects() -> Result<(), Box<dyn Error>> {
        let server = MockServer::start(
            Router::new()
                .route(
                    "/Items/RemoteSearch/Movie",
                    post(|| async {
                        (
                            StatusCode::TEMPORARY_REDIRECT,
                            [("location", "/unexpected")],
                        )
                    }),
                )
                .route("/unexpected", post(|| async { Json(json!([])) })),
        )
        .await?;
        let client = JellyfinClient::new(server.url.as_str(), "fake-service-key", "en")?;
        assert!(matches!(
            client.search_remote(MediaKind::Movie, "title", None).await,
            Err(JellyfinError::Status(StatusCode::TEMPORARY_REDIRECT))
        ));
        Ok(())
    }
}

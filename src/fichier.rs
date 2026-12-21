use std::{fmt, io, net::IpAddr, str::FromStr, sync::Arc, time::Duration};

use reqwest::{
    Client, Response, StatusCode,
    dns::{Addrs, Name, Resolve, Resolving},
    header::{ACCEPT_ENCODING, AUTHORIZATION, CONTENT_ENCODING, CONTENT_RANGE, HeaderValue},
    redirect::Policy,
};
use serde::Deserialize;
use serde_json::json;
use thiserror::Error;
use tokio::{
    io::{AsyncWrite, AsyncWriteExt},
    sync::Mutex,
    time::Instant,
};
use url::Url;

use crate::http::{self, HttpError};

const API_BASE_URL: &str = "https://api.1fichier.com/v1/";
const API_RESPONSE_LIMIT: usize = 64 * 1024;

#[derive(Clone, Eq, PartialEq)]
pub struct FileLink(String);

impl FileLink {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for FileLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FileLink([redacted])")
    }
}

impl FromStr for FileLink {
    type Err = FichierError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let input = input.trim();
        if input.len() > 2048 || input.chars().any(char::is_control) {
            return Err(FichierError::InvalidLink);
        }
        let url = Url::parse(input).map_err(|_| FichierError::InvalidLink)?;
        if !matches!(url.scheme(), "https" | "http")
            || !matches!(url.host_str(), Some("1fichier.com" | "www.1fichier.com"))
            || url.port().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/"
            || url.fragment().is_some()
        {
            return Err(FichierError::InvalidLink);
        }
        let mut query = url.query().ok_or(FichierError::InvalidLink)?.split('&');
        let id = query.next().ok_or(FichierError::InvalidLink)?;
        if !(5..=20).contains(&id.len())
            || !id.bytes().all(|byte| byte.is_ascii_alphanumeric())
            || query.any(|part| !part.starts_with("af="))
        {
            return Err(FichierError::InvalidLink);
        }
        Ok(Self(format!("https://1fichier.com/?{id}")))
    }
}

#[derive(Clone)]
pub struct DownloadUrl(Url);

impl fmt::Debug for DownloadUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DownloadUrl([redacted])")
    }
}

impl DownloadUrl {
    fn parse(value: &str) -> Result<Self, FichierError> {
        let url = Url::parse(value).map_err(|_| FichierError::UnsafeDownloadUrl)?;
        if !allowed_download_url(&url) {
            return Err(FichierError::UnsafeDownloadUrl);
        }
        Ok(Self(url))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileInfo {
    pub filename: String,
    pub size: u64,
}

#[derive(Debug, Error)]
pub enum FichierError {
    #[error("expected a 1fichier file link in the form https://1fichier.com/?FILE_ID")]
    InvalidLink,
    #[error("invalid 1fichier API key configuration")]
    InvalidApiKey,
    #[error("1fichier rejected the API credentials")]
    Unauthorized,
    #[error("the source file is unavailable")]
    Unavailable,
    #[error("the source link is restricted or may require a password")]
    Restricted,
    #[error("the source link requires a 1fichier password")]
    PasswordProtected,
    #[error("1fichier rate limit or bandwidth limit reached")]
    RateLimited,
    #[error("1fichier temporarily unavailable (HTTP {0})")]
    Temporary(StatusCode),
    #[error("1fichier reported an error (HTTP {status}, provider code {code:?})")]
    Rejected {
        status: StatusCode,
        code: Option<u16>,
    },
    #[error("1fichier returned incomplete or invalid file details")]
    InvalidFileInfo,
    #[error("1fichier returned no valid download authorization")]
    InvalidToken,
    #[error("1fichier returned an unsafe download destination")]
    UnsafeDownloadUrl,
    #[error("1fichier download failed (HTTP {0})")]
    DownloadStatus(StatusCode),
    #[error("1fichier returned an encoded or partial download")]
    InvalidDownloadResponse,
    #[error("download size mismatch (expected {expected} bytes, received {actual})")]
    SizeMismatch { expected: u64, actual: u64 },
    #[error("download byte count exceeds supported range")]
    SizeOverflow,
    #[error("could not write the download: {0}")]
    Write(#[from] io::Error),
    #[error(transparent)]
    Http(#[from] HttpError),
}

impl FichierError {
    pub const fn transient(&self) -> bool {
        match self {
            Self::RateLimited
            | Self::Temporary(_)
            | Self::SizeMismatch { .. }
            | Self::Http(HttpError::Timeout | HttpError::Connect | HttpError::Transport) => true,
            Self::DownloadStatus(status) => {
                matches!(status.as_u16(), 401 | 403 | 404 | 410 | 429 | 500..=599)
            }
            _ => false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct FichierClient {
    api: Client,
    downloads: Client,
    base_url: Url,
    authorization: HeaderValue,
    next_request: Arc<Mutex<Instant>>,
    pacing: Duration,
    #[cfg(test)]
    local_mock: bool,
}

impl FichierClient {
    #[allow(
        clippy::missing_panics_doc,
        reason = "The fixed, valid provider URL literal is the only expression that could panic according to the lint."
    )]
    pub fn new(api_key: &str) -> Result<Self, FichierError> {
        let api = http::client_builder()
            .dns_resolver(PublicProviderDns)
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(HttpError::from)?;
        let downloads = http::client_builder()
            .dns_resolver(PublicProviderDns)
            .redirect(download_redirect_policy())
            .build()
            .map_err(HttpError::from)?;
        let base_url = Url::parse(API_BASE_URL).expect("valid 1fichier API URL");
        Self::with_clients(api_key, base_url, api, downloads)
    }

    fn with_clients(
        api_key: &str,
        base_url: Url,
        api: Client,
        downloads: Client,
    ) -> Result<Self, FichierError> {
        if api_key.is_empty() || api_key.bytes().any(|byte| !byte.is_ascii_graphic()) {
            return Err(FichierError::InvalidApiKey);
        }
        let mut authorization = HeaderValue::from_str(&format!("Bearer {api_key}"))
            .map_err(|_| FichierError::InvalidApiKey)?;
        authorization.set_sensitive(true);
        Ok(Self {
            api,
            downloads,
            base_url,
            authorization,
            next_request: Arc::new(Mutex::new(Instant::now())),
            pacing: Duration::from_secs(1),
            #[cfg(test)]
            local_mock: false,
        })
    }

    #[cfg(test)]
    pub(crate) fn local_mock(base_url: Url) -> Result<Self, FichierError> {
        let http = http::client_builder()
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(HttpError::from)?;
        let downloads = http::client_builder().build().map_err(HttpError::from)?;
        let mut client = Self::with_clients("fake-premium-key", base_url, http, downloads)?;
        client.local_mock = true;
        client.pacing = Duration::ZERO;
        Ok(client)
    }

    pub async fn file_info(&self, link: &FileLink) -> Result<FileInfo, FichierError> {
        let reply = self
            .post("file/info.cgi", &json!({"url": link.as_str()}))
            .await?;
        if reply.pass.is_some_and(|pass| pass != 0) {
            return Err(FichierError::PasswordProtected);
        }
        let filename = reply.filename.ok_or(FichierError::InvalidFileInfo)?;
        if filename.trim().is_empty()
            || filename.len() > 255
            || matches!(filename.as_str(), "." | "..")
            || filename.contains(['/', '\\'])
            || filename.chars().any(char::is_control)
        {
            return Err(FichierError::InvalidFileInfo);
        }
        let size = reply
            .size
            .filter(|size| *size > 0)
            .ok_or(FichierError::InvalidFileInfo)?;
        Ok(FileInfo { filename, size })
    }

    pub async fn authorize_download(&self, link: &FileLink) -> Result<DownloadUrl, FichierError> {
        let reply = self
            .post(
                "download/get_token.cgi",
                &json!({"url": link.as_str(), "single": 1}),
            )
            .await?;
        if reply.status.as_deref() != Some("OK") {
            return Err(FichierError::InvalidToken);
        }
        let value = reply.url.as_deref().ok_or(FichierError::InvalidToken)?;
        #[cfg(test)]
        if self.local_mock {
            let url = Url::parse(value).map_err(|_| FichierError::UnsafeDownloadUrl)?;
            if url.origin() == self.base_url.origin() {
                return Ok(DownloadUrl(url));
            }
        }
        DownloadUrl::parse(value)
    }

    /// Downloads a single response, bounding the written bytes to the reserved file size.
    /// The caller owns staging, disk-space enforcement, cancellation and retry decisions.
    pub async fn download_to(
        &self,
        url: &DownloadUrl,
        expected_size: u64,
        writer: &mut (impl AsyncWrite + Unpin),
    ) -> Result<(), FichierError> {
        let response = self
            .downloads
            .get(url.0.clone())
            .header(ACCEPT_ENCODING, "identity")
            .send()
            .await
            .map_err(HttpError::from)?;
        write_response(response, expected_size, writer).await
    }

    async fn post(
        &self,
        endpoint: &str,
        body: &serde_json::Value,
    ) -> Result<ApiReply, FichierError> {
        // All workers share the same premium key and its provider request limit.
        let mut next = self.next_request.lock().await;
        tokio::time::sleep_until(*next).await;
        let now = Instant::now();
        *next = now.checked_add(self.pacing).unwrap_or(now);
        let url = self
            .base_url
            .join(endpoint)
            .expect("valid relative API endpoint");
        let response = self
            .api
            .post(url)
            .header(AUTHORIZATION, self.authorization.clone())
            .json(body)
            .send()
            .await
            .map_err(HttpError::from)?;
        let status = response.status();
        let reply: Result<ApiReply, _> = http::json(response, API_RESPONSE_LIMIT).await;
        if !status.is_success()
            || reply
                .as_ref()
                .is_ok_and(|reply| reply.status.as_deref().is_some_and(|status| status != "OK"))
        {
            let error = provider_error(status, reply.ok().as_ref());
            if matches!(error, FichierError::RateLimited) && !self.pacing.is_zero() {
                let now = Instant::now();
                *next = now.checked_add(Duration::from_secs(30)).unwrap_or(now);
            }
            drop(next);
            return Err(error);
        }
        drop(next);
        Ok(reply?)
    }
}

#[derive(Deserialize)]
struct ApiReply {
    #[serde(alias = "Status")]
    status: Option<String>,
    #[serde(alias = "Message")]
    message: Option<String>,
    filename: Option<String>,
    size: Option<u64>,
    pass: Option<u8>,
    url: Option<String>,
}

fn provider_error(status: StatusCode, reply: Option<&ApiReply>) -> FichierError {
    let message = reply
        .and_then(|reply| reply.message.as_deref())
        .unwrap_or_default();
    let code = message.rsplit_once('#').and_then(|(_, tail)| {
        tail.trim()
            .split(|c: char| !c.is_ascii_digit())
            .next()?
            .parse()
            .ok()
    });
    match (status.as_u16(), code) {
        (429 | 509, _) | (_, Some(374 | 412)) => FichierError::RateLimited,
        (401, _) | (_, Some(93)) => FichierError::Unauthorized,
        (404 | 410, _) | (_, Some(469)) => FichierError::Unavailable,
        (_, Some(631)) => FichierError::Restricted,
        (500..=599, _) => FichierError::Temporary(status),
        _ if message.to_ascii_lowercase().contains("password") => FichierError::PasswordProtected,
        _ => FichierError::Rejected { status, code },
    }
}

async fn write_response(
    mut response: Response,
    expected_size: u64,
    writer: &mut (impl AsyncWrite + Unpin),
) -> Result<(), FichierError> {
    if response.status() != StatusCode::OK {
        return Err(FichierError::DownloadStatus(response.status()));
    }
    if response.headers().contains_key(CONTENT_RANGE)
        || response
            .headers()
            .get_all(CONTENT_ENCODING)
            .iter()
            .any(|value| !value.as_bytes().eq_ignore_ascii_case(b"identity"))
    {
        return Err(FichierError::InvalidDownloadResponse);
    }
    if let Some(actual) = response.content_length()
        && actual != expected_size
    {
        return Err(FichierError::SizeMismatch {
            expected: expected_size,
            actual,
        });
    }
    let mut written = 0u64;
    while let Some(chunk) = response.chunk().await.map_err(HttpError::from)? {
        let size = u64::try_from(chunk.len()).map_err(|_| FichierError::SizeOverflow)?;
        written = written
            .checked_add(size)
            .ok_or(FichierError::SizeOverflow)?;
        if written > expected_size {
            return Err(FichierError::SizeMismatch {
                expected: expected_size,
                actual: written,
            });
        }
        writer.write_all(&chunk).await?;
    }
    if written != expected_size {
        return Err(FichierError::SizeMismatch {
            expected: expected_size,
            actual: written,
        });
    }
    writer.flush().await?;
    Ok(())
}

fn provider_host(host: &str) -> bool {
    host == "1fichier.com" || host.ends_with(".1fichier.com")
}

fn allowed_download_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && url.domain().is_some_and(provider_host)
}

fn download_redirect_policy() -> Policy {
    Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 || !allowed_download_url(attempt.url()) {
            attempt.error("unsafe or excessive download redirects")
        } else {
            attempt.follow()
        }
    })
}

#[derive(Debug)]
struct PublicProviderDns;

impl Resolve for PublicProviderDns {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            if !provider_host(name.as_str()) {
                return Err(io::Error::other("unexpected provider hostname").into());
            }
            let addresses = tokio::net::lookup_host((name.as_str(), 0))
                .await?
                .collect::<Vec<_>>();
            if addresses.is_empty()
                || addresses
                    .iter()
                    .any(|address| !public_address(address.ip()))
            {
                return Err(io::Error::other("unsafe provider DNS resolution").into());
            }
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

const fn public_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => !matches!(
            ip.octets(),
            [0 | 10 | 127 | 224..=255, ..]
                | [100, 64..=127, ..]
                | [169, 254, ..]
                | [172, 16..=31, ..]
                | [192, 0, 0 | 2, _]
                | [192, 88, 99, _]
                | [192, 168, ..]
                | [198, 18 | 19, ..]
                | [198, 51, 100, _]
                | [203, 0, 113, _]
        ),
        IpAddr::V6(ip) => {
            matches!(ip.segments(), [0x2000..=0x3fff, ..])
                && !matches!(
                    ip.segments(),
                    [0x2001, 0..=0x01ff | 0x0db8, ..] | [0x2002 | 0x3fff, ..]
                )
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::panic_in_result_fn,
    reason = "Test assertions intentionally fail the test, while Result propagates mock setup and request errors."
)]
mod tests {
    use std::{error::Error, net::Ipv4Addr};

    use axum::{
        Json, Router,
        http::HeaderMap,
        routing::{get, post},
    };
    use serde_json::Value;
    use tokio::{io::AsyncReadExt, net::TcpListener};

    use super::*;
    use crate::test_support::MockServer;

    #[test]
    fn normalizes_only_supported_file_links() -> Result<(), FichierError> {
        let link: FileLink = " http://www.1fichier.com/?Abc123&af=1234 ".parse()?;
        assert_eq!(link.as_str(), "https://1fichier.com/?Abc123");
        assert!(!format!("{link:?}").contains("Abc123"));
        for input in [
            "https://1fichier.com.evil.example/?abc123",
            "https://1fichier.com@localhost/?abc123",
            "https://user@1fichier.com/?abc123",
            "https://1fichier.com:8080/?abc123",
            "https://1fichier.com/dir/abc123",
            "https://1fichier.com/?abc123&pass=secret",
            "https://1fichier.com/?abc%2F123",
            "https://1fichier.com/?",
            "https://1fichier.com/?id=abc123",
        ] {
            assert!(
                matches!(input.parse::<FileLink>(), Err(FichierError::InvalidLink)),
                "{input}"
            );
        }
        Ok(())
    }

    #[test]
    fn validates_download_destinations_and_resolved_addresses() -> Result<(), Box<dyn Error>> {
        assert!(DownloadUrl::parse("https://a-1.1fichier.com/fake-token").is_ok());
        for url in [
            "http://a-1.1fichier.com/token",
            "https://1fichier.com.evil.example/token",
            "https://a-1.1fichier.com:8000/token",
            "https://user@1fichier.com/token",
            "https://127.0.0.1/token",
            "https://[::1]/token",
            "https://localhost/token",
        ] {
            assert!(
                matches!(
                    DownloadUrl::parse(url),
                    Err(FichierError::UnsafeDownloadUrl)
                ),
                "{url}"
            );
        }
        for address in [
            "0.0.0.0",
            "10.1.2.3",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "192.168.0.1",
            "100.64.0.1",
            "198.18.0.1",
            "224.0.0.1",
            "::1",
            "fc00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "2001:db8::1",
        ] {
            assert!(!public_address(address.parse()?), "{address}");
        }
        assert!(public_address("8.8.8.8".parse()?));
        assert!(public_address("2606:4700::1111".parse()?));
        Ok(())
    }

    fn mock_client(url: &Url) -> Result<FichierClient, Box<dyn Error>> {
        let http = http::client_builder()
            .timeout(Duration::from_secs(5))
            .build()?;
        let downloads = http::client_builder()
            .redirect(download_redirect_policy())
            .timeout(Duration::from_secs(5))
            .build()?;
        let mut client =
            FichierClient::with_clients("fake-premium-key", url.clone(), http, downloads)?;
        client.pacing = Duration::ZERO;
        Ok(client)
    }

    fn assert_api_auth(headers: &HeaderMap) {
        assert_eq!(
            headers.get(AUTHORIZATION),
            Some(&HeaderValue::from_static("Bearer fake-premium-key"))
        );
    }

    async fn info(headers: HeaderMap, Json(body): Json<Value>) -> (StatusCode, Json<Value>) {
        assert_api_auth(&headers);
        let (status, data) = match body.get("url").and_then(Value::as_str) {
            Some("https://1fichier.com/?owned123" | "https://1fichier.com/?shared456") => (
                StatusCode::OK,
                json!({"filename": "Season.7z", "size": 20_000_000_001u64, "pass": 0}),
            ),
            Some("https://1fichier.com/?private123") => (
                StatusCode::FORBIDDEN,
                json!({"status": "KO", "message": "Resource not allowed #631"}),
            ),
            Some("https://1fichier.com/?missing123") => (
                StatusCode::NOT_FOUND,
                json!({"status": "KO", "message": "Resource not found #469"}),
            ),
            Some("https://1fichier.com/?limited123") => (
                StatusCode::FORBIDDEN,
                json!({"status": "KO", "message": "Flood detected #412"}),
            ),
            Some("https://1fichier.com/?locked123") => (
                StatusCode::OK,
                json!({"filename": "locked.zip", "size": 10, "pass": 1}),
            ),
            Some("https://1fichier.com/?badsize123") => {
                (StatusCode::OK, json!({"filename": "bad.zip"}))
            }
            Some("https://1fichier.com/?escaped123") => (
                StatusCode::OK,
                json!({"filename": "../bad.mkv", "size": 10}),
            ),
            _ => (StatusCode::UNAUTHORIZED, json!({"status": "KO"})),
        };
        (status, Json(data))
    }

    async fn authorize(headers: HeaderMap, Json(body): Json<Value>) -> Json<Value> {
        assert_api_auth(&headers);
        assert_eq!(body.get("single"), Some(&json!(1)));
        match body.get("url").and_then(Value::as_str) {
            Some("https://1fichier.com/?owned123" | "https://1fichier.com/?shared456") => {
                Json(json!({"Status": "OK", "url": "https://a-1.1fichier.com/fake-token"}))
            }
            Some("https://1fichier.com/?unsafe123") => {
                Json(json!({"status": "OK", "url": "https://localhost/download"}))
            }
            _ => Json(json!({"status": "KO", "message": "Request rejected"})),
        }
    }

    #[tokio::test]
    async fn resolves_owned_and_shared_files_with_the_same_premium_api()
    -> Result<(), Box<dyn Error>> {
        let server = MockServer::start(
            Router::new()
                .route("/v1/file/info.cgi", post(info))
                .route("/v1/download/get_token.cgi", post(authorize)),
        )
        .await?;
        let client = mock_client(&server.url.join("v1/")?)?;
        for link in [
            "https://1fichier.com/?owned123",
            "https://1fichier.com/?shared456",
        ] {
            let link = link.parse()?;
            let details = client.file_info(&link).await?;
            assert_eq!(details.filename, "Season.7z");
            assert_eq!(details.size, 20_000_000_001);
            let token = client.authorize_download(&link).await?;
            assert_eq!(token.0.as_str(), "https://a-1.1fichier.com/fake-token");
            assert!(!format!("{token:?}").contains("fake-token"));
        }
        assert!(!format!("{client:?}").contains("fake-premium-key"));
        assert!(matches!(
            client
                .authorize_download(&"https://1fichier.com/?unsafe123".parse()?)
                .await,
            Err(FichierError::UnsafeDownloadUrl)
        ));
        assert!(matches!(
            client
                .authorize_download(&"https://1fichier.com/?reject123".parse()?)
                .await,
            Err(FichierError::Rejected { .. })
        ));
        Ok(())
    }

    #[tokio::test]
    async fn classifies_provider_failures() -> Result<(), Box<dyn Error>> {
        let server = MockServer::start(Router::new().route("/file/info.cgi", post(info))).await?;
        let client = mock_client(&server.url)?;
        for (id, expected) in [
            ("private123", "restricted"),
            ("missing123", "missing"),
            ("limited123", "rate"),
            ("locked123", "password"),
            ("badsize123", "invalid"),
            ("escaped123", "invalid"),
            ("unauthorized123", "unauthorized"),
        ] {
            let result = client
                .file_info(&format!("https://1fichier.com/?{id}").parse()?)
                .await;
            assert!(
                matches!(
                    (result, expected),
                    (Err(FichierError::Restricted), "restricted")
                        | (Err(FichierError::Unavailable), "missing")
                        | (Err(FichierError::RateLimited), "rate")
                        | (Err(FichierError::PasswordProtected), "password")
                        | (Err(FichierError::InvalidFileInfo), "invalid")
                        | (Err(FichierError::Unauthorized), "unauthorized")
                ),
                "{id}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn downloads_without_api_credentials_and_checks_content_length()
    -> Result<(), Box<dyn Error>> {
        let server = MockServer::start(
            Router::new()
                .route(
                    "/download",
                    get(|headers: HeaderMap| async move {
                        assert!(headers.get(AUTHORIZATION).is_none());
                        assert_eq!(
                            headers.get(ACCEPT_ENCODING),
                            Some(&HeaderValue::from_static("identity"))
                        );
                        "synthetic media"
                    }),
                )
                .route(
                    "/redirect",
                    get(|| async { (StatusCode::TEMPORARY_REDIRECT, [("location", "/download")]) }),
                ),
        )
        .await?;
        let client = mock_client(&server.url)?;
        let url = DownloadUrl(server.url.join("download")?);
        let mut output = Vec::new();
        client.download_to(&url, 15, &mut output).await?;
        assert_eq!(output, b"synthetic media");
        output.clear();
        assert!(matches!(
            client.download_to(&url, 16, &mut output).await,
            Err(FichierError::SizeMismatch {
                expected: 16,
                actual: 15
            })
        ));
        assert_eq!(output, [] as [u8; 0]);
        let redirect = DownloadUrl(server.url.join("redirect")?);
        assert!(matches!(
            client.download_to(&redirect, 15, &mut output).await,
            Err(FichierError::Http(HttpError::Redirect))
        ));
        Ok(())
    }

    async fn raw_download(
        response: &'static [u8],
        expected: u64,
    ) -> Result<(Result<(), FichierError>, Vec<u8>), Box<dyn Error>> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            let mut request = [0; 1024];
            let _count = socket.read(&mut request).await?;
            socket.write_all(response).await?;
            socket.shutdown().await
        });
        let client = mock_client(&base)?;
        let mut output = Vec::new();
        let result = client
            .download_to(&DownloadUrl(base), expected, &mut output)
            .await;
        server.await??;
        Ok((result, output))
    }

    #[tokio::test]
    async fn bounds_chunked_and_interrupted_downloads() -> Result<(), Box<dyn Error>> {
        let (result, output) = raw_download(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n3\r\ndef\r\n0\r\n\r\n", 6).await?;
        result?;
        assert_eq!(output, b"abcdef");
        let (result, output) = raw_download(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n3\r\ndef\r\n0\r\n\r\n", 5).await?;
        assert!(matches!(
            result,
            Err(FichierError::SizeMismatch {
                expected: 5,
                actual: 6
            })
        ));
        assert!(output.len() <= 5);
        let (result, _) = raw_download(
            b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabc",
            6,
        )
        .await?;
        assert!(matches!(result, Err(FichierError::Http(_))));
        let (result, output) = raw_download(b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc", 3).await?;
        assert!(matches!(result, Err(FichierError::InvalidDownloadResponse)));
        assert_eq!(output, [] as [u8; 0]);
        Ok(())
    }
}

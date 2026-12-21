use std::{
    collections::HashMap,
    fmt,
    net::IpAddr,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use axum::http::{HeaderMap, HeaderValue, header::COOKIE};
use thiserror::Error;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::{
    db::{Database, DbError, Session},
    jellyfin::{Administrator, JellyfinClient, JellyfinError, UserToken},
};

const SESSION_LIFETIME: Duration = Duration::from_hours(168);
const REVALIDATE_AFTER: i64 = 5 * 60;
const LOGIN_WINDOW: Duration = Duration::from_secs(60);
const LOGIN_ATTEMPTS: u8 = 5;
const GLOBAL_LOGIN_ATTEMPTS: u8 = 60;

#[derive(Debug, Error)]
pub enum AuthError {
    #[error("sign in with an enabled Jellyfin administrator account")]
    Unauthenticated,
    #[error("the username or password was rejected")]
    Credentials,
    #[error("an enabled Jellyfin administrator account is required")]
    AdministratorRequired,
    #[error("this form has expired or its security token is invalid; reload the page")]
    Csrf,
    #[error("too many sign-in attempts; try again in one minute")]
    Throttled,
    #[error("could not verify authorization with Jellyfin")]
    Unavailable,
    #[error(transparent)]
    Database(#[from] DbError),
}

pub struct Auth {
    db: Database,
    jellyfin: JellyfinClient,
    secure: bool,
    attempts: Mutex<Attempts>,
}

impl fmt::Debug for Auth {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Auth")
            .field("secure", &self.secure)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
struct Attempts {
    clients: HashMap<IpAddr, u8>,
    total: u8,
    start: Instant,
}

#[derive(Clone)]
pub struct SignedIn {
    pub administrator: Administrator,
    pub csrf: Uuid,
}

impl fmt::Debug for SignedIn {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SignedIn")
            .field("administrator", &self.administrator)
            .finish_non_exhaustive()
    }
}

impl Auth {
    pub fn new(db: Database, jellyfin: JellyfinClient, secure: bool) -> Self {
        Self {
            db,
            jellyfin,
            secure,
            attempts: Mutex::new(Attempts {
                clients: HashMap::new(),
                total: 0,
                start: Instant::now(),
            }),
        }
    }

    pub fn login_challenge(&self) -> (Uuid, HeaderValue) {
        let token = Uuid::new_v4();
        (token, self.cookie(self.login_name(), Some(token), 600))
    }

    pub async fn login(
        &self,
        headers: &HeaderMap,
        peer: IpAddr,
        csrf: Uuid,
        username: &str,
        password: &str,
    ) -> Result<HeaderValue, AuthError> {
        if read_cookie(headers, self.login_name()) != Some(csrf) {
            return Err(AuthError::Csrf);
        }
        self.limit(peer).await?;
        if username.trim().is_empty() || username.len() > 255 || password.len() > 4096 {
            return Err(AuthError::Credentials);
        }
        let login = self
            .jellyfin
            .login(username, password, Uuid::new_v4())
            .await
            .map_err(|error| match error {
                JellyfinError::Unauthorized => AuthError::Credentials,
                JellyfinError::AdministratorRequired => AuthError::AdministratorRequired,
                _ => AuthError::Unavailable,
            })?;
        let session = match self.db.create_session(&login, SESSION_LIFETIME).await {
            Ok(session) => session,
            Err(error) => {
                drop(self.jellyfin.logout(&login.token).await);
                return Err(error.into());
            }
        };
        // Rotate the browser's session on successful sign-in.
        if let Some(old) = read_cookie(headers, self.session_name())
            && let Some(old) = self.db.session(old).await?
        {
            self.db.delete_session(old.id).await?;
            if let Ok(token) = UserToken::parse(old.token) {
                drop(self.jellyfin.logout(&token).await);
            }
        }
        Ok(self.cookie(
            self.session_name(),
            Some(session.id),
            SESSION_LIFETIME.as_secs(),
        ))
    }

    pub async fn authorize(
        &self,
        headers: &HeaderMap,
        csrf: Option<Uuid>,
    ) -> Result<SignedIn, AuthError> {
        let session = self.session(headers).await?;
        if csrf.is_some_and(|csrf| csrf != session.csrf) {
            return Err(AuthError::Csrf);
        }
        let mut user = Administrator {
            id: session.user_id,
            name: session.username,
        };
        if csrf.is_some() || now().saturating_sub(session.validated_at) >= REVALIDATE_AFTER {
            let Ok(token) = UserToken::parse(session.token) else {
                self.db.delete_session(session.id).await?;
                return Err(AuthError::Unauthenticated);
            };
            match self.jellyfin.current_administrator(&token).await {
                Ok(current) if current.id == user.id => {
                    if !self.db.revalidate_session(session.id, &current).await? {
                        return Err(AuthError::Unauthenticated);
                    }
                    user = current;
                }
                Ok(_)
                | Err(
                    JellyfinError::Unauthorized
                    | JellyfinError::AdministratorRequired
                    | JellyfinError::InvalidUser,
                ) => {
                    self.db.delete_session(session.id).await?;
                    return Err(AuthError::Unauthenticated);
                }
                Err(_) => return Err(AuthError::Unavailable),
            }
        }
        Ok(SignedIn {
            administrator: user,
            csrf: session.csrf,
        })
    }

    pub async fn logout(&self, headers: &HeaderMap, csrf: Uuid) -> Result<HeaderValue, AuthError> {
        let session = self.session(headers).await?;
        if session.csrf != csrf {
            return Err(AuthError::Csrf);
        }
        self.db.delete_session(session.id).await?;
        if let Ok(token) = UserToken::parse(session.token)
            && let Err(error) = self.jellyfin.logout(&token).await
        {
            tracing::warn!(%error, "Jellyfin logout failed after local session ended");
        }
        Ok(self.cookie(self.session_name(), None, 0))
    }

    async fn session(&self, headers: &HeaderMap) -> Result<Session, AuthError> {
        let id = read_cookie(headers, self.session_name()).ok_or(AuthError::Unauthenticated)?;
        self.db.session(id).await?.ok_or(AuthError::Unauthenticated)
    }

    async fn limit(&self, client: IpAddr) -> Result<(), AuthError> {
        let mut attempts = self.attempts.lock().await;
        if attempts.start.elapsed() >= LOGIN_WINDOW {
            attempts.clients.clear();
            attempts.total = 0;
            attempts.start = Instant::now();
        }
        if attempts.total >= GLOBAL_LOGIN_ATTEMPTS
            || attempts.clients.get(&client).copied().unwrap_or_default() >= LOGIN_ATTEMPTS
        {
            return Err(AuthError::Throttled);
        }
        attempts.total = attempts.total.saturating_add(1);
        let count = attempts.clients.entry(client).or_default();
        *count = count.saturating_add(1);
        drop(attempts);
        Ok(())
    }

    const fn session_name(&self) -> &'static str {
        if self.secure {
            "__Host-downfin"
        } else {
            "downfin"
        }
    }

    const fn login_name(&self) -> &'static str {
        if self.secure {
            "__Host-downfin-login"
        } else {
            "downfin-login"
        }
    }

    fn cookie(&self, name: &str, value: Option<Uuid>, max_age: u64) -> HeaderValue {
        let value = value.map_or_else(String::new, |value| value.to_string());
        let secure = if self.secure { "; Secure" } else { "" };
        let mut header = HeaderValue::from_str(&format!(
            "{name}={value}; Path=/; Max-Age={max_age}; HttpOnly; SameSite=Strict{secure}"
        ))
        .expect("fixed cookie name and UUID value make a valid header");
        header.set_sensitive(true);
        header
    }
}

fn read_cookie(headers: &HeaderMap, expected: &str) -> Option<Uuid> {
    let mut values = headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|header| header.to_str().ok())
        .flat_map(|header| header.split(';'))
        .filter_map(|part| part.trim().split_once('='))
        .filter(|(name, _)| *name == expected)
        .map(|(_, value)| value);
    let value = values.next()?;
    // Reject ambiguous duplicate cookies, including cookies with another path.
    if values.next().is_some() {
        return None;
    }
    Uuid::parse_str(value).ok()
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_secs()).ok())
        .unwrap_or_default()
}

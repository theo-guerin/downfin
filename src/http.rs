use std::time::Duration;

use reqwest::{Client, ClientBuilder, Response, redirect::Policy};
use serde::de::DeserializeOwned;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum HttpError {
    #[error("request timed out")]
    Timeout,
    #[error("could not connect to the server")]
    Connect,
    #[error("HTTP redirect was rejected")]
    Redirect,
    #[error("HTTP request failed")]
    Transport,
    #[error("HTTP response is too large")]
    ResponseTooLarge,
    #[error("invalid JSON response")]
    InvalidJson,
}

impl From<reqwest::Error> for HttpError {
    fn from(error: reqwest::Error) -> Self {
        // Request URLs and response bodies can contain credentials or download tokens.
        if error.is_timeout() {
            Self::Timeout
        } else if error.is_redirect() {
            Self::Redirect
        } else if error.is_connect() {
            Self::Connect
        } else {
            Self::Transport
        }
    }
}

pub fn client_builder() -> ClientBuilder {
    Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .referer(false)
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(60))
}

pub async fn json<T: DeserializeOwned>(
    mut response: Response,
    limit: usize,
) -> Result<T, HttpError> {
    if response
        .content_length()
        .is_some_and(|length| usize::try_from(length).map_or(true, |length| length > limit))
    {
        return Err(HttpError::ResponseTooLarge);
    }

    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > limit.saturating_sub(body.len()) {
            return Err(HttpError::ResponseTooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    // Deserialization diagnostics can include values from the body, including access tokens.
    serde_json::from_slice(&body).map_err(|_| HttpError::InvalidJson)
}

//! Downfin's media import and integration logic.

pub mod archive;
pub mod fichier;
mod http;
pub mod jellyfin;
pub mod media;

pub use http::HttpError;

#[cfg(test)]
mod test_support;

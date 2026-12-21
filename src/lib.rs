//! Downfin's media import and integration logic.

pub mod archive;
mod auth;
pub mod config;
pub mod db;
pub mod fichier;
mod http;
pub mod identify;
pub mod importer;
pub mod jellyfin;
pub mod jobs;
pub mod media;
mod staging;
pub mod storage;
pub mod web;

pub use http::HttpError;

#[cfg(test)]
mod test_support;

#[cfg(test)]
mod app_tests;

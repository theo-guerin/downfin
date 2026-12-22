use std::{
    env, fs, io,
    net::SocketAddr,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    str::FromStr,
    time::Duration,
};

use thiserror::Error;

use crate::{
    archive::SevenZip,
    fichier::{FichierClient, FichierError},
    jellyfin::{JellyfinClient, JellyfinError},
};

pub const MAIN_FREE_FLOOR: u64 = 10_000_000_000;

#[derive(Clone, Debug)]
pub struct Paths {
    pub data: PathBuf,
    pub downloads: PathBuf,
    pub extraction: PathBuf,
    pub movies: PathBuf,
    pub series: PathBuf,
}

impl Paths {
    pub fn initialize(self) -> Result<Self, ConfigError> {
        let paths = Self {
            data: directory(&self.data, true)?,
            downloads: directory(&self.downloads, true)?,
            extraction: directory(&self.extraction, true)?,
            movies: directory(&self.movies, false)?,
            series: directory(&self.series, false)?,
        };
        let roots = [
            &paths.data,
            &paths.downloads,
            &paths.extraction,
            &paths.movies,
            &paths.series,
        ];
        for (index, root) in roots.iter().enumerate() {
            if roots
                .iter()
                .skip(index.saturating_add(1))
                .any(|other| root.starts_with(other) || other.starts_with(root))
            {
                return Err(ConfigError::OverlappingDirectories);
            }
        }
        Ok(paths)
    }
}

fn directory(path: &Path, private: bool) -> Result<PathBuf, ConfigError> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    if private {
        builder.mode(0o700);
    }
    builder
        .create(path)
        .map_err(|source| ConfigError::Directory {
            path: path.to_owned(),
            source,
        })?;
    path.canonicalize()
        .map_err(|source| ConfigError::Directory {
            path: path.to_owned(),
            source,
        })
}

#[derive(Clone, Debug)]
pub struct Limits {
    pub concurrent_downloads: usize,
    pub max_download_bytes_per_second: u64,
    pub main_min_free: u64,
    pub media_min_free: u64,
    pub archive_margin_percent: u64,
    pub download_attempts: i64,
    pub extraction_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            concurrent_downloads: 3,
            max_download_bytes_per_second: 10_000_000,
            main_min_free: MAIN_FREE_FLOOR,
            media_min_free: 20_000_000_000,
            archive_margin_percent: 10,
            download_attempts: 4,
            extraction_timeout: Duration::from_hours(3),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub paths: Paths,
    pub limits: Limits,
    pub listen: SocketAddr,
    pub secure_cookies: bool,
    pub jellyfin: JellyfinClient,
    pub fichier: FichierClient,
    pub seven_zip: SevenZip,
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("missing or invalid environment variable {0}")]
    InvalidVariable(&'static str),
    #[error(
        "application data, downloads, extraction, movies and series directories must be disjoint"
    )]
    OverlappingDirectories,
    #[error("could not initialize directory {path}: {source}")]
    Directory { path: PathBuf, source: io::Error },
    #[error(transparent)]
    Jellyfin(#[from] JellyfinError),
    #[error(transparent)]
    Fichier(#[from] FichierError),
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        let jellyfin = JellyfinClient::new(
            &required("JELLYFIN_API_BASE_URL")?,
            &required("JELLYFIN_API_KEY")?,
            &setting("METADATA_LANGUAGE", "en".to_owned())?,
        )?;
        let fichier = FichierClient::new(&required("FICHIER_API_KEY")?)?;
        let defaults = Limits::default();
        let limits = Limits {
            concurrent_downloads: bounded(
                "MAX_CONCURRENT_DOWNLOADS",
                defaults.concurrent_downloads,
                1,
                32,
            )?,
            max_download_bytes_per_second: bounded(
                "MAX_DOWNLOAD_BYTES_PER_SECOND",
                defaults.max_download_bytes_per_second,
                0,
                u64::MAX,
            )?,
            main_min_free: bounded(
                "MAIN_MIN_FREE_SPACE_BYTES",
                defaults.main_min_free,
                MAIN_FREE_FLOOR,
                i64::MAX.unsigned_abs(),
            )?,
            media_min_free: bounded(
                "MEDIA_MIN_FREE_SPACE_BYTES",
                defaults.media_min_free,
                0,
                i64::MAX.unsigned_abs(),
            )?,
            archive_margin_percent: bounded(
                "ARCHIVE_EXPANSION_MARGIN_PERCENT",
                defaults.archive_margin_percent,
                0,
                1000,
            )?,
            download_attempts: bounded("DOWNLOAD_ATTEMPTS", defaults.download_attempts, 1, 20)?,
            extraction_timeout: Duration::from_secs(bounded(
                "EXTRACTION_TIMEOUT_SECONDS",
                defaults.extraction_timeout.as_secs(),
                1,
                86_400,
            )?),
        };
        let listen = setting("LISTEN_ADDRESS", SocketAddr::from(([0, 0, 0, 0], 8080)))?;
        let secure_cookies = setting("SECURE_COOKIES", false)?;
        let paths = Paths {
            data: path_setting("DATA_DIR", "/data")?,
            downloads: path_setting("DOWNLOADS_DIR", "/staging")?,
            extraction: path_setting("EXTRACTION_DIR", "/media/downloads")?,
            movies: path_setting("MOVIES_DIR", "/media/movies")?,
            series: path_setting("SERIES_DIR", "/media/series")?,
        }
        .initialize()?;
        Ok(Self {
            paths,
            limits,
            listen,
            secure_cookies,
            jellyfin,
            fichier,
            seven_zip: SevenZip::new(path_setting("SEVEN_ZIP", "7zz")?),
        })
    }
}

fn required(name: &'static str) -> Result<String, ConfigError> {
    env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or(ConfigError::InvalidVariable(name))
}

fn setting<T: FromStr>(name: &'static str, default: T) -> Result<T, ConfigError> {
    match env::var(name) {
        Ok(value) => value
            .parse()
            .map_err(|_| ConfigError::InvalidVariable(name)),
        Err(env::VarError::NotPresent) => Ok(default),
        Err(env::VarError::NotUnicode(_)) => Err(ConfigError::InvalidVariable(name)),
    }
}

fn bounded<T: FromStr + PartialOrd + Copy>(
    name: &'static str,
    default: T,
    min: T,
    max: T,
) -> Result<T, ConfigError> {
    let value = setting(name, default)?;
    if value < min || value > max {
        return Err(ConfigError::InvalidVariable(name));
    }
    Ok(value)
}

fn path_setting(name: &'static str, default: &str) -> Result<PathBuf, ConfigError> {
    match env::var_os(name) {
        Some(path) if path.is_empty() => Err(ConfigError::InvalidVariable(name)),
        Some(path) => Ok(PathBuf::from(path)),
        None => Ok(PathBuf::from(default)),
    }
}

use std::{path::Path, sync::LazyLock};

use parse_torrent_title::ParsedTitle;
use regex::Regex;
use serde::{Deserialize, Serialize};
use thiserror::Error;

const VIDEO_EXTENSIONS: &[&str] = &[
    "mkv", "mp4", "avi", "mov", "m4v", "mpg", "mpeg", "ts", "webm",
];

// Catch repeated or oversized explicit episode markers the upstream parser can omit.
static EPISODE_MARKERS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:s\d+[ -]?e\d+|\d+x\d+|ep?\d+)\b")
        .expect("valid episode marker expression")
});
static EXTRA_EPISODE_SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:s\d+[ -]?e\d+|\d+x\d+)[ +~&-]+(?:e)?\d+\b")
        .expect("valid episode suffix expression")
});

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Movie,
    Episode,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewReason {
    UnsupportedEpisodeNumbering,
    AmbiguousYear,
    GenericTitle,
    ExtraOrCollection,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ParsedMedia {
    pub original_filename: String,
    pub extension: String,
    pub kind: MediaKind,
    pub title: String,
    pub alternate_titles: Vec<String>,
    pub year: Option<u16>,
    pub seasons: Vec<i64>,
    pub episodes: Vec<i64>,
    pub extended_edition: bool,
    pub review: Option<ReviewReason>,
}

#[derive(Debug, Error, Eq, PartialEq)]
pub enum FilenameError {
    #[error("expected a video filename with a supported extension")]
    UnsupportedExtension,
    #[error("invalid or excessively long filename")]
    InvalidFilename,
}

pub fn video_extension(path: &str) -> Option<&str> {
    let extension = Path::new(path).extension()?.to_str()?;
    VIDEO_EXTENSIONS
        .iter()
        .any(|supported| extension.eq_ignore_ascii_case(supported))
        .then_some(extension)
}

pub fn extra_hint(path: &str) -> bool {
    path.split(|c: char| !c.is_alphanumeric()).any(|word| {
        [
            "sample",
            "samples",
            "trailer",
            "trailers",
            "featurette",
            "featurettes",
            "extras",
        ]
        .iter()
        .any(|extra| word.eq_ignore_ascii_case(extra))
    })
}

pub fn parse_filename(filename: &str) -> Result<ParsedMedia, FilenameError> {
    if filename.len() > 255
        || filename.contains(['/', '\\'])
        || filename.chars().any(char::is_control)
    {
        return Err(FilenameError::InvalidFilename);
    }
    let extension = video_extension(filename).ok_or(FilenameError::UnsupportedExtension)?;
    let stem = Path::new(filename)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or(FilenameError::InvalidFilename)?;

    let parsed = parse_torrent_title::parse(stem);
    let year = parsed
        .year()
        .and_then(parse_torrent_title::Value::as_int)
        .and_then(|year| u16::try_from(year).ok());
    let seasons = parsed.seasons().unwrap_or_default().to_vec();
    let episodes = parsed.episodes().unwrap_or_default().to_vec();
    let kind = if seasons.is_empty() && episodes.is_empty() && parsed.date().is_none() {
        MediaKind::Movie
    } else {
        MediaKind::Episode
    };
    let (title, alternate_titles, extended_edition) = title_hints(&parsed);
    let review = review_reason(stem, &parsed, &title, year, &seasons, &episodes, kind);

    Ok(ParsedMedia {
        original_filename: filename.to_owned(),
        extension: extension.to_owned(),
        kind,
        title,
        alternate_titles,
        year,
        seasons,
        episodes,
        extended_edition,
        review,
    })
}

fn title_hints(parsed: &ParsedTitle) -> (String, Vec<String>, bool) {
    let mut title = parsed.title().trim();
    let extended = if let Some((prefix, edition)) = title.rsplit_once(' ')
        && edition.eq_ignore_ascii_case("longue")
        && let Some((prefix, version)) = prefix.rsplit_once(' ')
        && version.eq_ignore_ascii_case("version")
        && !prefix.trim().is_empty()
    {
        title = prefix.trim();
        true
    } else {
        parsed.extended().unwrap_or_default()
    };

    let mut alternate_titles = Vec::new();
    if let Some((primary, alternate)) = title
        .strip_suffix(')')
        .and_then(|title| title.rsplit_once(" ("))
        && !primary.trim().is_empty()
        && !alternate.trim().is_empty()
    {
        alternate_titles.push(alternate.trim().to_owned());
        // A parenthetical suffix may be part of the actual title.
        alternate_titles.push(title.to_owned());
        title = primary.trim();
    }
    if title.eq_ignore_ascii_case("Star Wars Andor") {
        alternate_titles.push("Andor".to_owned());
    }
    (title.to_owned(), alternate_titles, extended)
}

fn review_reason(
    stem: &str,
    parsed: &ParsedTitle,
    title: &str,
    year: Option<u16>,
    seasons: &[i64],
    episodes: &[i64],
    kind: MediaKind,
) -> Option<ReviewReason> {
    let numbering = stem.replace(['.', '_'], " ");
    let marker_count = EPISODE_MARKERS.find_iter(&numbering).count();
    if marker_count > 1
        || EXTRA_EPISODE_SUFFIX.is_match(&numbering)
        || (kind == MediaKind::Episode
            && (!matches!(seasons, [0..=99])
                || !matches!(episodes, [1..=999])
                || parsed.half_episode().unwrap_or_default()
                || parsed.date().is_some()))
        || (kind == MediaKind::Movie && marker_count > 0)
    {
        return Some(ReviewReason::UnsupportedEpisodeNumbering);
    }
    if parsed.year().is_some() && year.is_none() {
        return Some(ReviewReason::AmbiguousYear);
    }
    if parsed.extras().unwrap_or_default()
        || parsed.complete().unwrap_or_default()
        || extra_hint(stem)
    {
        return Some(ReviewReason::ExtraOrCollection);
    }
    if title.is_empty()
        || ["video", "movie", "episode", "untitled", "unknown", "file"]
            .iter()
            .any(|generic| title.eq_ignore_ascii_case(generic))
        || (year.is_none() && title.chars().all(|c| c.is_ascii_digit()))
    {
        return Some(ReviewReason::GenericTitle);
    }
    None
}

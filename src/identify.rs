use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;
use uuid::Uuid;

use crate::{
    jellyfin::{JellyfinClient, JellyfinError, LibraryItem, RemoteMatch},
    media::{MediaKind, ParsedMedia},
};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Candidate {
    pub kind: MediaKind,
    pub title: String,
    pub year: Option<u16>,
    pub provider_ids: BTreeMap<String, String>,
    pub library_id: Option<Uuid>,
    pub library_path: Option<String>,
    pub overview: Option<String>,
    pub image_url: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Metadata {
    pub identity: Candidate,
    pub season: Option<u16>,
    pub episode: Option<u16>,
    pub episode_title: Option<String>,
    pub season_path: Option<String>,
    pub existing_episode: Option<String>,
    pub filename_override: Option<String>,
}

#[derive(Debug, Error)]
pub enum IdentifyError {
    #[error("a title and a valid release year (1–9999) are required")]
    InvalidTitle,
    #[error("a standard episode requires a season (0–99) and episode number (1–999)")]
    InvalidEpisode,
    #[error("the library returned conflicting episode numbering")]
    AmbiguousEpisode,
    #[error("too many metadata results; narrow the title or year")]
    TooManyMatches,
    #[error(transparent)]
    Jellyfin(#[from] JellyfinError),
}

impl Metadata {
    pub fn new(
        identity: Candidate,
        season: Option<u16>,
        episode: Option<u16>,
    ) -> Result<Self, IdentifyError> {
        if identity.title.trim().is_empty()
            || identity.title.len() > 500
            || !matches!(identity.year, Some(1..=9999))
        {
            return Err(IdentifyError::InvalidTitle);
        }
        let (season, episode) = match identity.kind {
            MediaKind::Movie => (None, None),
            MediaKind::Episode
                if matches!(season, Some(0..=99)) && matches!(episode, Some(1..=999)) =>
            {
                (season, episode)
            }
            MediaKind::Episode => return Err(IdentifyError::InvalidEpisode),
        };
        Ok(Self {
            identity,
            season,
            episode,
            episode_title: None,
            season_path: None,
            existing_episode: None,
            filename_override: None,
        })
    }

    pub async fn enrich_episode(&mut self, jellyfin: &JellyfinClient) -> Result<(), IdentifyError> {
        let (Some(series), Some(season), Some(episode)) =
            (self.identity.library_id, self.season, self.episode)
        else {
            return Ok(());
        };
        let page = jellyfin.episodes(series, season).await?;
        let mut matches = page.items.iter().filter(|item| {
            item.parent_index_number == Some(i32::from(season))
                && item.index_number.is_some_and(|start| {
                    let end = item.index_number_end.unwrap_or(start);
                    (start..=end).contains(&i32::from(episode))
                })
        });
        if let Some(item) = matches.next() {
            if item.index_number != Some(i32::from(episode))
                || item
                    .index_number_end
                    .is_some_and(|end| end != i32::from(episode))
                || matches.next().is_some()
            {
                return Err(IdentifyError::AmbiguousEpisode);
            }
            self.episode_title.clone_from(&item.name);
            self.existing_episode.clone_from(&item.path);
        }
        let mut season_paths = page
            .items
            .iter()
            .filter(|item| item.parent_index_number == Some(i32::from(season)))
            .filter_map(|item| item.path.as_deref())
            .filter_map(|path| std::path::Path::new(path).parent())
            .filter_map(|path| path.to_str());
        if let Some(first) = season_paths.next()
            && season_paths.all(|path| path == first)
        {
            self.season_path = Some(first.to_owned());
        }
        Ok(())
    }
}

impl Candidate {
    pub const fn manual(kind: MediaKind, title: String, year: u16) -> Self {
        Self {
            kind,
            title,
            year: Some(year),
            provider_ids: BTreeMap::new(),
            library_id: None,
            library_path: None,
            overview: None,
            image_url: None,
        }
    }

    pub fn from_library(kind: MediaKind, item: LibraryItem) -> Option<Self> {
        let expected = match kind {
            MediaKind::Movie => "Movie",
            MediaKind::Episode => "Series",
        };
        if item
            .item_type
            .as_deref()
            .is_some_and(|kind| kind != expected)
        {
            return None;
        }
        Some(Self {
            kind,
            title: title(item.name)?,
            year: item
                .production_year
                .and_then(|year| u16::try_from(year).ok()),
            provider_ids: provider_ids(item.provider_ids),
            library_id: Some(item.id),
            library_path: item.path,
            overview: item.overview.map(truncate_overview),
            image_url: None,
        })
    }

    pub fn from_remote(kind: MediaKind, item: RemoteMatch) -> Option<Self> {
        Some(Self {
            kind,
            title: title(item.name)?,
            year: item
                .production_year
                .and_then(|year| u16::try_from(year).ok()),
            provider_ids: provider_ids(item.provider_ids),
            library_id: None,
            library_path: None,
            image_url: item.image_url.filter(|url| safe_image(url)),
            overview: item.overview.map(truncate_overview),
        })
    }

    pub fn same_identity(&self, other: &Self) -> bool {
        if self.kind != other.kind
            || matches!((self.library_id, other.library_id), (Some(first), Some(second)) if first != second)
            || matches!((self.year, other.year), (Some(first), Some(second)) if first != second)
        {
            return false;
        }
        if self.library_id.is_some() && self.library_id == other.library_id {
            return true;
        }
        let mut matched = false;
        for (provider, id) in &self.provider_ids {
            if let Some(other_id) = other.provider_ids.get(provider) {
                if id != other_id {
                    return false;
                }
                matched = true;
            }
        }
        matched
    }

    pub fn merge(&mut self, other: Self) {
        self.provider_ids.extend(other.provider_ids);
        self.year = self.year.or(other.year);
        self.library_id = self.library_id.or(other.library_id);
        if other.library_path.is_some() {
            self.library_path = other.library_path;
            self.title = other.title;
        }
        self.image_url = self.image_url.take().or(other.image_url);
        self.overview = self.overview.take().or(other.overview);
    }
}

fn provider_ids(ids: Option<BTreeMap<String, Option<String>>>) -> BTreeMap<String, String> {
    ids.unwrap_or_default()
        .into_iter()
        .filter_map(|(provider, id)| {
            let id = nonempty(id)?;
            (provider.len() <= 64 && id.len() <= 256).then_some((provider.to_ascii_lowercase(), id))
        })
        .take(32)
        .collect()
}

fn nonempty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

fn title(value: Option<String>) -> Option<String> {
    nonempty(value).filter(|title| title.len() <= 500)
}

fn truncate_overview(mut value: String) -> String {
    value.truncate(value.floor_char_boundary(4000));
    value
}

fn safe_image(value: &str) -> bool {
    value.len() <= 2048
        && Url::parse(value).is_ok_and(|url| {
            url.scheme() == "https"
                && url.host().is_some()
                && url.username().is_empty()
                && url.password().is_none()
        })
}

pub fn normalize_title(value: &str) -> String {
    value
        .chars()
        .filter(|character| character.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

pub fn numbering(parsed: &ParsedMedia) -> (Option<u16>, Option<u16>) {
    let single = |numbers: &[i64]| match numbers {
        [number] => u16::try_from(*number).ok(),
        _ => None,
    };
    (single(&parsed.seasons), single(&parsed.episodes))
}

pub async fn search(
    jellyfin: &JellyfinClient,
    kind: MediaKind,
    titles: &[&str],
    year: Option<u16>,
) -> Result<Vec<Candidate>, IdentifyError> {
    let candidates = search_library(jellyfin, kind, titles).await?;
    search_with_remote(jellyfin, kind, titles, year, candidates)
        .await
        .map(|(candidates, _)| candidates)
}

pub async fn search_identification(
    jellyfin: &JellyfinClient,
    parsed: &ParsedMedia,
    titles: &[&str],
    remembered: bool,
) -> Result<(Vec<Candidate>, Option<String>), IdentifyError> {
    let candidates = search_library(jellyfin, parsed.kind, titles).await?;
    if remembered || (parsed.year.is_some() && automatic(parsed, &candidates).is_some()) {
        return Ok((candidates, None));
    }
    search_with_remote(jellyfin, parsed.kind, titles, parsed.year, candidates).await
}

async fn search_library(
    jellyfin: &JellyfinClient,
    kind: MediaKind,
    titles: &[&str],
) -> Result<Vec<Candidate>, IdentifyError> {
    let mut candidates = Vec::new();
    for title in titles.iter().filter(|title| !title.trim().is_empty()) {
        // Fetch all of the first five pages. A larger result is too broad for
        // confident matching and the administrator can narrow the search.
        let mut start = 0u32;
        for page_number in 0..5 {
            let page = jellyfin.search_library(kind, title, start).await?;
            let count = u32::try_from(page.items.len()).unwrap_or(u32::MAX);
            for item in page
                .items
                .into_iter()
                .filter_map(|item| Candidate::from_library(kind, item))
            {
                add_candidate(&mut candidates, item);
            }
            start = start.saturating_add(count);
            if count < 100
                || page
                    .total_record_count
                    .is_some_and(|total| u64::from(start) >= total)
            {
                break;
            }
            if page_number == 4 {
                return Err(IdentifyError::TooManyMatches);
            }
        }
        if candidates.len() > 100 {
            return Err(IdentifyError::TooManyMatches);
        }
    }
    Ok(candidates)
}

async fn search_with_remote(
    jellyfin: &JellyfinClient,
    kind: MediaKind,
    titles: &[&str],
    year: Option<u16>,
    mut candidates: Vec<Candidate>,
) -> Result<(Vec<Candidate>, Option<String>), IdentifyError> {
    for title in titles.iter().filter(|title| !title.trim().is_empty()) {
        let remote = match jellyfin.search_remote(kind, title, year).await {
            Ok(remote) => remote,
            Err(error) if !candidates.is_empty() => {
                tracing::warn!(%error, "remote metadata unavailable; retaining available results");
                return Ok((candidates, Some(error.to_string())));
            }
            Err(error) => return Err(error.into()),
        };
        for item in remote
            .into_iter()
            .filter_map(|item| Candidate::from_remote(kind, item))
        {
            add_candidate(&mut candidates, item);
        }
        if candidates.len() > 100 {
            return Err(IdentifyError::TooManyMatches);
        }
    }
    Ok((candidates, None))
}

fn add_candidate(candidates: &mut Vec<Candidate>, item: Candidate) {
    if let Some(candidate) = candidates
        .iter_mut()
        .find(|candidate| candidate.same_identity(&item))
    {
        candidate.merge(item);
    } else {
        candidates.push(item);
    }
}

pub fn automatic<'a>(parsed: &ParsedMedia, candidates: &'a [Candidate]) -> Option<&'a Candidate> {
    if parsed.review.is_some() {
        return None;
    }
    let titles = std::iter::once(parsed.title.as_str())
        .chain(parsed.alternate_titles.iter().map(String::as_str))
        .map(normalize_title)
        .collect::<Vec<_>>();
    let mut matching = candidates.iter().filter(|candidate| {
        candidate.kind == parsed.kind
            && parsed.year.is_none_or(|year| {
                candidate
                    .year
                    .is_none_or(|candidate_year| candidate_year == year)
            })
            && titles.contains(&normalize_title(&candidate.title))
    });
    let candidate = matching.next()?;
    (matching.next().is_none() && matches!(candidate.year, Some(1..=9999))).then_some(candidate)
}

pub const fn kind_name(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Movie => "movie",
        MediaKind::Episode => "episode",
    }
}

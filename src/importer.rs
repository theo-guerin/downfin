use std::{
    ffi::OsStr,
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
};

use rustix::{
    fd::OwnedFd,
    fs::{AtFlags, Mode, OFlags, RenameFlags, mkdirat, open, openat, renameat_with, unlinkat},
    io::Errno,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::{
    config::Paths,
    identify::{Metadata, numbering},
    media::{MediaKind, parse_filename, video_extension},
    storage::Volume,
};

#[derive(Debug, Error)]
pub enum ImportError {
    #[error("the proposed media metadata cannot form a safe filename")]
    InvalidMetadata,
    #[error(
        "the library path is outside its configured media directory, is a link, or is not a regular file or directory"
    )]
    UnsafePath,
    #[error("the destination or confirmed existing file changed; review the conflict again")]
    Changed,
    #[error("an interrupted import needs attention before its staged files can be removed")]
    UnresolvedPublication,
    #[error("library I/O failed: {0}")]
    Io(#[from] io::Error),
}

#[derive(Clone, Debug)]
pub struct Destination {
    pub path: PathBuf,
    pub volume: Volume,
}

impl Destination {
    pub fn parent(&self) -> Result<&Path, ImportError> {
        self.path.parent().ok_or(ImportError::UnsafePath)
    }

    pub fn temporary(&self, item: Uuid) -> Result<PathBuf, ImportError> {
        Ok(self.parent()?.join(format!(".downfin-{item}.part")))
    }
}

pub fn destination(
    paths: &Paths,
    metadata: &Metadata,
    original_filename: &str,
) -> Result<Destination, ImportError> {
    let identity = &metadata.identity;
    let year = identity
        .year
        .filter(|year| (1..=9999).contains(year))
        .ok_or(ImportError::InvalidMetadata)?;
    let title = sanitize(&identity.title, 180)?;
    let titled_year = format!("{title} ({year})");
    let extension = video_extension(original_filename).ok_or(ImportError::InvalidMetadata)?;
    let (parent, stem, volume) = match identity.kind {
        MediaKind::Movie => {
            let folder = if let Some(path) = identity.library_path.as_deref() {
                let path = Path::new(path);
                validate_path(&paths.movies, path)?;
                if path.extension().and_then(|ext| ext.to_str()).is_some()
                    && video_extension(path.to_str().ok_or(ImportError::UnsafePath)?).is_some()
                {
                    path.parent().ok_or(ImportError::UnsafePath)?.to_owned()
                } else {
                    path.to_owned()
                }
            } else {
                paths.movies.join(&titled_year)
            };
            (folder, titled_year, Volume::Movies)
        }
        MediaKind::Episode => {
            let season = metadata
                .season
                .filter(|season| *season <= 99)
                .ok_or(ImportError::InvalidMetadata)?;
            let episode = metadata
                .episode
                .filter(|episode| (1..=999).contains(episode))
                .ok_or(ImportError::InvalidMetadata)?;
            let series = identity
                .library_path
                .as_ref()
                .map_or_else(|| paths.series.join(&titled_year), PathBuf::from);
            validate_path(&paths.series, &series)?;
            if series == paths.series {
                return Err(ImportError::UnsafePath);
            }
            let folder = metadata
                .season_path
                .as_ref()
                .map_or_else(|| series.join(format!("Season {season:02}")), PathBuf::from);
            validate_path(&series, &folder)?;
            let mut stem = format!("{title} - S{season:02}E{episode:02}");
            if let Some(episode_title) = metadata
                .episode_title
                .as_deref()
                .filter(|title| !title.trim().is_empty())
            {
                let limit = 240usize.saturating_sub(stem.len()).saturating_sub(3);
                if limit > 0 {
                    let episode_title = sanitize(episode_title, limit)?;
                    stem.push_str(" - ");
                    stem.push_str(&episode_title);
                }
            }
            (folder, stem, Volume::Series)
        }
    };
    let stem = if let Some(override_name) = &metadata.filename_override {
        let value = override_name.trim();
        let value = value
            .rsplit_once('.')
            .filter(|(_, suffix)| suffix.eq_ignore_ascii_case(extension))
            .map_or(value, |(stem, _)| stem);
        sanitize(value, 240)?
    } else {
        stem
    };
    let path = parent.join(format!("{stem}.{extension}"));
    validate_path(root(paths, volume)?, &path)?;
    Ok(Destination { path, volume })
}

fn sanitize(value: &str, limit: usize) -> Result<String, ImportError> {
    let mut result = String::new();
    let mut space = false;
    for character in value.chars() {
        if character.is_whitespace()
            || character.is_control()
            || matches!(
                character,
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'
            )
        {
            space = !result.is_empty();
            continue;
        }
        let needed = character.len_utf8().saturating_add(usize::from(space));
        if result.len().saturating_add(needed) > limit {
            break;
        }
        if space {
            result.push(' ');
            space = false;
        }
        result.push(character);
    }
    let result = result.trim_matches([' ', '.']);
    if result.is_empty() {
        return Err(ImportError::InvalidMetadata);
    }
    Ok(result.to_owned())
}

fn root(paths: &Paths, volume: Volume) -> Result<&Path, ImportError> {
    match volume {
        Volume::Movies => Ok(&paths.movies),
        Volume::Series => Ok(&paths.series),
        Volume::Downloads | Volume::Extraction => Err(ImportError::UnsafePath),
    }
}

fn library_root<'a>(paths: &'a Paths, path: &Path) -> Result<&'a Path, ImportError> {
    [&paths.movies, &paths.series]
        .into_iter()
        .find(|root| path.starts_with(root) && path != root.as_path())
        .map(PathBuf::as_path)
        .ok_or(ImportError::UnsafePath)
}

/// Validate every existing component. Jellyfin's paths and user-edited names
/// must stay in the configured library and cannot traverse symbolic links.
fn validate_path(root: &Path, path: &Path) -> Result<(), ImportError> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| ImportError::UnsafePath)?;
    let mut current = root.to_owned();
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            return Err(ImportError::UnsafePath);
        };
        current.push(name);
        match fs::symlink_metadata(&current) {
            Ok(metadata)
                if metadata.is_symlink() || (components.peek().is_some() && !metadata.is_dir()) =>
            {
                return Err(ImportError::UnsafePath);
            }
            Ok(_) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

pub fn prepare_directory(paths: &Paths, destination: &Destination) -> Result<(), ImportError> {
    let root = root(paths, destination.volume)?;
    let parent = open_directory(root, destination.parent()?, true)?;
    if fs::File::from(parent).metadata()?.dev() != fs::metadata(root)?.dev() {
        return Err(ImportError::UnsafePath);
    }
    Ok(())
}

pub fn create_temporary(
    paths: &Paths,
    destination: &Destination,
    item: Uuid,
) -> Result<fs::File, ImportError> {
    let path = destination.temporary(item)?;
    let (parent, name) = open_parent(paths, &path)?;
    let file = openat(
        &parent,
        name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(path_error)?;
    Ok(fs::File::from(file))
}

pub fn remove_temporary(paths: &Paths, destination: &Path, item: Uuid) -> Result<(), ImportError> {
    let parent = destination.parent().ok_or(ImportError::UnsafePath)?;
    let path = parent.join(format!(".downfin-{item}.part"));
    library_root(paths, &path)?;
    unlink_regular(paths, &path, None)
}

pub fn temporary_size(paths: &Paths, destination: &Path, item: Uuid) -> Result<u64, ImportError> {
    let parent = destination.parent().ok_or(ImportError::UnsafePath)?;
    let path = parent.join(format!(".downfin-{item}.part"));
    library_root(paths, &path)?;
    Ok(version_at(paths, &path)?.map_or(0, |version| version.size))
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FileVersion {
    pub device: u64,
    pub inode: u64,
    pub size: u64,
    pub modified_seconds: i64,
    pub modified_nanos: i64,
}

impl FileVersion {
    pub fn at(path: &Path) -> Result<Option<Self>, ImportError> {
        match fs::symlink_metadata(path) {
            Ok(metadata) => Ok(Some(Self::from_metadata(&metadata)?)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn from_metadata(metadata: &fs::Metadata) -> Result<Self, ImportError> {
        if !metadata.is_file() {
            return Err(ImportError::UnsafePath);
        }
        Ok(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.len(),
            modified_seconds: metadata.mtime(),
            modified_nanos: metadata.mtime_nsec(),
        })
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Conflict {
    pub path: PathBuf,
    pub version: FileVersion,
}

fn existing(paths: &Paths, path: &Path) -> Result<Option<Conflict>, ImportError> {
    library_root(paths, path)?;
    Ok(version_at(paths, path)?.map(|version| Conflict {
        path: path.to_owned(),
        version,
    }))
}

/// Detect the exact destination, Jellyfin's existing item and files with the
/// same episode or movie identity, including those with another extension.
pub fn conflict(
    paths: &Paths,
    destination: &Destination,
    metadata: &Metadata,
    approved: Option<&Conflict>,
) -> Result<Option<Conflict>, ImportError> {
    if let Some(target) = existing(paths, &destination.path)? {
        return Ok(Some(target));
    }
    // A previous decision is tied to a particular current file version.
    if let Some(approved) = approved
        && let Some(current) = existing(paths, &approved.path)?
    {
        return Ok(Some(current));
    }
    let known = match metadata.identity.kind {
        MediaKind::Movie => metadata
            .identity
            .library_path
            .as_deref()
            .filter(|path| video_extension(path).is_some()),
        MediaKind::Episode => metadata.existing_episode.as_deref(),
    };
    if let Some(known) = known
        && let Some(found) = existing(paths, Path::new(known))?
    {
        return Ok(Some(found));
    }
    let directory = destination.parent()?;
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut matches = Vec::new();
    for entry in entries {
        let entry = entry?;
        let filename = entry.file_name();
        let Some(filename) = filename.to_str() else {
            continue;
        };
        if video_extension(filename).is_none() {
            continue;
        }
        let matches_identity = match metadata.identity.kind {
            MediaKind::Movie => {
                let stem = Path::new(filename).file_stem();
                stem == destination.path.file_stem()
                    || parse_filename(filename).is_ok_and(|parsed| {
                        parsed.kind == MediaKind::Movie
                            && crate::identify::normalize_title(&parsed.title)
                                == crate::identify::normalize_title(&metadata.identity.title)
                            && parsed
                                .year
                                .is_none_or(|year| Some(year) == metadata.identity.year)
                    })
            }
            MediaKind::Episode => parse_filename(filename).is_ok_and(|parsed| {
                parsed.kind == MediaKind::Episode
                    && numbering(&parsed) == (metadata.season, metadata.episode)
            }),
        };
        if matches_identity && let Some(found) = existing(paths, &entry.path())? {
            matches.push(found);
        }
    }
    matches.sort_by(|first, second| first.path.cmp(&second.path));
    Ok(matches.into_iter().next())
}

/// The durable intent contains the inode of the complete staged video and, for
/// an approved replacement, the old inode and its recoverable backup location.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Publication {
    pub prepared: PathBuf,
    pub destination: PathBuf,
    pub version: FileVersion,
    pub replacement: Option<Conflict>,
    pub backup: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Recovery {
    Published,
    Prepared,
}

impl Publication {
    pub fn new(
        item: Uuid,
        prepared: PathBuf,
        destination: PathBuf,
        size: u64,
        replacement: Option<Conflict>,
    ) -> Result<Self, ImportError> {
        let version = FileVersion::at(&prepared)?
            .filter(|version| version.size == size)
            .ok_or(ImportError::Changed)?;
        let backup = replacement
            .as_ref()
            .map(|old| old.path.with_file_name(format!(".downfin-{item}.old")));
        Ok(Self {
            prepared,
            destination,
            version,
            replacement,
            backup,
        })
    }

    pub fn publish(&self, paths: &Paths) -> Result<(), ImportError> {
        self.validate(paths)?;
        if version_at(paths, &self.prepared)?.as_ref() != Some(&self.version) {
            return Err(ImportError::Changed);
        }
        let target = version_at(paths, &self.destination)?;
        if let (Some(old), Some(backup)) = (&self.replacement, &self.backup) {
            if version_at(paths, &old.path)?.as_ref() != Some(&old.version)
                || version_at(paths, backup)?.is_some()
                || (target.is_some() && old.path != self.destination)
            {
                return Err(ImportError::Changed);
            }
            rename_new(paths, &old.path, backup)?;
            if !version_at(paths, backup)
                .is_ok_and(|version| version.as_ref() == Some(&old.version))
            {
                rename_new(paths, backup, &old.path)?;
                sync_parent(paths, &old.path)?;
                return Err(ImportError::Changed);
            }
            sync_parent(paths, backup)?;
        } else if target.is_some() {
            return Err(ImportError::Changed);
        }
        if let Err(error) = rename_new(paths, &self.prepared, &self.destination) {
            self.restore_backup(paths)?;
            return Err(error);
        }
        if version_at(paths, &self.destination)?.as_ref() != Some(&self.version) {
            return Err(ImportError::UnresolvedPublication);
        }
        sync_parent(paths, &self.destination)?;
        if self.prepared.parent() != self.destination.parent() {
            sync_parent(paths, &self.prepared)?;
        }
        Ok(())
    }

    /// Reconcile both possible crash points: the old file moved to its backup
    /// and the new file moved into the library. Unknown files are preserved.
    pub fn recover(&self, paths: &Paths) -> Result<Recovery, ImportError> {
        self.validate(paths)?;
        if version_at(paths, &self.destination)?.as_ref() == Some(&self.version) {
            sync_parent(paths, &self.destination)?;
            return Ok(Recovery::Published);
        }
        self.restore_backup(paths)?;
        if version_at(paths, &self.prepared)?.as_ref() == Some(&self.version) {
            Ok(Recovery::Prepared)
        } else {
            Err(ImportError::UnresolvedPublication)
        }
    }

    pub fn cleanup(&self, paths: &Paths) -> Result<(), ImportError> {
        self.validate(paths)?;
        if let (Some(old), Some(backup)) = (&self.replacement, &self.backup)
            && let Some(version) = version_at(paths, backup)?
        {
            if version != old.version
                || version_at(paths, &self.destination)?.as_ref() != Some(&self.version)
            {
                return Err(ImportError::UnresolvedPublication);
            }
            unlink_regular(paths, backup, Some(&old.version))?;
        }
        Ok(())
    }

    fn restore_backup(&self, paths: &Paths) -> Result<(), ImportError> {
        if let (Some(old), Some(backup)) = (&self.replacement, &self.backup)
            && let Some(version) = version_at(paths, backup)?
        {
            if version != old.version || version_at(paths, &old.path)?.is_some() {
                return Err(ImportError::UnresolvedPublication);
            }
            rename_new(paths, backup, &old.path)?;
            sync_parent(paths, &old.path)?;
        }
        Ok(())
    }

    fn validate(&self, paths: &Paths) -> Result<(), ImportError> {
        validate_path(library_root(paths, &self.destination)?, &self.destination)?;
        validate_path(owned_root(paths, &self.prepared)?, &self.prepared)?;
        if let (Some(old), Some(backup)) = (&self.replacement, &self.backup) {
            validate_path(library_root(paths, &old.path)?, &old.path)?;
            validate_path(library_root(paths, backup)?, backup)?;
            if old.path.parent() != backup.parent() {
                return Err(ImportError::UnsafePath);
            }
        }
        Ok(())
    }
}

fn owned_root<'a>(paths: &'a Paths, path: &Path) -> Result<&'a Path, ImportError> {
    [
        &paths.downloads,
        &paths.extraction,
        &paths.movies,
        &paths.series,
    ]
    .into_iter()
    .find(|root| path.starts_with(root) && path != root.as_path())
    .map(PathBuf::as_path)
    .ok_or(ImportError::UnsafePath)
}

fn path_error(error: Errno) -> ImportError {
    match error {
        Errno::LOOP | Errno::NOTDIR => ImportError::UnsafePath,
        _ => ImportError::Io(error.into()),
    }
}

/// Open each directory using a descriptor and reject symlinks at traversal
/// time, including if a directory changed after destination planning.
fn open_directory(root: &Path, path: &Path, create: bool) -> Result<OwnedFd, ImportError> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| ImportError::UnsafePath)?;
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut directory = open(root, flags, Mode::empty()).map_err(path_error)?;
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(ImportError::UnsafePath);
        };
        directory = match openat(&directory, name, flags, Mode::empty()) {
            Ok(next) => next,
            Err(Errno::NOENT) if create => {
                match mkdirat(&directory, name, Mode::from_bits_truncate(0o755)) {
                    Ok(()) => rustix::fs::fsync(&directory).map_err(path_error)?,
                    Err(Errno::EXIST) => (),
                    Err(error) => return Err(path_error(error)),
                }
                openat(&directory, name, flags, Mode::empty()).map_err(path_error)?
            }
            Err(error) => return Err(path_error(error)),
        };
    }
    Ok(directory)
}

fn open_parent<'a>(paths: &Paths, path: &'a Path) -> Result<(OwnedFd, &'a OsStr), ImportError> {
    let root = owned_root(paths, path)?;
    let parent = path.parent().ok_or(ImportError::UnsafePath)?;
    let name = path.file_name().ok_or(ImportError::UnsafePath)?;
    Ok((open_directory(root, parent, false)?, name))
}

fn version_in(parent: &OwnedFd, name: &OsStr) -> Result<Option<FileVersion>, ImportError> {
    match openat(
        parent,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(file) => Ok(Some(FileVersion::from_metadata(
            &fs::File::from(file).metadata()?,
        )?)),
        Err(Errno::NOENT) => Ok(None),
        Err(error) => Err(path_error(error)),
    }
}

fn version_at(paths: &Paths, path: &Path) -> Result<Option<FileVersion>, ImportError> {
    match open_parent(paths, path) {
        Ok((parent, name)) => version_in(&parent, name),
        Err(ImportError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn unlink_regular(
    paths: &Paths,
    path: &Path,
    expected: Option<&FileVersion>,
) -> Result<(), ImportError> {
    let (parent, name) = match open_parent(paths, path) {
        Ok(parent) => parent,
        Err(ImportError::Io(error)) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if let Some(version) = version_in(&parent, name)? {
        if expected.is_some_and(|expected| expected != &version) {
            return Err(ImportError::UnresolvedPublication);
        }
        unlinkat(&parent, name, AtFlags::empty()).map_err(path_error)?;
        fs::File::from(parent).sync_all()?;
    }
    Ok(())
}

fn rename_new(paths: &Paths, from: &Path, to: &Path) -> Result<(), ImportError> {
    let (source, source_name) = open_parent(paths, from)?;
    let (target, target_name) = open_parent(paths, to)?;
    renameat_with(
        &source,
        source_name,
        &target,
        target_name,
        RenameFlags::NOREPLACE,
    )
    .map_err(|error| {
        if error == Errno::EXIST {
            ImportError::Changed
        } else {
            path_error(error)
        }
    })
}

fn sync_parent(paths: &Paths, path: &Path) -> Result<(), ImportError> {
    let (parent, _) = open_parent(paths, path)?;
    fs::File::from(parent).sync_all()?;
    Ok(())
}

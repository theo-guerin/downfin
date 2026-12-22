use std::{
    collections::HashMap,
    fmt,
    future::Future,
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use thiserror::Error;
use tokio::{
    fs,
    io::{AsyncReadExt, duplex},
    sync::{Mutex, Notify},
    task::JoinSet,
};
use uuid::Uuid;

use crate::{
    archive::{Archive, ArchiveEntry, ArchiveError, MAX_BATCH_NAMES},
    config::Config,
    db::{
        Database, DbError, DiscoveredItem, ItemState, Job, JobState, MediaItem, Step, retry_busy,
    },
    fichier::{FichierError, FileInfo, FileLink},
    identify::{self, Candidate, Metadata},
    importer::{self, Conflict, ImportError, Publication, Recovery},
    media::{MediaKind, ParsedMedia, ReviewReason, extra_hint, parse_filename, video_extension},
    staging::{self, DownloadRateLimit, StageError, WriteTarget},
    storage::{Storage, StorageError, StorageStatus, Volume},
};

const SPACE_RECHECK: Duration = Duration::from_secs(10);

#[derive(Debug, Error)]
pub enum JobError {
    #[error(transparent)]
    Database(#[from] DbError),
    #[error(transparent)]
    Provider(#[from] FichierError),
    #[error(transparent)]
    Archive(#[from] ArchiveError),
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error(transparent)]
    Stage(#[from] StageError),
    #[error(transparent)]
    Import(#[from] ImportError),
    #[error("staging I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("the job has been cancelled")]
    Cancelled,
    #[error("the job's original staged download is missing or incomplete")]
    MissingSource,
    #[error("the archive contains no supported video files")]
    NoVideos,
    #[error("invalid persisted job or item data")]
    InvalidData,
    #[error("a background filesystem task failed")]
    Task(#[from] tokio::task::JoinError),
    #[error("the job is no longer available for that action")]
    InvalidState,
}

impl From<serde_json::Error> for JobError {
    fn from(_: serde_json::Error) -> Self {
        Self::InvalidData
    }
}

#[derive(Clone)]
pub struct Jobs(Arc<Inner>);

struct Inner {
    config: Arc<Config>,
    db: Database,
    storage: Storage,
    download_rate_limit: Option<DownloadRateLimit>,
    notify: Notify,
    // Serializes claims and short state transitions with administrator actions.
    actions: Mutex<()>,
    passwords: Mutex<HashMap<Uuid, String>>,
}

impl fmt::Debug for Jobs {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Jobs").finish_non_exhaustive()
    }
}

impl Jobs {
    pub async fn new(config: Arc<Config>, db: Database) -> Result<Self, JobError> {
        db.recover_jobs().await?;
        let storage = Storage::new(&config.paths, &config.limits)?;
        let download_rate_limit =
            DownloadRateLimit::new(config.limits.max_download_bytes_per_second);
        let jobs = Self(Arc::new(Inner {
            config,
            db,
            storage,
            download_rate_limit,
            notify: Notify::new(),
            actions: Mutex::new(()),
            passwords: Mutex::new(HashMap::new()),
        }));
        jobs.reconcile_publications().await?;
        jobs.restore_reservations().await?;
        Ok(jobs)
    }

    pub fn wake(&self) {
        self.0.notify.notify_one();
    }

    #[cfg(test)]
    pub(crate) fn test_storage(&self) -> &Storage {
        &self.0.storage
    }

    pub fn storage(&self) -> Result<Vec<StorageStatus>, StorageError> {
        self.0.storage.snapshot()
    }

    pub async fn staged_sizes(&self, id: Uuid) -> Result<(u64, u64), JobError> {
        let paths = &self.0.config.paths;
        let (downloads, mut media) = tokio::try_join!(
            staging::job_size(&paths.downloads, id),
            staging::job_size(&paths.extraction, id),
        )?;
        for item in self.0.db.items(id).await? {
            if let Some(destination) = item.destination.as_deref() {
                media = media.saturating_add(importer::temporary_size(
                    paths,
                    Path::new(destination),
                    item.id,
                )?);
            }
        }
        Ok((downloads, media))
    }

    pub async fn cancel(&self, id: Uuid) -> Result<bool, JobError> {
        let _guard = self.0.actions.lock().await;
        let result = self.0.db.cancel(id).await?;
        if result
            && self
                .0
                .db
                .job(id)
                .await?
                .is_some_and(|job| job.state == JobState::Cancelled)
        {
            self.0.storage.release(id)?;
            self.0.passwords.lock().await.remove(&id);
        }
        self.wake();
        Ok(result)
    }

    pub async fn retry(&self, id: Uuid) -> Result<bool, JobError> {
        let _guard = self.0.actions.lock().await;
        let result = self.0.db.retry(id).await?;
        self.wake();
        Ok(result)
    }

    pub async fn password(&self, id: Uuid, password: String) -> Result<bool, JobError> {
        if password.len() > 1024 || password.contains(['\n', '\r', '\0']) {
            return Err(ArchiveError::InvalidPassword.into());
        }
        let _guard = self.0.actions.lock().await;
        let result = self.0.db.resume_password(id).await?;
        if result {
            self.0.passwords.lock().await.insert(id, password);
            self.wake();
        }
        Ok(result)
    }

    pub async fn discard(&self, id: Uuid) -> Result<bool, JobError> {
        let _guard = self.0.actions.lock().await;
        let Some(job) = self.0.db.job(id).await? else {
            return Ok(false);
        };
        if !job.state.retryable() || job.staging_discarded {
            return Ok(false);
        }
        if self
            .0
            .db
            .items(id)
            .await?
            .iter()
            .any(|item| item.publication.is_some())
        {
            return Err(ImportError::UnresolvedPublication.into());
        }
        self.cleanup(id, true).await?;
        self.0.storage.release(id)?;
        self.wake();
        Ok(true)
    }

    pub async fn retry_notifications(&self, id: Uuid) -> Result<(), JobError> {
        for item in self.0.db.items(id).await? {
            if item.state == ItemState::Imported && item.notification_pending {
                self.notify_item(&item).await?;
            }
        }
        Ok(())
    }

    pub async fn run(&self) -> Result<(), JobError> {
        let mut downloads = JoinSet::new();
        let mut inspections = JoinSet::new();
        let mut identification = JoinSet::new();
        let mut extraction = JoinSet::new();
        let mut imports = JoinSet::new();
        loop {
            self.fill(&mut imports, Step::Import, 1).await?;
            self.fill(&mut extraction, Step::Extract, 1).await?;
            self.fill(&mut identification, Step::Identify, 2).await?;
            self.fill(&mut inspections, Step::Inspect, 1).await?;
            self.fill(
                &mut downloads,
                Step::Download,
                self.0.config.limits.concurrent_downloads,
            )
            .await?;
            tokio::select! {
                () = self.0.notify.notified() => (),
                () = tokio::time::sleep(Duration::from_secs(1)) => (),
            }
        }
    }

    async fn fill(
        &self,
        tasks: &mut JoinSet<Result<(), JobError>>,
        step: Step,
        limit: usize,
    ) -> Result<(), JobError> {
        while let Some(result) = tasks.try_join_next() {
            result??;
        }
        while tasks.len() < limit {
            let _guard = self.0.actions.lock().await;
            let claimed = match self.0.db.claim(step).await {
                Err(error) if error.is_busy() => {
                    tracing::warn!(step = step.label(), %error, "database busy; deferring job claims");
                    break;
                }
                result => result?,
            };
            let Some(job) = claimed else {
                break;
            };
            let jobs = self.clone();
            tasks.spawn(async move {
                let result = jobs.run_claimed(&job).await;
                jobs.wake();
                result
            });
        }
        Ok(())
    }

    async fn run_claimed(&self, job: &Job) -> Result<(), JobError> {
        let result = match job.step {
            Step::Download => self.download(job).await,
            Step::Inspect => self.inspect(job).await,
            Step::Identify => self.identify(job).await,
            Step::Extract => self.extract(job).await,
            Step::Import => self.import(job).await,
        };
        if let Err(error) = result {
            let detail = error.to_string();
            tracing::warn!(job = %job.id, step = job.step.label(), error = %detail, "job step stopped");
            self.handle_failure(job, error, &detail).await?;
        }
        Ok(())
    }

    async fn handle_failure(
        &self,
        job: &Job,
        error: JobError,
        detail: &str,
    ) -> Result<(), JobError> {
        let (step, state, delay) = match &error {
            JobError::Cancelled => (job.step, JobState::Cancelled, Duration::ZERO),
            JobError::MissingSource => (Step::Download, JobState::Failed, Duration::ZERO),
            JobError::Database(error) if error.is_busy() => {
                (job.step, JobState::Queued, Duration::from_secs(1))
            }
            JobError::Storage(StorageError::Waiting { .. })
            | JobError::Stage(StageError::Storage(StorageError::Waiting { .. })) => {
                (job.step, JobState::WaitingForSpace, SPACE_RECHECK)
            }
            JobError::Io(error)
            | JobError::Archive(ArchiveError::Io(error))
            | JobError::Stage(StageError::Io(error))
            | JobError::Import(ImportError::Io(error))
                if error.kind() == io::ErrorKind::StorageFull =>
            {
                (job.step, JobState::WaitingForSpace, SPACE_RECHECK)
            }
            JobError::Archive(ArchiveError::PasswordRequired | ArchiveError::PasswordRejected) => {
                self.0.passwords.lock().await.remove(&job.id);
                (job.step, JobState::WaitingForPassword, Duration::ZERO)
            }
            JobError::Provider(error) if job.step == Step::Download && error.transient() => {
                let attempt =
                    retry_busy("recording download retry", || self.0.db.attempt(job.id)).await?;
                if matches!(error, FichierError::SizeMismatch { .. }) {
                    retry_busy("invalidating download size", || {
                        self.0.db.invalidate_info(job.id)
                    })
                    .await?;
                }
                if attempt < self.0.config.limits.download_attempts {
                    let delay = if matches!(error, FichierError::RateLimited) {
                        Duration::from_secs(30)
                    } else {
                        backoff(attempt)
                    };
                    (Step::Download, JobState::Queued, delay)
                } else {
                    (Step::Download, JobState::Failed, Duration::ZERO)
                }
            }
            _ => (job.step, JobState::Failed, Duration::ZERO),
        };
        let _guard = self.0.actions.lock().await;
        if matches!(state, JobState::WaitingForSpace | JobState::Queued) && step != Step::Download {
            self.0.storage.defer_processing(job.id)?;
        } else {
            self.0.storage.release(job.id)?;
        }
        if state.terminal() {
            self.0.passwords.lock().await.remove(&job.id);
        }
        retry_busy("recording job failure", || {
            self.0
                .db
                .transition(job.id, step, state, Some(detail), delay)
        })
        .await?;
        self.release_cancelled(job.id).await
    }

    async fn transition(
        &self,
        job: Uuid,
        step: Step,
        state: JobState,
        detail: Option<&str>,
    ) -> Result<(), JobError> {
        let _guard = self.0.actions.lock().await;
        if state != JobState::Queued {
            self.0.storage.release(job)?;
        }
        retry_busy("recording job state", || {
            self.0
                .db
                .transition(job, step, state, detail, Duration::ZERO)
        })
        .await?;
        self.release_cancelled(job).await?;
        if state.terminal() {
            self.0.passwords.lock().await.remove(&job);
        }
        Ok(())
    }

    async fn release_cancelled(&self, job: Uuid) -> Result<(), JobError> {
        if retry_busy("reading job state", || self.0.db.job(job))
            .await?
            .is_some_and(|job| job.state == JobState::Cancelled)
        {
            self.0.storage.release(job)?;
            self.0.passwords.lock().await.remove(&job);
        }
        Ok(())
    }

    async fn check_cancelled(&self, job: Uuid) -> Result<(), JobError> {
        if self.0.db.is_cancelled(job).await? {
            return Err(JobError::Cancelled);
        }
        Ok(())
    }

    async fn wait_cancelled(&self, job: Uuid) -> Result<(), JobError> {
        loop {
            self.check_cancelled(job).await?;
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    async fn cancellable<T>(
        &self,
        job: Uuid,
        work: impl Future<Output = Result<T, JobError>>,
    ) -> Result<T, JobError> {
        self.check_cancelled(job).await?;
        tokio::select! {
            result = work => result,
            result = self.wait_cancelled(job) => {
                result?;
                Err(JobError::Cancelled)
            }
        }
    }

    async fn download(&self, job: &Job) -> Result<(), JobError> {
        let paths = &self.0.config.paths;
        let folder = staging::ensure_job_dir(&paths.downloads, job.id).await?;
        let source = folder.join(staging::SOURCE);
        let partial = folder.join(staging::PARTIAL_SOURCE);
        if let Some(size) = job.download_size
            && staging::is_complete(&source, bytes(size)?).await?
        {
            if let Err(error) = self
                .0
                .storage
                .reserve_processing(job.id, &[(Volume::Extraction, bytes(job.media_bytes)?)])
                && !matches!(error, StorageError::Waiting { .. })
            {
                return Err(error.into());
            }
            let _guard = self.0.actions.lock().await;
            self.0.db.download_complete(job.id).await?;
            return self.release_cancelled(job.id).await;
        }
        staging::remove_file(&source).await?;
        staging::remove_file(&partial).await?;
        let link: FileLink = job.source_url.parse()?;
        let info = match (&job.filename, job.download_size) {
            (Some(filename), Some(size)) => FileInfo {
                filename: filename.clone(),
                size: bytes(size)?,
            },
            _ => {
                self.cancellable(job.id, async {
                    Ok(self.0.config.fichier.file_info(&link).await?)
                })
                .await?
            }
        };
        let media = if video_extension(&info.filename).is_some() {
            info.size
        } else {
            estimate(info.size, self.0.config.limits.archive_margin_percent)?
        };
        self.0
            .db
            .info(job.id, &info.filename, info.size, media)
            .await?;
        self.0.storage.reserve(
            job.id,
            &[(Volume::Downloads, info.size), (Volume::Extraction, media)],
        )?;
        let url = self
            .cancellable(job.id, async {
                Ok(self.0.config.fichier.authorize_download(&link).await?)
            })
            .await?;
        self.0.db.downloading(job.id).await?;
        let (mut writer, reader) = duplex(staging::BUFFER_SIZE);
        let target = WriteTarget {
            path: &partial,
            job: job.id,
            volume: Volume::Downloads,
            size: info.size,
            expected_crc32: None,
            storage: &self.0.storage,
            rate_limit: self.0.download_rate_limit.as_ref(),
        };
        self.cancellable(job.id, async {
            tokio::try_join!(
                async move {
                    self.0
                        .config
                        .fichier
                        .download_to(&url, info.size, &mut writer)
                        .await?;
                    Ok::<(), JobError>(())
                },
                async {
                    target.write_from(reader).await?;
                    Ok::<(), JobError>(())
                },
            )?;
            Ok(())
        })
        .await?;
        commit_partial(&partial, &source).await?;
        let _guard = self.0.actions.lock().await;
        self.0.db.download_complete(job.id).await?;
        self.release_cancelled(job.id).await
    }

    async fn inspect(&self, job: &Job) -> Result<(), JobError> {
        let source = self.source(job).await?;
        let filename = job.filename.as_deref().ok_or(JobError::InvalidData)?;
        let size = bytes(job.download_size.ok_or(JobError::InvalidData)?)?;
        let direct = video_extension(filename).is_some();
        let archive;
        let items = if direct {
            vec![DiscoveredItem {
                filename,
                entry_path: None,
                size,
            }]
        } else {
            let scratch = staging::ensure_job_dir(&self.0.config.paths.extraction, job.id).await?;
            let extractor = self.0.config.seven_zip.with_scratch(scratch);
            let password = self.0.passwords.lock().await.get(&job.id).cloned();
            archive = self
                .cancellable(job.id, async {
                    Ok(extractor.inspect(&source, password.as_deref()).await?)
                })
                .await?;
            archive
                .videos()
                .map(|entry| {
                    let filename = entry
                        .path()
                        .rsplit('/')
                        .next()
                        .ok_or(JobError::InvalidData)?;
                    Ok(DiscoveredItem {
                        filename,
                        entry_path: Some(entry.path()),
                        size: entry.size(),
                    })
                })
                .collect::<Result<Vec<_>, JobError>>()?
        };
        if items.is_empty() {
            return Err(JobError::NoVideos);
        }
        let media_size = items.iter().try_fold(0u64, |total, item| {
            total.checked_add(item.size).ok_or(StorageError::Overflow)
        })?;
        if let Err(error) = self
            .0
            .storage
            .reserve_processing(job.id, &[(Volume::Extraction, media_size)])
            && !matches!(error, StorageError::Waiting { .. })
        {
            return Err(error.into());
        }
        let _guard = self.0.actions.lock().await;
        // Identification can reduce the actual demand before extraction starts.
        self.0.db.discover(job.id, &items, media_size).await?;
        self.release_cancelled(job.id).await
    }

    async fn identify(&self, job: &Job) -> Result<(), JobError> {
        let items = self.0.db.items(job.id).await?;
        let mixed = items
            .iter()
            .filter_map(|item| parse_filename(&item.filename).ok())
            .map(|parsed| parsed.kind)
            .fold((false, false), |(movie, episode), kind| {
                (
                    movie || kind == MediaKind::Movie,
                    episode || kind == MediaKind::Episode,
                )
            });
        let mut searches = HashMap::new();
        for item in items.iter().filter(|item| item.state == ItemState::Pending) {
            self.check_cancelled(job.id).await?;
            let parsed = match parse_item(item) {
                Ok(parsed) => parsed,
                Err(error) => {
                    self.0.db.item_review(item.id, &error.to_string()).await?;
                    continue;
                }
            };
            let remembered = if parsed.review.is_none() {
                self.0
                    .db
                    .remembered(parsed.kind, &parsed.title, parsed.year)
                    .await?
            } else {
                None
            };
            let key = (
                identify::kind_name(parsed.kind),
                parsed.title.clone(),
                parsed.alternate_titles.clone(),
                parsed.year,
                parsed.review.is_some(),
            );
            let (candidates, lookup_error) = if let Some(result) = searches.get(&key) {
                result
            } else {
                let titles = std::iter::once(parsed.title.as_str())
                    .chain(parsed.alternate_titles.iter().map(String::as_str))
                    .collect::<Vec<_>>();
                let result = self
                    .cancellable(job.id, async {
                        identify::search_identification(
                            &self.0.config.jellyfin,
                            &parsed,
                            &titles,
                            remembered.is_some(),
                        )
                        .await
                        .map_err(|error| JobError::Io(io::Error::other(error)))
                    })
                    .await;
                match result {
                    Ok(result) => searches.entry(key).or_insert(result),
                    Err(JobError::Cancelled) => return Err(JobError::Cancelled),
                    Err(error) => searches
                        .entry(key)
                        .or_insert_with(|| (Vec::new(), Some(error.to_string()))),
                }
            };
            let (selected, detail) = self
                .choose_metadata(
                    &parsed,
                    candidates,
                    remembered,
                    mixed.0 && mixed.1,
                    lookup_error.is_some(),
                )
                .await?;
            self.0
                .db
                .identified(
                    item.id,
                    &parsed,
                    candidates,
                    selected.as_ref(),
                    if selected.is_none() && parsed.review.is_none() && !(mixed.0 && mixed.1) {
                        lookup_error.as_deref().or(detail.as_deref())
                    } else {
                        detail.as_deref()
                    },
                )
                .await?;
        }
        for item in self
            .0
            .db
            .items(job.id)
            .await?
            .into_iter()
            .filter(|item| item.state == ItemState::Ready)
        {
            self.check_cancelled(job.id).await?;
            self.plan(&item).await?;
        }
        self.schedule_ready(job.id).await
    }

    async fn choose_metadata(
        &self,
        parsed: &ParsedMedia,
        candidates: &[Candidate],
        remembered: Option<Candidate>,
        mixed: bool,
        lookup_failed: bool,
    ) -> Result<(Option<Metadata>, Option<String>), JobError> {
        if mixed {
            return Ok((
                None,
                Some("Archive contains both movies and episodes".to_owned()),
            ));
        }
        let review = if parsed.review == Some(ReviewReason::ExtraOrCollection) {
            "Video may be a sample, extra or collection".to_owned()
        } else {
            "Confirm the media identity and numbering".to_owned()
        };
        if parsed.review.is_some() {
            return Ok((None, Some(review)));
        }
        let candidate = remembered
            .map(|mut remembered| {
                if let Some(current) = candidates
                    .iter()
                    .find(|candidate| candidate.same_identity(&remembered))
                {
                    remembered.merge(current.clone());
                }
                remembered
            })
            .or_else(|| {
                identify::automatic(parsed, candidates)
                    .filter(|candidate| !lookup_failed || candidate.library_id.is_some())
                    .cloned()
            });
        let Some(candidate) = candidate else {
            return Ok((None, Some(review)));
        };
        let (season, episode) = identify::numbering(parsed);
        let mut metadata = match Metadata::new(candidate, season, episode) {
            Ok(metadata) => metadata,
            Err(error) => return Ok((None, Some(error.to_string()))),
        };
        match metadata.enrich_episode(&self.0.config.jellyfin).await {
            Ok(()) => Ok((Some(metadata), None)),
            Err(error) => Ok((None, Some(error.to_string()))),
        }
    }

    async fn plan(&self, item: &MediaItem) -> Result<(), JobError> {
        let metadata = selected(item)?;
        let paths = &self.0.config.paths;
        let destination = match importer::destination(paths, &metadata, &item.filename) {
            Ok(destination) => destination,
            Err(error) => {
                self.0.db.item_review(item.id, &error.to_string()).await?;
                return Ok(());
            }
        };
        let path = destination.path.to_str().ok_or(JobError::InvalidData)?;
        if let Some(previous) = item.destination.as_deref()
            && previous != path
            && item.publication.is_none()
        {
            importer::remove_temporary(paths, Path::new(previous), item.id)?;
        }
        let approved = approved(item)?;
        match importer::conflict(paths, &destination, &metadata, approved.as_ref()) {
            Ok(Some(conflict)) if Some(&conflict) != approved.as_ref() => {
                self.0
                    .db
                    .conflict(item.id, path, &serde_json::to_string(&conflict)?)
                    .await?;
            }
            Ok(_) => self.0.db.plan_item(item.id, path).await?,
            Err(error) => self.0.db.item_review(item.id, &error.to_string()).await?,
        }
        Ok(())
    }

    async fn schedule_ready(&self, job: Uuid) -> Result<(), JobError> {
        let items = self.0.db.items(job).await?;
        if items.iter().all(|item| item.state.resolved()) {
            self.cleanup(job, false).await?;
            return self
                .transition(job, Step::Import, JobState::Completed, None)
                .await;
        }
        let requirements = self.item_requirements(&items).await?;
        if let Err(error) = self.0.storage.reserve_processing(job, &requirements)
            && !matches!(error, StorageError::Waiting { .. })
        {
            return Err(error.into());
        }
        let mut extract = false;
        for item in items.iter().filter(|item| item.state == ItemState::Ready) {
            if item.entry_path.is_none() || self.extracted(item).await? {
                return self
                    .transition(job, Step::Import, JobState::Queued, None)
                    .await;
            }
            extract = true;
        }
        if extract {
            self.transition(job, Step::Extract, JobState::Queued, None)
                .await
        } else {
            self.transition(
                job,
                Step::Identify,
                JobState::NeedsReview,
                Some("One or more videos require a decision"),
            )
            .await
        }
    }

    async fn extract(&self, job: &Job) -> Result<(), JobError> {
        let source = self.source(job).await?;
        let password = self.0.passwords.lock().await.get(&job.id).cloned();
        let folder = staging::ensure_job_dir(&self.0.config.paths.extraction, job.id).await?;
        let extractor = self.0.config.seven_zip.with_scratch(folder.clone());
        let archive = self
            .cancellable(job.id, async {
                Ok(extractor.inspect(&source, password.as_deref()).await?)
            })
            .await?;
        let items = self.0.db.items(job.id).await?;
        let mut selected = self
            .extraction_items(&archive, &items, &folder, password.is_some())
            .await?;
        if selected.is_empty() {
            if self.any_extracted(job.id).await? {
                return self
                    .transition(job.id, Step::Import, JobState::Queued, None)
                    .await;
            }
            if items.iter().any(|item| item.state == ItemState::Ready) {
                return Err(ArchiveError::PasswordRequired.into());
            }
            return self.schedule_ready(job.id).await;
        }
        let requirements = self.extraction_requirements(&selected)?;
        self.0.storage.reserve_processing(job.id, &requirements)?;
        if batch_possible(&archive, &selected) {
            match self
                .extract_group(
                    job.id,
                    &archive,
                    &selected,
                    password.as_deref(),
                    &folder,
                    true,
                )
                .await
            {
                Ok(()) => {
                    return self
                        .transition(job.id, Step::Import, JobState::Queued, None)
                        .await;
                }
                Err(
                    JobError::Stage(StageError::Checksum | StageError::Size(_))
                    | JobError::Archive(ArchiveError::SizeMismatch(_) | ArchiveError::ToolFailed(_)),
                ) => {
                    // A format without trustworthy concatenation boundaries can
                    // still be safely extracted using literal single-entry selection.
                    for (item, _) in &selected {
                        staging::remove_file(&folder.join(format!("{}.partial", item.id))).await?;
                    }
                    self.0.storage.reserve_processing(job.id, &requirements)?;
                }
                Err(error) => return Err(error),
            }
        }
        selected.sort_by_key(|(_, entry)| entry.encrypted());
        for selection in &selected {
            let result = self
                .extract_group(
                    job.id,
                    &archive,
                    std::slice::from_ref(selection),
                    password.as_deref(),
                    &folder,
                    false,
                )
                .await;
            match result {
                Ok(()) => (),
                Err(JobError::Archive(
                    ArchiveError::PasswordRequired | ArchiveError::PasswordRejected,
                )) => {
                    self.0.passwords.lock().await.remove(&job.id);
                    if self.any_extracted(job.id).await? {
                        return self
                            .transition(job.id, Step::Import, JobState::Queued, None)
                            .await;
                    }
                    return result;
                }
                Err(error) => return Err(error),
            }
        }
        self.transition(job.id, Step::Import, JobState::Queued, None)
            .await
    }

    async fn extraction_items<'a>(
        &self,
        archive: &'a Archive,
        items: &'a [MediaItem],
        folder: &Path,
        has_password: bool,
    ) -> Result<Vec<(&'a MediaItem, &'a ArchiveEntry)>, JobError> {
        let mut ready = items
            .iter()
            .filter(|item| item.state == ItemState::Ready)
            .map(|item| {
                let key = item.entry_path.as_deref().ok_or(JobError::InvalidData)?;
                Ok((key, item))
            })
            .collect::<Result<HashMap<_, _>, JobError>>()?;
        let mut selected = Vec::new();
        // Preserve the listing order for solid-archive concatenation.
        for entry in archive.videos() {
            let Some(item) = ready.remove(entry.path()) else {
                continue;
            };
            if bytes(item.size)? != entry.size() {
                return Err(JobError::InvalidData);
            }
            if self.extracted(item).await? || (entry.encrypted() && !has_password) {
                continue;
            }
            staging::remove_file(&folder.join(format!("{}.partial", item.id))).await?;
            selected.push((item, entry));
        }
        if !ready.is_empty() {
            return Err(JobError::InvalidData);
        }
        Ok(selected)
    }

    fn extraction_requirements(
        &self,
        selected_items: &[(&MediaItem, &ArchiveEntry)],
    ) -> Result<Vec<(Volume, u64)>, JobError> {
        let mut requirements = Vec::new();
        for (item, entry) in selected_items {
            requirements.push((Volume::Extraction, entry.size()));
            let plan =
                importer::destination(&self.0.config.paths, &selected(item)?, &item.filename)?;
            if !self.0.storage.can_move(Volume::Extraction, plan.volume) {
                requirements.push((plan.volume, entry.size()));
            }
        }
        Ok(requirements)
    }

    async fn extract_group(
        &self,
        job: Uuid,
        archive: &Archive,
        items: &[(&MediaItem, &ArchiveEntry)],
        password: Option<&str>,
        folder: &Path,
        verify_crc: bool,
    ) -> Result<(), JobError> {
        let (mut writer, mut reader) = duplex(staging::BUFFER_SIZE);
        let entries = items.iter().map(|(_, entry)| *entry).collect::<Vec<_>>();
        let extractor = self.0.config.seven_zip.with_scratch(folder.to_owned());
        self.cancellable(job, async {
            tokio::try_join!(
                async move {
                    extractor
                        .extract_entries(
                            archive,
                            &entries,
                            password,
                            self.0.config.limits.extraction_timeout,
                            &mut writer,
                        )
                        .await?;
                    Ok::<(), JobError>(())
                },
                async {
                    for (item, entry) in items {
                        let partial = folder.join(format!("{}.partial", item.id));
                        let target = WriteTarget {
                            path: &partial,
                            job,
                            volume: Volume::Extraction,
                            size: entry.size(),
                            expected_crc32: if verify_crc { entry.crc32() } else { None },
                            storage: &self.0.storage,
                            rate_limit: None,
                        };
                        target.write_from((&mut reader).take(entry.size())).await?;
                    }
                    Ok::<(), JobError>(())
                },
            )?;
            Ok(())
        })
        .await?;
        for (item, _) in items {
            commit_partial(
                &folder.join(format!("{}.partial", item.id)),
                &self.extracted_path(item),
            )
            .await?;
        }
        Ok(())
    }

    async fn any_extracted(&self, job: Uuid) -> Result<bool, JobError> {
        for item in self
            .0
            .db
            .items(job)
            .await?
            .iter()
            .filter(|item| item.state == ItemState::Ready)
        {
            if self.extracted(item).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn import(&self, job: &Job) -> Result<(), JobError> {
        for item in self.0.db.items(job.id).await? {
            if item.publication.is_some() {
                self.reconcile_item(&item).await?;
            }
        }
        let mut ready = Vec::new();
        let mut requirements = Vec::new();
        for item in self
            .0
            .db
            .items(job.id)
            .await?
            .into_iter()
            .filter(|item| item.state == ItemState::Ready)
        {
            self.check_cancelled(job.id).await?;
            if item.entry_path.is_some() && !self.extracted(&item).await? {
                continue;
            }
            self.plan(&item).await?;
            let item = self
                .0
                .db
                .item(job.id, item.id)
                .await?
                .ok_or(JobError::InvalidData)?;
            if item.state != ItemState::Ready {
                continue;
            }
            let plan =
                importer::destination(&self.0.config.paths, &selected(&item)?, &item.filename)?;
            let source_volume = item_source_volume(&item);
            if !self.0.storage.can_move(source_volume, plan.volume) {
                importer::remove_temporary(&self.0.config.paths, &plan.path, item.id)?;
                requirements.push((plan.volume, bytes(item.size)?));
            }
            ready.push((item, plan));
        }
        self.0.storage.reserve_processing(job.id, &requirements)?;
        for (item, plan) in ready {
            self.import_item(job, &item, plan).await?;
        }
        self.schedule_ready(job.id).await
    }

    async fn import_item(
        &self,
        job: &Job,
        item: &MediaItem,
        plan: importer::Destination,
    ) -> Result<(), JobError> {
        self.check_cancelled(job.id).await?;
        let paths = &self.0.config.paths;
        let metadata = selected(item)?;
        let approved = approved(item)?;
        let current = importer::conflict(paths, &plan, &metadata, approved.as_ref())?;
        if let Some(conflict) = &current
            && current != approved
        {
            self.0
                .db
                .conflict(
                    item.id,
                    plan.path.to_str().ok_or(JobError::InvalidData)?,
                    &serde_json::to_string(conflict)?,
                )
                .await?;
            return Ok(());
        }
        let source = if item.entry_path.is_none() {
            self.source(job).await?
        } else {
            self.extracted_path(item)
        };
        importer::prepare_directory(paths, &plan)?;
        let prepared = if self
            .0
            .storage
            .can_move(item_source_volume(item), plan.volume)
        {
            source
        } else {
            self.copy_video(item, &plan, &source).await?
        };
        self.check_cancelled(job.id).await?;
        let publication =
            Publication::new(item.id, prepared, plan.path, bytes(item.size)?, current)?;
        self.0
            .db
            .publishing(item.id, &serde_json::to_string(&publication)?)
            .await?;
        let commit = publication.clone();
        let paths_copy = paths.clone();
        let result = tokio::task::spawn_blocking(move || commit.publish(&paths_copy)).await?;
        if let Err(error) = result {
            let recovered = self.recover(&publication).await?;
            if recovered == Recovery::Prepared {
                self.0.db.reset_publication(item.id).await?;
                if matches!(error, ImportError::Changed) {
                    self.plan(item).await?;
                    return Ok(());
                }
                return Err(error.into());
            }
        }
        self.complete_publication(item.id, &publication).await?;
        self.notify_item(item).await?;
        Ok(())
    }

    async fn copy_video(
        &self,
        item: &MediaItem,
        plan: &importer::Destination,
        source: &Path,
    ) -> Result<PathBuf, JobError> {
        let partial = plan.temporary(item.id)?;
        let reader = fs::OpenOptions::new()
            .read(true)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed())
            .open(source)
            .await?;
        let file = importer::create_temporary(&self.0.config.paths, plan, item.id)?;
        let target = WriteTarget {
            path: &partial,
            job: item.job_id,
            volume: plan.volume,
            size: bytes(item.size)?,
            expected_crc32: None,
            storage: &self.0.storage,
            rate_limit: None,
        };
        self.cancellable(item.job_id, async {
            target.write_into(fs::File::from_std(file), reader).await?;
            Ok(())
        })
        .await?;
        Ok(partial)
    }

    async fn recover(&self, publication: &Publication) -> Result<Recovery, JobError> {
        let publication = publication.clone();
        let paths = self.0.config.paths.clone();
        Ok(tokio::task::spawn_blocking(move || publication.recover(&paths)).await??)
    }

    async fn complete_publication(
        &self,
        item: Uuid,
        publication: &Publication,
    ) -> Result<(), JobError> {
        self.0.db.imported(item).await?;
        let cleanup = publication.clone();
        let paths = self.0.config.paths.clone();
        tokio::task::spawn_blocking(move || cleanup.cleanup(&paths)).await??;
        self.0.db.finish_publication(item).await?;
        Ok(())
    }

    async fn reconcile_item(&self, item: &MediaItem) -> Result<(), JobError> {
        let publication: Publication =
            serde_json::from_str(item.publication.as_deref().ok_or(JobError::InvalidData)?)?;
        if item.state == ItemState::Imported {
            return self.complete_publication(item.id, &publication).await;
        }
        match self.recover(&publication).await? {
            Recovery::Published => {
                self.complete_publication(item.id, &publication).await?;
                self.notify_item(item).await?;
            }
            Recovery::Prepared => self.0.db.reset_publication(item.id).await?,
        }
        Ok(())
    }

    async fn reconcile_publications(&self) -> Result<(), JobError> {
        for item in self.0.db.publications().await? {
            if let Err(error) = self.reconcile_item(&item).await {
                tracing::warn!(job = %item.job_id, error = %error, "could not reconcile publication");
                self.0
                    .db
                    .transition(
                        item.job_id,
                        Step::Import,
                        JobState::Failed,
                        Some(&error.to_string()),
                        Duration::ZERO,
                    )
                    .await?;
            }
        }
        Ok(())
    }

    async fn notify_item(&self, item: &MediaItem) -> Result<(), JobError> {
        let path = item.destination.as_deref().ok_or(JobError::InvalidData)?;
        let error = self
            .0
            .config
            .jellyfin
            .notify_added(Path::new(path))
            .await
            .err();
        let detail = error.map(|error| format!("Imported; Jellyfin notification failed: {error}"));
        self.0
            .db
            .notification_result(item.id, detail.as_deref())
            .await?;
        Ok(())
    }

    async fn restore_reservations(&self) -> Result<(), JobError> {
        let mut jobs = self.0.db.jobs(false).await?;
        jobs.sort_by_key(|job| match job.step {
            Step::Import => 0,
            Step::Extract => 1,
            Step::Identify => 2,
            Step::Inspect => 3,
            Step::Download => 4,
        });
        for job in jobs {
            if job.state != JobState::Queued
                && !(job.state == JobState::WaitingForSpace && job.step != Step::Download)
            {
                continue;
            }
            let requirements = match self.recovery_requirements(&job).await {
                Ok(requirements) => requirements,
                Err(JobError::Database(error)) => return Err(error.into()),
                Err(error) => {
                    tracing::warn!(job = %job.id, %error, "could not restore job staging commitments");
                    self.0
                        .db
                        .transition(
                            job.id,
                            job.step,
                            JobState::Failed,
                            Some(&error.to_string()),
                            Duration::ZERO,
                        )
                        .await?;
                    continue;
                }
            };
            if let Err(error) = self.0.storage.reserve_processing(job.id, &requirements)
                && !matches!(error, StorageError::Waiting { .. })
            {
                return Err(error.into());
            }
        }
        Ok(())
    }

    async fn recovery_requirements(&self, job: &Job) -> Result<Vec<(Volume, u64)>, JobError> {
        if job.step == Step::Download {
            // A shutdown after the durable source rename but before the
            // database transition still leaves a reusable completed download.
            if job.download_size.is_some() && self.source(job).await.is_ok() {
                return Ok(vec![(Volume::Extraction, bytes(job.media_bytes)?)]);
            }
            return Ok(Vec::new());
        }
        let items = self.0.db.items(job.id).await?;
        if items.is_empty() {
            return Ok(vec![(Volume::Extraction, bytes(job.media_bytes)?)]);
        }
        self.item_requirements(&items).await
    }

    async fn item_requirements(&self, items: &[MediaItem]) -> Result<Vec<(Volume, u64)>, JobError> {
        let mut requirements = Vec::new();
        for item in items {
            let size = bytes(item.size)?;
            match item.state {
                ItemState::Pending => requirements.push((Volume::Extraction, size)),
                ItemState::Ready => {
                    let source = item_source_volume(item);
                    if source == Volume::Extraction && !self.extracted(item).await? {
                        requirements.push((source, size));
                    }
                    let metadata = selected(item)?;
                    if let Ok(plan) =
                        importer::destination(&self.0.config.paths, &metadata, &item.filename)
                        && !self.0.storage.can_move(source, plan.volume)
                    {
                        requirements.push((plan.volume, size));
                    }
                }
                _ => (),
            }
        }
        Ok(requirements)
    }

    async fn source(&self, job: &Job) -> Result<PathBuf, JobError> {
        let folder = staging::job_dir(&self.0.config.paths.downloads, job.id);
        if !fs::symlink_metadata(&folder)
            .await
            .is_ok_and(|metadata| metadata.is_dir())
        {
            return Err(JobError::MissingSource);
        }
        let source = folder.join(staging::SOURCE);
        if !staging::is_complete(
            &source,
            bytes(job.download_size.ok_or(JobError::InvalidData)?)?,
        )
        .await?
        {
            return Err(JobError::MissingSource);
        }
        Ok(source)
    }

    fn extracted_path(&self, item: &MediaItem) -> PathBuf {
        staging::job_dir(&self.0.config.paths.extraction, item.job_id)
            .join(format!("{}.ready", item.id))
    }

    async fn extracted(&self, item: &MediaItem) -> Result<bool, JobError> {
        let folder = staging::job_dir(&self.0.config.paths.extraction, item.job_id);
        match fs::symlink_metadata(&folder).await {
            Ok(metadata) if metadata.is_dir() => (),
            Ok(_) => return Err(ImportError::UnsafePath.into()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        }
        Ok(staging::is_complete(&self.extracted_path(item), bytes(item.size)?).await?)
    }

    async fn cleanup(&self, job: Uuid, discarded: bool) -> Result<(), JobError> {
        for item in self.0.db.items(job).await? {
            if let Some(path) = item.destination.as_deref() {
                let path = Path::new(path);
                if let Some(parent) = path.parent()
                    && (parent.starts_with(&self.0.config.paths.movies)
                        || parent.starts_with(&self.0.config.paths.series))
                {
                    importer::remove_temporary(&self.0.config.paths, path, item.id)?;
                }
            }
        }
        staging::remove_job_dir(&self.0.config.paths.downloads, job).await?;
        staging::remove_job_dir(&self.0.config.paths.extraction, job).await?;
        self.0.db.cleanup_record(job, discarded).await?;
        Ok(())
    }
}

const fn item_source_volume(item: &MediaItem) -> Volume {
    if item.entry_path.is_none() {
        Volume::Downloads
    } else {
        Volume::Extraction
    }
}

fn parse_item(item: &MediaItem) -> Result<ParsedMedia, crate::media::FilenameError> {
    let mut parsed = parse_filename(&item.filename)?;
    if parsed.review.is_none()
        && item.entry_path.as_deref().is_some_and(|path| {
            path.rsplit_once('/')
                .is_some_and(|(directory, _)| extra_hint(directory))
        })
    {
        parsed.review = Some(ReviewReason::ExtraOrCollection);
    }
    Ok(parsed)
}

fn batch_possible(archive: &Archive, items: &[(&MediaItem, &ArchiveEntry)]) -> bool {
    archive.is_solid()
        && items.len() > 1
        && items.iter().all(|(_, entry)| entry.crc32().is_some())
        && (items.iter().all(|(_, entry)| entry.encrypted())
            || items.iter().all(|(_, entry)| !entry.encrypted()))
        && items
            .iter()
            .map(|(_, entry)| entry.path().len().saturating_add(1))
            .fold(0usize, usize::saturating_add)
            <= MAX_BATCH_NAMES
}

fn selected(item: &MediaItem) -> Result<Metadata, JobError> {
    Ok(serde_json::from_str(
        item.selected.as_deref().ok_or(JobError::InvalidData)?,
    )?)
}

fn approved(item: &MediaItem) -> Result<Option<Conflict>, JobError> {
    Ok(item
        .replacement
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?)
}

fn bytes(size: i64) -> Result<u64, JobError> {
    u64::try_from(size).map_err(|_| JobError::InvalidData)
}

fn estimate(size: u64, percent: u64) -> Result<u64, StorageError> {
    let extra = u128::from(size)
        .saturating_mul(u128::from(percent))
        .div_ceil(100);
    let extra = u64::try_from(extra).map_err(|_| StorageError::Overflow)?;
    size.checked_add(extra).ok_or(StorageError::Overflow)
}

fn backoff(attempt: i64) -> Duration {
    let exponent = u32::try_from(attempt.clamp(1, 6)).unwrap_or(1);
    Duration::from_secs(2u64.saturating_pow(exponent))
}

async fn commit_partial(partial: &Path, destination: &Path) -> Result<(), JobError> {
    let partial = partial.to_owned();
    let destination = destination.to_owned();
    tokio::task::spawn_blocking(move || {
        rustix::fs::renameat_with(
            rustix::fs::CWD,
            &partial,
            rustix::fs::CWD,
            &destination,
            rustix::fs::RenameFlags::NOREPLACE,
        )
        .map_err(io::Error::from)?;
        staging::sync_directory(
            destination
                .parent()
                .ok_or_else(|| io::Error::other("missing staging directory"))?,
        )
    })
    .await??;
    Ok(())
}

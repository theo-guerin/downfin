use std::{
    fmt, fs,
    future::Future,
    io,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::Path,
    sync::Arc,
    time::Duration,
};

use sqlx::{
    ConnectOptions, SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions},
};
use thiserror::Error;
use uuid::Uuid;

use crate::{
    fichier::FileLink,
    identify::{self, Candidate, Metadata},
    jellyfin::{Administrator, AdministratorLogin},
    media::{MediaKind, ParsedMedia},
};

#[derive(Debug, Error)]
pub enum DbError {
    #[error("could not open the application state directory: {0}")]
    Io(#[from] io::Error),
    #[error("could not initialize database schema: {0}")]
    Migration(#[from] sqlx::migrate::MigrateError),
    #[error("database operation failed: {0}")]
    Sql(#[from] sqlx::Error),
    #[error("the file size exceeds the database's supported range")]
    Size,
    #[error("another Downfin process is using this state directory")]
    Locked,
    #[error("the link already has an active job")]
    DuplicateLink,
    #[error("invalid persisted media metadata")]
    Json(#[from] serde_json::Error),
    #[error("the replacement download contains different media from the original job")]
    SourceChanged,
}

impl DbError {
    pub(crate) fn is_busy(&self) -> bool {
        match self {
            // SQLite's extended result codes retain the primary code in the low byte.
            Self::Sql(sqlx::Error::Database(error)) => error
                .code()
                .and_then(|code| code.parse::<i32>().ok())
                .is_some_and(|code| code & 0xff == 5),
            // A blocked query can also make other callers time out waiting for the pool.
            Self::Sql(sqlx::Error::PoolTimedOut) => true,
            _ => false,
        }
    }
}

pub(crate) async fn retry_busy<T, F: Future<Output = Result<T, DbError>>>(
    operation: &str,
    mut run: impl FnMut() -> F,
) -> Result<T, DbError> {
    loop {
        match run().await {
            Err(error) if error.is_busy() => {
                tracing::warn!(operation, %error, "database busy; retrying");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            result => return result,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Database {
    pool: SqlitePool,
    read_pool: SqlitePool,
    _lock: Arc<fs::File>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, sqlx::Type)]
#[sqlx(rename_all = "snake_case")]
pub enum Step {
    Download,
    Inspect,
    Identify,
    Extract,
    Import,
}

impl Step {
    pub const fn active_state(self) -> JobState {
        match self {
            Self::Download => JobState::Resolving,
            Self::Inspect => JobState::Inspecting,
            Self::Identify => JobState::Identifying,
            Self::Extract => JobState::Extracting,
            Self::Import => JobState::Importing,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Download => "download",
            Self::Inspect => "inspection",
            Self::Identify => "identification",
            Self::Extract => "extraction",
            Self::Import => "import",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, sqlx::Type)]
#[sqlx(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Resolving,
    WaitingForSpace,
    Downloading,
    Inspecting,
    Identifying,
    Extracting,
    Importing,
    WaitingForPassword,
    NeedsReview,
    Completed,
    Failed,
    Cancelled,
}

impl JobState {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Queued => "Queued",
            Self::Resolving => "Resolving link",
            Self::WaitingForSpace => "Waiting for space",
            Self::Downloading => "Downloading",
            Self::Inspecting => "Inspecting",
            Self::Identifying => "Identifying",
            Self::Extracting => "Extracting",
            Self::Importing => "Importing",
            Self::WaitingForPassword => "Waiting for password",
            Self::NeedsReview => "Needs review",
            Self::Completed => "Completed",
            Self::Failed => "Failed",
            Self::Cancelled => "Cancelled",
        }
    }

    pub const fn terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    pub const fn active(self) -> bool {
        matches!(
            self,
            Self::Resolving
                | Self::Downloading
                | Self::Inspecting
                | Self::Identifying
                | Self::Extracting
                | Self::Importing
        )
    }

    pub const fn retryable(self) -> bool {
        matches!(self, Self::Failed | Self::Cancelled)
    }
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct Job {
    pub id: Uuid,
    pub source_url: String,
    pub submitter_id: Uuid,
    pub submitter_name: String,
    pub state: JobState,
    pub step: Step,
    pub filename: Option<String>,
    pub download_size: Option<i64>,
    pub downloaded_bytes: i64,
    pub media_bytes: i64,
    pub download_attempts: i64,
    pub detail: Option<String>,
    pub cancel_requested: bool,
    pub created_at: i64,
    pub updated_at: i64,
    pub available_at: i64,
    pub download_started_at: Option<i64>,
    pub staged: bool,
    pub staging_discarded: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, sqlx::Type)]
#[sqlx(rename_all = "snake_case")]
pub enum ItemState {
    Pending,
    NeedsReview,
    Ready,
    Conflict,
    Publishing,
    Imported,
    Skipped,
}

impl ItemState {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Pending => "Awaiting identification",
            Self::NeedsReview => "Needs review",
            Self::Ready => "Ready to import",
            Self::Conflict => "Duplicate",
            Self::Publishing => "Importing",
            Self::Imported => "Imported",
            Self::Skipped => "Skipped",
        }
    }

    pub const fn resolved(self) -> bool {
        matches!(self, Self::Imported | Self::Skipped)
    }
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct MediaItem {
    pub id: Uuid,
    pub job_id: Uuid,
    pub filename: String,
    pub entry_path: Option<String>,
    pub size: i64,
    pub state: ItemState,
    pub parsed: Option<String>,
    pub candidates: Option<String>,
    pub selected: Option<String>,
    pub destination: Option<String>,
    pub detail: Option<String>,
    pub conflict: Option<String>,
    pub replacement: Option<String>,
    pub decided_by: Option<Uuid>,
    pub publication: Option<String>,
    pub notification_pending: bool,
}

#[derive(Debug)]
pub struct DiscoveredItem<'a> {
    pub filename: &'a str,
    pub entry_path: Option<&'a str>,
    pub size: u64,
}

#[derive(sqlx::FromRow)]
pub struct Session {
    pub id: Uuid,
    pub csrf: Uuid,
    pub user_id: Uuid,
    pub username: String,
    pub token: String,
    pub expires_at: i64,
    pub validated_at: i64,
}

impl fmt::Debug for Session {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Session")
            .field("user_id", &self.user_id)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

impl Database {
    pub async fn open(data: &Path) -> Result<Self, DbError> {
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed())
            .open(data.join("downfin.lock"))?;
        restrict_file(&lock)?;
        match lock.try_lock() {
            Ok(()) => (),
            Err(std::fs::TryLockError::WouldBlock) => return Err(DbError::Locked),
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
        let path = data.join("downfin.sqlite3");
        // Pre-create with restricted permissions so tokens are private even before SQLite opens it.
        let database_file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed())
            .open(&path)?;
        restrict_file(&database_file)?;
        drop(database_file);
        let options = SqliteConnectOptions::new()
            .filename(path)
            .foreign_keys(true)
            .pragma("trusted_schema", "OFF")
            .busy_timeout(Duration::from_secs(5))
            .disable_statement_logging();
        // Keep one persistent connection per pool and serialize all writes.
        let pool_options = SqlitePoolOptions::new()
            .max_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
            .test_before_acquire(false);
        let pool = pool_options
            .clone()
            .connect_with(options.clone().journal_mode(SqliteJournalMode::Wal))
            .await?;
        sqlx::migrate!("./migrations").run(&pool).await?;
        // WAL readers can use the committed snapshot while a writer waits for disk I/O.
        // Open the reader after migrations and inherit the existing WAL journal mode.
        let read_pool = pool_options.connect_with(options.read_only(true)).await?;
        let database = Self {
            pool,
            read_pool,
            _lock: Arc::new(lock),
        };
        database.purge_sessions().await?;
        Ok(database)
    }

    pub async fn recover_jobs(&self) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE jobs SET state = CASE WHEN cancel_requested THEN 'cancelled' ELSE 'queued' END,
             detail = CASE WHEN cancel_requested THEN 'Cancelled during shutdown' ELSE 'Resuming interrupted work' END,
             cancel_requested = FALSE, available_at = unixepoch(), updated_at = unixepoch()
             WHERE state IN ('resolving', 'downloading', 'inspecting', 'identifying', 'extracting', 'importing')",
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn enqueue(
        &self,
        user: &Administrator,
        links: &[FileLink],
    ) -> Result<usize, DbError> {
        let mut transaction = self.pool.begin().await?;
        let mut count = 0usize;
        for link in links {
            let result = sqlx::query(
                "INSERT INTO jobs (id, source_url, submitter_id, submitter_name, state, step)
                 VALUES (?, ?, ?, ?, 'queued', 'download') ON CONFLICT DO NOTHING",
            )
            .bind(Uuid::new_v4())
            .bind(link.as_str())
            .bind(user.id)
            .bind(&user.name)
            .execute(&mut *transaction)
            .await?;
            count =
                count.saturating_add(usize::try_from(result.rows_affected()).unwrap_or_default());
        }
        transaction.commit().await?;
        Ok(count)
    }

    pub async fn jobs(&self, history: bool) -> Result<Vec<Job>, DbError> {
        let query = if history {
            "SELECT * FROM jobs WHERE state IN ('completed', 'failed', 'cancelled')
             ORDER BY updated_at DESC, id LIMIT 200"
        } else {
            "SELECT * FROM jobs WHERE state NOT IN ('completed', 'failed', 'cancelled')
             ORDER BY created_at, rowid"
        };
        Ok(sqlx::query_as(query).fetch_all(&self.read_pool).await?)
    }

    pub async fn job(&self, id: Uuid) -> Result<Option<Job>, DbError> {
        Ok(sqlx::query_as("SELECT * FROM jobs WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.read_pool)
            .await?)
    }

    pub async fn items(&self, job_id: Uuid) -> Result<Vec<MediaItem>, DbError> {
        Ok(
            sqlx::query_as("SELECT * FROM media_items WHERE job_id = ? ORDER BY rowid")
                .bind(job_id)
                .fetch_all(&self.read_pool)
                .await?,
        )
    }

    pub async fn item(&self, job_id: Uuid, item_id: Uuid) -> Result<Option<MediaItem>, DbError> {
        Ok(
            sqlx::query_as("SELECT * FROM media_items WHERE job_id = ? AND id = ?")
                .bind(job_id)
                .bind(item_id)
                .fetch_optional(&self.read_pool)
                .await?,
        )
    }

    pub async fn identified(
        &self,
        item: Uuid,
        parsed: &ParsedMedia,
        candidates: &[Candidate],
        selected: Option<&Metadata>,
        detail: Option<&str>,
    ) -> Result<(), DbError> {
        let state = if selected.is_some() {
            ItemState::Ready
        } else {
            ItemState::NeedsReview
        };
        sqlx::query(
            "UPDATE media_items SET parsed = ?, candidates = ?, selected = ?, state = ?, detail = ?
             WHERE id = ? AND state = 'pending'",
        )
        .bind(serde_json::to_string(parsed)?)
        .bind(serde_json::to_string(candidates)?)
        .bind(selected.map(serde_json::to_string).transpose()?)
        .bind(state)
        .bind(detail)
        .bind(item)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn item_review(&self, item: Uuid, detail: &str) -> Result<(), DbError> {
        sqlx::query("UPDATE media_items SET state = 'needs_review', detail = ? WHERE id = ?")
            .bind(detail)
            .bind(item)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn plan_item(&self, item: Uuid, destination: &str) -> Result<(), DbError> {
        sqlx::query("UPDATE media_items SET destination = ?, detail = NULL WHERE id = ?")
            .bind(destination)
            .bind(item)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn conflict(
        &self,
        item: Uuid,
        destination: &str,
        conflict: &str,
    ) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE media_items SET state = 'conflict', destination = ?, conflict = ?, replacement = NULL,
             detail = 'Existing media requires a decision' WHERE id = ?",
        )
        .bind(destination)
        .bind(conflict)
        .bind(item)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn search_results(
        &self,
        job: Uuid,
        item: Uuid,
        candidates: &[Candidate],
    ) -> Result<bool, DbError> {
        let result = sqlx::query(
            "UPDATE media_items SET candidates = ? WHERE id = ? AND job_id = ? AND state = 'needs_review'
             AND EXISTS (SELECT 1 FROM jobs WHERE id = ? AND state = 'needs_review')",
        )
        .bind(serde_json::to_string(candidates)?)
        .bind(item)
        .bind(job)
        .bind(job)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() != 0)
    }

    pub async fn manual_match(
        &self,
        job: Uuid,
        item: Uuid,
        metadata: &Metadata,
        destination: &str,
        administrator: Uuid,
        parsed: Option<&ParsedMedia>,
    ) -> Result<bool, DbError> {
        let mut transaction = self.pool.begin().await?;
        let result = sqlx::query(
            "UPDATE media_items SET state = 'ready', selected = ?, destination = ?, detail = NULL,
             conflict = NULL, replacement = NULL, decided_by = ?
             WHERE id = ? AND job_id = ? AND state = 'needs_review'
             AND EXISTS (SELECT 1 FROM jobs WHERE id = ? AND state = 'needs_review')",
        )
        .bind(serde_json::to_string(metadata)?)
        .bind(destination)
        .bind(administrator)
        .bind(item)
        .bind(job)
        .bind(job)
        .execute(&mut *transaction)
        .await?;
        if result.rows_affected() == 0 {
            return Ok(false);
        }
        if let Some(parsed) = parsed
            && parsed.kind == metadata.identity.kind
            && parsed.review.is_none()
            && !parsed.title.trim().is_empty()
        {
            sqlx::query(
                "INSERT INTO confirmed_matches (kind, normalized_title, year, identity) VALUES (?, ?, ?, ?)
                 ON CONFLICT(kind, normalized_title, year) DO UPDATE SET identity = excluded.identity",
            )
            .bind(identify::kind_name(parsed.kind))
            .bind(identify::normalize_title(&parsed.title))
            .bind(i64::from(parsed.year.unwrap_or_default()))
            .bind(serde_json::to_string(&metadata.identity)?)
            .execute(&mut *transaction)
            .await?;
        }
        requeue_review(&mut transaction, job).await?;
        transaction.commit().await?;
        Ok(true)
    }

    pub async fn remembered(
        &self,
        kind: MediaKind,
        title: &str,
        year: Option<u16>,
    ) -> Result<Option<Candidate>, DbError> {
        let identity: Option<String> = sqlx::query_scalar(
            "SELECT identity FROM confirmed_matches WHERE kind = ? AND normalized_title = ? AND year = ?",
        )
        .bind(identify::kind_name(kind))
        .bind(identify::normalize_title(title))
        .bind(i64::from(year.unwrap_or_default()))
        .fetch_optional(&self.read_pool)
        .await?;
        Ok(identity.as_deref().map(serde_json::from_str).transpose()?)
    }

    pub async fn skip_item(
        &self,
        job: Uuid,
        item: Uuid,
        administrator: Uuid,
    ) -> Result<bool, DbError> {
        let mut transaction = self.pool.begin().await?;
        let result = sqlx::query(
            "UPDATE media_items SET state = 'skipped', detail = 'Skipped by administrator', decided_by = ?
             WHERE id = ? AND job_id = ? AND state IN ('needs_review', 'conflict')
             AND EXISTS (SELECT 1 FROM jobs WHERE id = ? AND state = 'needs_review')",
        )
        .bind(administrator)
        .bind(item)
        .bind(job)
        .bind(job)
        .execute(&mut *transaction)
        .await?;
        if result.rows_affected() == 0 {
            return Ok(false);
        }
        requeue_review(&mut transaction, job).await?;
        transaction.commit().await?;
        Ok(true)
    }

    pub async fn replace_item(
        &self,
        job: Uuid,
        item: Uuid,
        administrator: Uuid,
        conflict: &str,
    ) -> Result<bool, DbError> {
        let mut transaction = self.pool.begin().await?;
        let result = sqlx::query(
            "UPDATE media_items SET state = 'ready', replacement = conflict, decided_by = ?, detail = NULL
             WHERE id = ? AND job_id = ? AND state = 'conflict' AND conflict = ?
             AND EXISTS (SELECT 1 FROM jobs WHERE id = ? AND state = 'needs_review')",
        )
        .bind(administrator)
        .bind(item)
        .bind(job)
        .bind(conflict)
        .bind(job)
        .execute(&mut *transaction)
        .await?;
        if result.rows_affected() == 0 {
            return Ok(false);
        }
        requeue_review(&mut transaction, job).await?;
        transaction.commit().await?;
        Ok(true)
    }

    pub async fn publishing(&self, item: Uuid, publication: &str) -> Result<(), DbError> {
        sqlx::query("UPDATE media_items SET state = 'publishing', publication = ? WHERE id = ? AND state = 'ready'")
            .bind(publication)
            .bind(item)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn publications(&self) -> Result<Vec<MediaItem>, DbError> {
        Ok(
            sqlx::query_as("SELECT * FROM media_items WHERE publication IS NOT NULL")
                .fetch_all(&self.read_pool)
                .await?,
        )
    }

    pub async fn reset_publication(&self, item: Uuid) -> Result<(), DbError> {
        sqlx::query("UPDATE media_items SET state = 'ready', publication = NULL WHERE id = ? AND state = 'publishing'")
            .bind(item)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn imported(&self, item: Uuid) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE media_items SET state = 'imported', detail = NULL, notification_pending = TRUE
             WHERE id = ? AND state = 'publishing'",
        )
        .bind(item)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn finish_publication(&self, item: Uuid) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE media_items SET publication = NULL WHERE id = ? AND state = 'imported'",
        )
        .bind(item)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn notification_result(
        &self,
        item: Uuid,
        error: Option<&str>,
    ) -> Result<(), DbError> {
        sqlx::query("UPDATE media_items SET notification_pending = ?, detail = ? WHERE id = ? AND state = 'imported'")
            .bind(error.is_some())
            .bind(error)
            .bind(item)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn cleanup_record(&self, id: Uuid, discarded: bool) -> Result<(), DbError> {
        sqlx::query("UPDATE jobs SET staged = FALSE, staging_discarded = ?, updated_at = unixepoch() WHERE id = ?")
            .bind(discarded)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn claim(&self, step: Step) -> Result<Option<Job>, DbError> {
        // An idle poll must not compete for SQLite's write lock. The UPDATE
        // still checks eligibility atomically if another caller claims first.
        let eligible: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM jobs WHERE step = ?
             AND state IN ('queued', 'waiting_for_space') AND available_at <= unixepoch())",
        )
        .bind(step)
        .fetch_one(&self.read_pool)
        .await?;
        if !eligible {
            return Ok(None);
        }
        Ok(sqlx::query_as(
            "UPDATE jobs SET state = ?, updated_at = unixepoch(), detail = NULL
             WHERE id = (SELECT id FROM jobs
                 WHERE step = ? AND state IN ('queued', 'waiting_for_space')
                 AND available_at <= unixepoch()
                 ORDER BY available_at, created_at, rowid LIMIT 1)
             RETURNING *",
        )
        .bind(step.active_state())
        .bind(step)
        .fetch_optional(&self.pool)
        .await?)
    }

    pub async fn info(
        &self,
        id: Uuid,
        filename: &str,
        download_size: u64,
        media_bytes: u64,
    ) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE jobs SET filename = ?, download_size = ?, media_bytes = ?, updated_at = unixepoch()
             WHERE id = ?",
        )
        .bind(filename)
        .bind(size(download_size)?)
        .bind(size(media_bytes)?)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn invalidate_info(&self, id: Uuid) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE jobs SET filename = NULL, download_size = NULL WHERE id = ? AND NOT staged",
        )
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn downloading(&self, id: Uuid) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE jobs SET state = 'downloading', downloaded_bytes = 0, staged = FALSE,
             download_started_at = unixepoch(), updated_at = unixepoch() WHERE id = ?",
        )
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn attempt(&self, id: Uuid) -> Result<i64, DbError> {
        Ok(sqlx::query_scalar(
            "UPDATE jobs SET download_attempts = download_attempts + 1 WHERE id = ? RETURNING download_attempts",
        )
        .bind(id)
        .fetch_one(&self.pool)
        .await?)
    }

    pub async fn download_complete(&self, id: Uuid) -> Result<(), DbError> {
        retry_busy("recording completed download", || async {
            sqlx::query(
                "UPDATE jobs SET staged = TRUE, downloaded_bytes = download_size, step = 'inspect',
             state = CASE WHEN cancel_requested THEN 'cancelled' ELSE 'queued' END,
             cancel_requested = FALSE, available_at = unixepoch(), updated_at = unixepoch()
             WHERE id = ?",
            )
            .bind(id)
            .execute(&self.pool)
            .await?;
            Ok(())
        })
        .await
    }

    pub async fn discover(
        &self,
        id: Uuid,
        items: &[DiscoveredItem<'_>],
        media_bytes: u64,
    ) -> Result<(), DbError> {
        // Acquire the write lock before reading to avoid a stale WAL snapshot
        // if another job updates the database before the first insert.
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let previous: Vec<(String, i64)> =
            sqlx::query_as("SELECT source_key, size FROM media_items WHERE job_id = ?")
                .bind(id)
                .fetch_all(&mut *transaction)
                .await?;
        if !previous.is_empty()
            && (previous.len() != items.len()
                || previous.iter().any(|(key, size)| {
                    !items.iter().any(|item| {
                        item.entry_path.unwrap_or(item.filename) == key
                            && u64::try_from(*size).ok() == Some(item.size)
                    })
                }))
        {
            return Err(DbError::SourceChanged);
        }
        for item in items {
            sqlx::query(
                "INSERT INTO media_items (id, job_id, source_key, filename, entry_path, size)
                 VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT(job_id, source_key) DO NOTHING",
            )
            .bind(Uuid::new_v4())
            .bind(id)
            .bind(item.entry_path.unwrap_or(item.filename))
            .bind(item.filename)
            .bind(item.entry_path)
            .bind(size(item.size)?)
            .execute(&mut *transaction)
            .await?;
        }
        sqlx::query(
            "UPDATE jobs SET media_bytes = ?, step = 'identify',
             state = CASE WHEN cancel_requested THEN 'cancelled' ELSE 'queued' END,
             cancel_requested = FALSE, available_at = unixepoch(), updated_at = unixepoch() WHERE id = ?",
        )
        .bind(size(media_bytes)?)
        .bind(id)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(())
    }

    pub async fn transition(
        &self,
        id: Uuid,
        step: Step,
        state: JobState,
        detail: Option<&str>,
        delay: Duration,
    ) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE jobs SET step = ?, state = CASE WHEN cancel_requested AND ? != 'completed'
                THEN 'cancelled' ELSE ? END,
             detail = CASE WHEN cancel_requested AND ? != 'completed' THEN 'Cancelled by administrator' ELSE ? END,
             cancel_requested = FALSE, available_at = unixepoch() + ?, updated_at = unixepoch()
             WHERE id = ?",
        )
        .bind(step)
        .bind(state)
        .bind(state)
        .bind(state)
        .bind(detail)
        .bind(i64::try_from(delay.as_secs()).unwrap_or(i64::MAX.saturating_div(2)))
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn cancel(&self, id: Uuid) -> Result<bool, DbError> {
        let result = sqlx::query(
            "UPDATE jobs SET
             cancel_requested = state IN ('resolving', 'downloading', 'inspecting', 'identifying', 'extracting', 'importing'),
             state = CASE WHEN state IN ('queued', 'waiting_for_space', 'waiting_for_password', 'needs_review')
                 THEN 'cancelled' ELSE state END,
             detail = CASE WHEN state IN ('queued', 'waiting_for_space', 'waiting_for_password', 'needs_review')
                 THEN 'Cancelled by administrator' ELSE detail END,
             updated_at = unixepoch() WHERE id = ? AND state NOT IN ('completed', 'failed', 'cancelled')",
        )
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() != 0)
    }

    pub async fn is_cancelled(&self, id: Uuid) -> Result<bool, DbError> {
        retry_busy("checking cancellation", || async {
            Ok(sqlx::query_scalar::<_, bool>(
                "SELECT cancel_requested OR state = 'cancelled' FROM jobs WHERE id = ?",
            )
            .bind(id)
            .fetch_one(&self.read_pool)
            .await?)
        })
        .await
    }

    pub async fn retry(&self, id: Uuid) -> Result<bool, DbError> {
        let result = sqlx::query(
            "UPDATE jobs SET state = 'queued', cancel_requested = FALSE, download_attempts = 0,
             detail = NULL, available_at = unixepoch(), updated_at = unixepoch()
             WHERE id = ? AND state IN ('failed', 'cancelled') AND NOT staging_discarded",
        )
        .bind(id)
        .execute(&self.pool)
        .await;
        match result {
            Ok(result) => Ok(result.rows_affected() != 0),
            Err(sqlx::Error::Database(error)) if error.is_unique_violation() => {
                Err(DbError::DuplicateLink)
            }
            Err(error) => Err(error.into()),
        }
    }

    pub async fn resume_password(&self, id: Uuid) -> Result<bool, DbError> {
        let result = sqlx::query(
            "UPDATE jobs SET state = 'queued', detail = NULL, available_at = unixepoch(), updated_at = unixepoch()
             WHERE id = ? AND state = 'waiting_for_password'",
        )
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() != 0)
    }

    pub async fn create_session(
        &self,
        login: &AdministratorLogin,
        lifetime: Duration,
    ) -> Result<Session, DbError> {
        self.purge_sessions().await?;
        Ok(sqlx::query_as(
            "INSERT INTO sessions (id, csrf, user_id, username, token, expires_at)
             VALUES (?, ?, ?, ?, ?, unixepoch() + ?) RETURNING *",
        )
        .bind(Uuid::new_v4())
        .bind(Uuid::new_v4())
        .bind(login.user.id)
        .bind(&login.user.name)
        .bind(login.token.as_str())
        .bind(i64::try_from(lifetime.as_secs()).unwrap_or(i64::MAX.saturating_div(2)))
        .fetch_one(&self.pool)
        .await?)
    }

    pub async fn session(&self, id: Uuid) -> Result<Option<Session>, DbError> {
        Ok(
            sqlx::query_as("SELECT * FROM sessions WHERE id = ? AND expires_at > unixepoch()")
                .bind(id)
                .fetch_optional(&self.read_pool)
                .await?,
        )
    }

    pub async fn revalidate_session(
        &self,
        id: Uuid,
        user: &Administrator,
    ) -> Result<bool, DbError> {
        let result = sqlx::query(
            "UPDATE sessions SET username = ?, validated_at = unixepoch()
             WHERE id = ? AND user_id = ? AND expires_at > unixepoch()",
        )
        .bind(&user.name)
        .bind(id)
        .bind(user.id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() != 0)
    }

    pub async fn delete_session(&self, id: Uuid) -> Result<(), DbError> {
        sqlx::query("DELETE FROM sessions WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn purge_sessions(&self) -> Result<(), DbError> {
        sqlx::query("DELETE FROM sessions WHERE expires_at <= unixepoch()")
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn history(&self, page: u32) -> Result<Vec<Job>, DbError> {
        Ok(sqlx::query_as(
            "SELECT * FROM jobs WHERE state IN ('completed', 'failed', 'cancelled')
             ORDER BY updated_at DESC, id LIMIT 50 OFFSET ?",
        )
        .bind(i64::from(page).saturating_mul(50))
        .fetch_all(&self.read_pool)
        .await?)
    }
}

async fn requeue_review(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    job: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE jobs SET state = 'queued', step = 'identify', available_at = unixepoch(), detail = NULL,
         updated_at = unixepoch() WHERE id = ? AND state = 'needs_review'",
    )
    .bind(job)
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

fn restrict_file(file: &fs::File) -> io::Result<()> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(io::Error::other("state file is not a private regular file"));
    }
    if metadata.mode() & 0o777 != 0o600 {
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn size(bytes: u64) -> Result<i64, DbError> {
    i64::try_from(bytes).map_err(|_| DbError::Size)
}

use std::{
    io,
    num::NonZeroU64,
    path::{Path, PathBuf},
    time::Duration,
};

use tokio::{
    fs,
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    sync::Mutex,
};
use uuid::Uuid;

use crate::storage::{Storage, StorageError, Volume};

pub const SOURCE: &str = "source.ready";
pub const PARTIAL_SOURCE: &str = "source.partial";
pub const BUFFER_SIZE: usize = 256 * 1024;
const CRC32: crc::Crc<u32> = crc::Crc::<u32>::new(&crc::CRC_32_ISO_HDLC);

#[derive(Debug, thiserror::Error)]
pub enum StageError {
    #[error("staging I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("staged file length differs from the expected {0} bytes")]
    Size(u64),
    #[error("extracted entry checksum differs from the archive listing")]
    Checksum,
}

pub fn job_dir(root: &Path, job: Uuid) -> PathBuf {
    root.join(job.to_string())
}

pub async fn ensure_job_dir(root: &Path, job: Uuid) -> Result<PathBuf, io::Error> {
    let path = job_dir(root, job);
    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700);
    match builder.create(&path).await {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error),
    }
    if !fs::symlink_metadata(&path).await?.is_dir() {
        return Err(io::Error::other("job staging path is not a directory"));
    }
    Ok(path)
}

pub async fn job_size(root: &Path, job: Uuid) -> Result<u64, io::Error> {
    let directory = job_dir(root, job);
    match fs::symlink_metadata(&directory).await {
        Ok(metadata) if metadata.is_dir() => (),
        Ok(_) => return Err(io::Error::other("job staging path is not a directory")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    }
    let mut entries = fs::read_dir(directory).await?;
    let mut size = 0u64;
    while let Some(entry) = entries.next_entry().await? {
        let metadata = entry.metadata().await?;
        if metadata.is_file() {
            size = size.saturating_add(metadata.len());
        }
    }
    Ok(size)
}

pub async fn is_complete(path: &Path, size: u64) -> Result<bool, io::Error> {
    match fs::symlink_metadata(path).await {
        Ok(metadata) => Ok(metadata.is_file() && metadata.len() == size),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

pub async fn remove_file(path: &Path) -> Result<(), io::Error> {
    match fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

pub async fn remove_job_dir(root: &Path, job: Uuid) -> Result<(), io::Error> {
    let directory = job_dir(root, job);
    match fs::symlink_metadata(&directory).await {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(directory).await,
        Ok(_) => Err(io::Error::other("job staging path is not a directory")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[derive(Debug)]
pub struct DownloadRateLimit {
    bytes_per_second: NonZeroU64,
    turn: Mutex<()>,
}

impl DownloadRateLimit {
    pub fn new(bytes_per_second: u64) -> Option<Self> {
        Some(Self {
            bytes_per_second: NonZeroU64::new(bytes_per_second)?,
            turn: Mutex::new(()),
        })
    }

    async fn wait(&self, bytes: u64) {
        // All download workers wait their turn before writing a bounded chunk.
        // Dropping a cancelled wait releases the turn immediately.
        let _turn = self.turn.lock().await;
        let nanos = bytes
            .saturating_mul(1_000_000_000)
            .div_ceil(self.bytes_per_second.get());
        tokio::time::sleep(Duration::from_nanos(nanos)).await;
    }
}

#[derive(Debug)]
pub struct WriteTarget<'a> {
    pub path: &'a Path,
    pub job: Uuid,
    pub volume: Volume,
    pub size: u64,
    pub expected_crc32: Option<u32>,
    pub storage: &'a Storage,
    pub rate_limit: Option<&'a DownloadRateLimit>,
}

impl WriteTarget<'_> {
    /// Write to a new partial file, synchronizing each chunk with the capacity ledger.
    /// The caller publishes this file only after the producer has also succeeded.
    pub async fn write_from(&self, reader: impl AsyncRead + Unpin) -> Result<(), StageError> {
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(self.path)
            .await?;
        self.write_into(file, reader).await
    }

    pub async fn write_into(
        &self,
        mut file: fs::File,
        mut reader: impl AsyncRead + Unpin,
    ) -> Result<(), StageError> {
        let mut buffer = vec![0; BUFFER_SIZE];
        let mut digest = self.expected_crc32.map(|_| CRC32.digest());
        let mut written = 0u64;
        loop {
            let count = reader.read(&mut buffer).await?;
            if count == 0 {
                break;
            }
            let count = u64::try_from(count).map_err(|_| StageError::Size(self.size))?;
            written = written
                .checked_add(count)
                .filter(|total| *total <= self.size)
                .ok_or(StageError::Size(self.size))?;
            if let Some(rate_limit) = self.rate_limit {
                rate_limit.wait(count).await;
            }
            self.storage.check_write(self.job, self.volume, count)?;
            let chunk = buffer
                .get(..usize::try_from(count).map_err(|_| StageError::Size(self.size))?)
                .ok_or(StageError::Size(self.size))?;
            file.write_all(chunk).await?;
            if let Some(digest) = &mut digest {
                digest.update(chunk);
            }
            // Tokio's file may buffer pending writes. Flush before adjusting the reservation.
            file.flush().await?;
            self.storage.written(self.job, self.volume, count)?;
        }
        if written != self.size {
            return Err(StageError::Size(self.size));
        }
        if let (Some(digest), Some(expected)) = (digest, self.expected_crc32)
            && digest.finalize() != expected
        {
            return Err(StageError::Checksum);
        }
        file.sync_all().await?;
        Ok(())
    }
}

pub fn sync_directory(path: &Path) -> Result<(), io::Error> {
    std::fs::File::open(path)?.sync_all()
}

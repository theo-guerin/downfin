use std::{
    collections::{BTreeMap, HashMap},
    io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Mutex,
};

use thiserror::Error;
use uuid::Uuid;

use crate::config::{Limits, Paths};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Volume {
    Downloads,
    Extraction,
    Movies,
    Series,
}

#[derive(Debug)]
struct Disk {
    path: PathBuf,
    label: String,
    floor: u64,
}

#[derive(Debug)]
struct Location {
    path: PathBuf,
    device: u64,
    mount: Option<u64>,
}

type Amounts = BTreeMap<u64, u64>;

#[derive(Debug, Default)]
struct Commitments {
    reservations: HashMap<Uuid, Amounts>,
    processing: HashMap<Uuid, Amounts>,
}

#[derive(Debug)]
pub struct Storage {
    volumes: BTreeMap<Volume, Location>,
    disks: BTreeMap<u64, Disk>,
    commitments: Mutex<Commitments>,
}

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("{disk} storage needs {required} bytes; {available} bytes available above its reserve")]
    Waiting {
        disk: String,
        required: u64,
        available: u64,
    },
    #[error("storage requirement exceeds supported byte range")]
    Overflow,
    #[error("could not measure storage capacity: {0}")]
    Io(#[from] io::Error),
    #[error("a write would exceed its storage reservation")]
    UnreservedWrite,
    #[error("storage reservation lock failed")]
    Poisoned,
    #[error("a configured storage filesystem has changed; restart after restoring its mount")]
    FilesystemChanged,
}

#[derive(Debug)]
pub struct StorageStatus {
    pub label: String,
    pub total: u64,
    pub free: u64,
    pub floor: u64,
    pub reserved: u64,
    pub usable: u64,
}

impl Storage {
    pub fn new(paths: &Paths, limits: &Limits) -> Result<Self, StorageError> {
        let mut volumes = BTreeMap::new();
        let mut disks = BTreeMap::<u64, Disk>::new();
        for (volume, path, label, floor) in [
            (
                Volume::Downloads,
                &paths.downloads,
                "Main downloads",
                limits.main_min_free,
            ),
            (
                Volume::Extraction,
                &paths.extraction,
                "Media extraction",
                limits.media_min_free,
            ),
            (
                Volume::Movies,
                &paths.movies,
                "Movies",
                limits.media_min_free,
            ),
            (
                Volume::Series,
                &paths.series,
                "Series",
                limits.media_min_free,
            ),
        ] {
            let device = std::fs::metadata(path)?.dev();
            volumes.insert(
                volume,
                Location {
                    path: path.clone(),
                    device,
                    mount: mount_id(path),
                },
            );
            disks
                .entry(device)
                .and_modify(|disk| {
                    disk.floor = disk.floor.max(floor);
                    disk.label.push_str(" / ");
                    disk.label.push_str(label);
                })
                .or_insert_with(|| Disk {
                    path: path.clone(),
                    label: label.to_owned(),
                    floor,
                });
        }
        Ok(Self {
            volumes,
            disks,
            commitments: Mutex::new(Commitments::default()),
        })
    }

    /// Atomically replace one job's remaining write commitments for all filesystems.
    pub fn reserve(&self, job: Uuid, requirements: &[(Volume, u64)]) -> Result<(), StorageError> {
        self.reserve_inner(job, requirements, false)
    }

    /// Give already downloaded work first access to capacity as it becomes free.
    pub fn reserve_processing(
        &self,
        job: Uuid,
        requirements: &[(Volume, u64)],
    ) -> Result<(), StorageError> {
        self.reserve_inner(job, requirements, true)
    }

    fn reserve_inner(
        &self,
        job: Uuid,
        requirements: &[(Volume, u64)],
        processing: bool,
    ) -> Result<(), StorageError> {
        let mut amounts = Amounts::new();
        for (volume, bytes) in requirements {
            let device = self.device(*volume)?;
            let amount = amounts.entry(device).or_default();
            *amount = amount.checked_add(*bytes).ok_or(StorageError::Overflow)?;
        }
        let mut commitments = self
            .commitments
            .lock()
            .map_err(|_| StorageError::Poisoned)?;
        let priority = if processing {
            Amounts::new()
        } else {
            self.processing_priority(&commitments, job)?
        };
        for (device, required) in &amounts {
            if *required == 0 {
                continue;
            }
            let disk = self.disk(*device)?;
            let (_, free) = capacity(&disk.path)?;
            let other = reserved(&commitments.reservations, *device, Some(job));
            let available = free
                .saturating_sub(disk.floor)
                .saturating_sub(other)
                .saturating_sub(priority.get(device).copied().unwrap_or_default());
            if *required > available {
                if processing {
                    // Replace a stale estimate with the actual outstanding demand.
                    // It is not a write reservation until it can be granted in full.
                    commitments.reservations.remove(&job);
                    commitments.processing.insert(job, amounts.clone());
                }
                return Err(StorageError::Waiting {
                    disk: disk.label.clone(),
                    required: *required,
                    available,
                });
            }
        }
        commitments.processing.remove(&job);
        commitments.reservations.insert(job, amounts);
        drop(commitments);
        Ok(())
    }

    fn processing_priority(
        &self,
        commitments: &Commitments,
        job: Uuid,
    ) -> Result<Amounts, StorageError> {
        let mut priority = Amounts::new();
        for (owner, requirements) in &commitments.processing {
            if *owner == job {
                continue;
            }
            // Jobs too large for the current physical free space cannot make
            // progress even without competing reservations. Let eligible jobs run.
            let mut feasible = true;
            for (device, required) in requirements {
                let disk = self.disk(*device)?;
                let (_, free) = capacity(&disk.path)?;
                if *required > free.saturating_sub(disk.floor) {
                    feasible = false;
                    break;
                }
            }
            if feasible {
                for (device, required) in requirements {
                    let amount = priority.entry(*device).or_default();
                    *amount = amount.saturating_add(*required);
                }
            }
        }
        Ok(priority)
    }

    /// Called before each bounded write. Check current availability in addition to
    /// the preflight reservation, since other processes may use the filesystem.
    pub fn check_write(&self, job: Uuid, volume: Volume, bytes: u64) -> Result<(), StorageError> {
        let device = self.device(volume)?;
        let commitments = self
            .commitments
            .lock()
            .map_err(|_| StorageError::Poisoned)?;
        let reservations = &commitments.reservations;
        let remaining = reservations
            .get(&job)
            .and_then(|amounts| amounts.get(&device))
            .copied()
            .unwrap_or_default();
        if bytes > remaining {
            return Err(StorageError::UnreservedWrite);
        }
        let disk = self.disk(device)?;
        let (_, free) = capacity(&disk.path)?;
        let available = free.saturating_sub(disk.floor);
        // Other workers may have written bytes that have not yet been deducted
        // from their reservation. Only the imminent chunk needs to fit alongside
        // the other jobs' remaining commitments.
        let other = reserved(reservations, device, Some(job));
        drop(commitments);
        let available = available.saturating_sub(other);
        if bytes > available {
            return Err(StorageError::Waiting {
                disk: disk.label.clone(),
                required: bytes,
                available,
            });
        }
        Ok(())
    }

    /// Deduct only the bytes already written to the filesystem, so actual
    /// free-space measurements and remaining reservations do not double count.
    pub fn written(&self, job: Uuid, volume: Volume, bytes: u64) -> Result<(), StorageError> {
        let device = self.device(volume)?;
        let mut commitments = self
            .commitments
            .lock()
            .map_err(|_| StorageError::Poisoned)?;
        let reservations = &mut commitments.reservations;
        let remaining = reservations
            .get_mut(&job)
            .and_then(|amounts| amounts.get_mut(&device))
            .ok_or(StorageError::UnreservedWrite)?;
        *remaining = remaining
            .checked_sub(bytes)
            .ok_or(StorageError::UnreservedWrite)?;
        drop(commitments);
        Ok(())
    }

    pub fn release(&self, job: Uuid) -> Result<(), StorageError> {
        let mut commitments = self
            .commitments
            .lock()
            .map_err(|_| StorageError::Poisoned)?;
        commitments.reservations.remove(&job);
        commitments.processing.remove(&job);
        drop(commitments);
        Ok(())
    }

    pub fn defer_processing(&self, job: Uuid) -> Result<(), StorageError> {
        let mut commitments = self
            .commitments
            .lock()
            .map_err(|_| StorageError::Poisoned)?;
        if let Some(amounts) = commitments.reservations.remove(&job) {
            commitments.processing.insert(job, amounts);
        }
        drop(commitments);
        Ok(())
    }

    /// Linux cannot rename across distinct mounts of the same device either.
    /// An unknown mount identity requires a verified copy.
    pub fn can_move(&self, first: Volume, second: Volume) -> bool {
        let (Some(first), Some(second)) = (self.volumes.get(&first), self.volumes.get(&second))
        else {
            return false;
        };
        first.device == second.device
            && first.mount.is_some()
            && first.mount == second.mount
            && mount_id(&first.path) == first.mount
            && mount_id(&second.path) == second.mount
    }

    pub fn snapshot(&self) -> Result<Vec<StorageStatus>, StorageError> {
        let commitments = self
            .commitments
            .lock()
            .map_err(|_| StorageError::Poisoned)?;
        let reservations = &commitments.reservations;
        let result = self
            .disks
            .iter()
            .map(|(device, disk)| {
                if std::fs::metadata(&disk.path)?.dev() != *device {
                    return Err(StorageError::FilesystemChanged);
                }
                let (total, free) = capacity(&disk.path)?;
                let reserved = reserved(reservations, *device, None);
                Ok(StorageStatus {
                    label: disk.label.clone(),
                    total,
                    free,
                    floor: disk.floor,
                    reserved,
                    usable: free.saturating_sub(disk.floor).saturating_sub(reserved),
                })
            })
            .collect();
        drop(commitments);
        result
    }

    fn device(&self, volume: Volume) -> Result<u64, StorageError> {
        let location = self
            .volumes
            .get(&volume)
            .ok_or(StorageError::UnreservedWrite)?;
        if std::fs::metadata(&location.path)?.dev() != location.device {
            return Err(StorageError::FilesystemChanged);
        }
        Ok(location.device)
    }

    fn disk(&self, device: u64) -> Result<&Disk, StorageError> {
        self.disks.get(&device).ok_or(StorageError::UnreservedWrite)
    }
}

fn mount_id(path: &Path) -> Option<u64> {
    use rustix::fs::{AtFlags, CWD, StatxFlags, statx};
    let stats = statx(CWD, path, AtFlags::empty(), StatxFlags::MNT_ID).ok()?;
    StatxFlags::from_bits_retain(stats.stx_mask)
        .contains(StatxFlags::MNT_ID)
        .then_some(stats.stx_mnt_id)
}

fn reserved(reservations: &HashMap<Uuid, Amounts>, device: u64, exclude: Option<Uuid>) -> u64 {
    reservations
        .iter()
        .filter(|(id, _)| Some(**id) != exclude)
        .filter_map(|(_, amounts)| amounts.get(&device).copied())
        .fold(0u64, u64::saturating_add)
}

fn capacity(path: &Path) -> Result<(u64, u64), StorageError> {
    let stats = rustix::fs::statvfs(path).map_err(io::Error::from)?;
    let total = stats
        .f_blocks
        .checked_mul(stats.f_frsize)
        .ok_or(StorageError::Overflow)?;
    let free = stats
        .f_bavail
        .checked_mul(stats.f_frsize)
        .ok_or(StorageError::Overflow)?;
    Ok((total, free))
}

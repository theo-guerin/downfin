use std::{
    collections::{HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    time::Duration,
};

use thiserror::Error;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command},
};

use crate::media::video_extension;

const MAX_LIST_BYTES: u64 = 8 * 1024 * 1024;
const MAX_DIAGNOSTIC_BYTES: u64 = 64 * 1024;
const MAX_ENTRIES: usize = 10_000;
pub(crate) const MAX_BATCH_NAMES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ArchiveFormat {
    Zip,
    SevenZip,
    Rar4,
    Rar5,
}

impl ArchiveFormat {
    const fn switch(self) -> &'static str {
        match self {
            Self::Zip => "-tzip",
            Self::SevenZip => "-t7z",
            Self::Rar4 => "-trar",
            Self::Rar5 => "-trar5",
        }
    }

    const fn listed_type(self) -> &'static str {
        match self {
            Self::Zip => "zip",
            Self::SevenZip => "7z",
            Self::Rar4 => "Rar",
            Self::Rar5 => "Rar5",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArchiveEntry {
    path: String,
    size: u64,
    crc32: Option<u32>,
    encrypted: bool,
    directory: bool,
}

impl ArchiveEntry {
    pub fn path(&self) -> &str {
        &self.path
    }

    pub const fn size(&self) -> u64 {
        self.size
    }

    pub const fn crc32(&self) -> Option<u32> {
        self.crc32
    }

    pub const fn encrypted(&self) -> bool {
        self.encrypted
    }

    pub const fn is_directory(&self) -> bool {
        self.directory
    }

    pub fn is_video(&self) -> bool {
        !self.directory && self.size > 0 && video_extension(&self.path).is_some()
    }
}

#[derive(Debug)]
pub struct Archive {
    path: PathBuf,
    format: ArchiveFormat,
    solid: bool,
    entries: Vec<ArchiveEntry>,
}

impl Archive {
    pub const fn format(&self) -> ArchiveFormat {
        self.format
    }

    pub const fn is_solid(&self) -> bool {
        self.solid
    }

    pub fn entries(&self) -> &[ArchiveEntry] {
        &self.entries
    }

    pub fn videos(&self) -> impl Iterator<Item = &ArchiveEntry> {
        self.entries.iter().filter(|entry| entry.is_video())
    }
}

#[derive(Debug, Error)]
pub enum ArchiveError {
    #[error("expected a standalone ZIP, RAR or 7z archive")]
    UnsupportedFormat,
    #[error("the archive path is not a regular file")]
    InvalidArchivePath,
    #[error("split archives are unsupported")]
    SplitArchive,
    #[error("the archive requires a password")]
    PasswordRequired,
    #[error("incorrect password or unreadable encrypted archive")]
    PasswordRejected,
    #[error("archive passwords must be a single line of at most 1024 bytes")]
    InvalidPassword,
    #[error("7-Zip failed (exit code {0:?}). The archive may be corrupt or unsupported.")]
    ToolFailed(Option<i32>),
    #[error("7-Zip exceeded the processing time limit")]
    TimedOut,
    #[error("7-Zip output or archive entry count exceeds the inspection limit")]
    InspectionLimit,
    #[error("7-Zip returned an invalid or ambiguous archive listing")]
    InvalidListing,
    #[error("archive contains an unsafe path, link or special file")]
    UnsafeEntry,
    #[error("archive contains duplicate entry paths")]
    DuplicateEntry,
    #[error("selected entry is not a regular file in this archive")]
    InvalidSelection,
    #[error("extracted size differs from the declared size of {0} bytes")]
    SizeMismatch(u64),
    #[error("archive I/O failed: {0}")]
    Io(#[from] io::Error),
}

#[derive(Clone, Debug)]
pub struct SevenZip {
    executable: PathBuf,
    scratch: Option<PathBuf>,
}

impl SevenZip {
    pub fn new(executable: impl Into<PathBuf>) -> Self {
        Self {
            executable: executable.into(),
            scratch: None,
        }
    }

    #[must_use]
    pub fn with_scratch(&self, path: PathBuf) -> Self {
        Self {
            executable: self.executable.clone(),
            scratch: Some(path),
        }
    }

    pub async fn inspect(
        &self,
        path: &Path,
        password: Option<&str>,
    ) -> Result<Archive, ArchiveError> {
        validate_password(password)?;
        let format = detect_format(path).await?;
        let mut command = self.command("l", format);
        command.args(["-slt", "--"]).arg(path);
        let (mut child, stdin, stdout, stderr) = spawn(command)?;
        let ((), stdout, stderr, status) = tokio::time::timeout(Duration::from_secs(60), async {
            tokio::try_join!(
                send_password(stdin, password),
                read_limited(stdout, MAX_LIST_BYTES),
                read_limited(stderr, MAX_DIAGNOSTIC_BYTES),
                async { Ok(child.wait().await?) },
            )
        })
        .await
        .map_err(|_| ArchiveError::TimedOut)??;
        check_exit(status, &stdout, &stderr, password)?;
        let listing = std::str::from_utf8(&stdout).map_err(|_| ArchiveError::InvalidListing)?;
        let (solid, entries) = parse_listing(listing, format)?;
        Ok(Archive {
            path: path.to_owned(),
            format,
            solid,
            entries,
        })
    }

    /// Streams a single selected regular file from 7-Zip into caller-owned staging.
    /// The caller must commit its staging file only after success.
    pub async fn extract_entry(
        &self,
        archive: &Archive,
        entry: &ArchiveEntry,
        password: Option<&str>,
        timeout: Duration,
        writer: &mut (impl AsyncWrite + Unpin),
    ) -> Result<(), ArchiveError> {
        self.extract_entries(archive, &[entry], password, timeout, writer)
            .await
    }

    /// Stream selected entries in archive order. A caller splitting the
    /// concatenated stream must independently verify each entry's checksum.
    pub async fn extract_entries(
        &self,
        archive: &Archive,
        entries: &[&ArchiveEntry],
        password: Option<&str>,
        timeout: Duration,
        writer: &mut (impl AsyncWrite + Unpin),
    ) -> Result<(), ArchiveError> {
        validate_password(password)?;
        if entries.is_empty()
            || entries
                .iter()
                .any(|entry| entry.is_directory() || !archive.entries.contains(entry))
        {
            return Err(ArchiveError::InvalidSelection);
        }
        let selection = entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect::<HashSet<_>>();
        if selection.len() != entries.len()
            || selection
                .iter()
                .map(|path| path.len().saturating_add(1))
                .fold(0usize, usize::saturating_add)
                > MAX_BATCH_NAMES
        {
            return Err(ArchiveError::InvalidSelection);
        }
        if entries.iter().any(|entry| entry.encrypted) && password.is_none() {
            return Err(ArchiveError::PasswordRequired);
        }
        let size = entries.iter().try_fold(0u64, |total, entry| {
            total
                .checked_add(entry.size)
                .ok_or(ArchiveError::InspectionLimit)
        })?;
        // Literal selection after -- prevents archive entry names from becoming switches
        // or listfile paths. The extractor writes bytes to stdout, never archive-owned paths.
        let mut command = self.command("x", archive.format);
        command
            .args(["-so", "-bso0", "-bsp0", "-bse2", "--"])
            .arg(&archive.path)
            .args(entries.iter().map(|entry| &entry.path));
        let (mut child, stdin, stdout, stderr) = spawn(command)?;
        let ((), written, stderr, status) = tokio::time::timeout(timeout, async {
            tokio::try_join!(
                send_password(stdin, password),
                copy_bounded(stdout, writer, size),
                read_limited(stderr, MAX_DIAGNOSTIC_BYTES),
                async { Ok(child.wait().await?) },
            )
        })
        .await
        .map_err(|_| ArchiveError::TimedOut)??;
        check_exit(status, &[], &stderr, password)?;
        if written != size {
            return Err(ArchiveError::SizeMismatch(size));
        }
        writer.flush().await?;
        Ok(())
    }

    fn command(&self, operation: &str, format: ArchiveFormat) -> Command {
        let mut command = Command::new(&self.executable);
        command
            .arg(operation)
            .args(["-bd", "-sccUTF-8", "-spd", "-ssc", format.switch()])
            .env_clear()
            .env(
                "PATH",
                std::env::var_os("PATH").unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into()),
            )
            .env("LC_ALL", "C.UTF-8")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(scratch) = &self.scratch {
            command.env("TMPDIR", scratch);
        }
        command
    }
}

async fn detect_format(path: &Path) -> Result<ArchiveFormat, ArchiveError> {
    if !tokio::fs::symlink_metadata(path).await?.is_file() {
        return Err(ArchiveError::InvalidArchivePath);
    }
    let mut file = tokio::fs::File::open(path).await?;
    let mut signature = [0; 8];
    match file.read_exact(&mut signature).await {
        Ok(_) => (),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
            return Err(ArchiveError::UnsupportedFormat);
        }
        Err(error) => return Err(error.into()),
    }
    if signature.starts_with(b"7z\xbc\xaf\x27\x1c") {
        Ok(ArchiveFormat::SevenZip)
    } else if signature == *b"Rar!\x1a\x07\x01\x00" {
        Ok(ArchiveFormat::Rar5)
    } else if signature.starts_with(b"Rar!\x1a\x07\x00") {
        Ok(ArchiveFormat::Rar4)
    } else if signature.starts_with(b"PK\x07\x08") {
        Err(ArchiveError::SplitArchive)
    } else if signature.starts_with(b"PK\x03\x04") || signature.starts_with(b"PK\x05\x06") {
        Ok(ArchiveFormat::Zip)
    } else {
        Err(ArchiveError::UnsupportedFormat)
    }
}

fn spawn(
    mut command: Command,
) -> Result<(Child, ChildStdin, ChildStdout, ChildStderr), ArchiveError> {
    let mut child = command.spawn()?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("missing 7-Zip stdin"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("missing 7-Zip stdout"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("missing 7-Zip stderr"))?;
    Ok((child, stdin, stdout, stderr))
}

fn validate_password(password: Option<&str>) -> Result<(), ArchiveError> {
    if password
        .is_some_and(|password| password.len() > 1024 || password.contains(['\n', '\r', '\0']))
    {
        return Err(ArchiveError::InvalidPassword);
    }
    Ok(())
}

async fn send_password(mut stdin: ChildStdin, password: Option<&str>) -> Result<(), ArchiveError> {
    if let Some(password) = password {
        let result = async {
            stdin.write_all(password.as_bytes()).await?;
            stdin.write_all(b"\n").await
        }
        .await;
        if let Err(error) = result
            && error.kind() != io::ErrorKind::BrokenPipe
        {
            return Err(error.into());
        }
    }
    // EOF makes a missing password prompt fail immediately.
    Ok(())
}

async fn read_limited(reader: impl AsyncRead + Unpin, limit: u64) -> Result<Vec<u8>, ArchiveError> {
    let mut bytes = Vec::new();
    let size = reader
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .await?;
    if u64::try_from(size).map_or(true, |size| size > limit) {
        return Err(ArchiveError::InspectionLimit);
    }
    Ok(bytes)
}

async fn copy_bounded(
    mut reader: impl AsyncRead + Unpin,
    writer: &mut (impl AsyncWrite + Unpin),
    size: u64,
) -> Result<u64, ArchiveError> {
    let written = tokio::io::copy(&mut (&mut reader).take(size), writer).await?;
    let mut extra = [0; 1];
    if reader.read(&mut extra).await? != 0 {
        return Err(ArchiveError::SizeMismatch(size));
    }
    Ok(written)
}

fn check_exit(
    status: ExitStatus,
    stdout: &[u8],
    stderr: &[u8],
    password: Option<&str>,
) -> Result<(), ArchiveError> {
    if status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    let stdout = String::from_utf8_lossy(stdout);
    let password_prompt = stdout.lines().any(|line| {
        matches!(
            line,
            "Enter password:" | "Enter password (will not be echoed):"
        )
    });
    if stderr.contains("wrong password") || (password.is_none() && password_prompt) {
        return Err(if password.is_none() {
            ArchiveError::PasswordRequired
        } else {
            ArchiveError::PasswordRejected
        });
    }
    Err(ArchiveError::ToolFailed(status.code()))
}

fn parse_listing(
    listing: &str,
    format: ArchiveFormat,
) -> Result<(bool, Vec<ArchiveEntry>), ArchiveError> {
    let (_, listing) = listing
        .split_once("\n--\n")
        .ok_or(ArchiveError::InvalidListing)?;
    let (header, entries) = listing
        .split_once("\n----------\n")
        .ok_or(ArchiveError::InvalidListing)?;
    if !header
        .lines()
        .any(|line| line.strip_prefix("Type = ") == Some(format.listed_type()))
    {
        return Err(ArchiveError::InvalidListing);
    }
    if header.lines().any(|line| {
        line == "Multivolume = +"
            || line
                .strip_prefix("Volumes = ")
                .is_some_and(|volumes| volumes != "1")
    }) {
        return Err(ArchiveError::SplitArchive);
    }
    let solid = header.lines().any(|line| line == "Solid = +");
    let mut paths = HashSet::new();
    let mut result = Vec::new();
    for block in entries
        .split("\n\n")
        .filter(|block| !block.trim().is_empty())
    {
        if result.len() >= MAX_ENTRIES {
            return Err(ArchiveError::InspectionLimit);
        }
        let entry = parse_entry(block)?;
        if !paths.insert(entry.path.clone()) {
            return Err(ArchiveError::DuplicateEntry);
        }
        result.push(entry);
    }
    Ok((solid, result))
}

fn parse_entry(block: &str) -> Result<ArchiveEntry, ArchiveError> {
    if !block.starts_with("Path = ") {
        return Err(ArchiveError::InvalidListing);
    }
    let mut fields = HashMap::new();
    for line in block.lines() {
        let (key, value) = line.split_once(" = ").ok_or(ArchiveError::InvalidListing)?;
        if fields.insert(key, value).is_some() {
            return Err(ArchiveError::InvalidListing);
        }
    }
    let path = fields
        .get("Path")
        .copied()
        .ok_or(ArchiveError::InvalidListing)?;
    let size = fields
        .get("Size")
        .and_then(|size| size.parse().ok())
        .ok_or(ArchiveError::InvalidListing)?;
    let crc32 = fields
        .get("CRC")
        .filter(|value| !value.is_empty())
        .map(|value| u32::from_str_radix(value, 16))
        .transpose()
        .map_err(|_| ArchiveError::InvalidListing)?;
    let attributes = fields
        .get("Attributes")
        .copied()
        .ok_or(ArchiveError::InvalidListing)?;
    let encrypted = match fields.get("Encrypted").copied() {
        Some("+") => true,
        Some("-") => false,
        _ => return Err(ArchiveError::InvalidListing),
    };
    if ["Split Before", "Split After"]
        .iter()
        .any(|key| fields.get(key).copied() == Some("+"))
    {
        return Err(ArchiveError::SplitArchive);
    }
    if ["Symbolic Link", "Hard Link", "Copy Link", "Reparse Point"]
        .iter()
        .any(|key| fields.get(key).is_some_and(|value| !value.is_empty()))
        || fields.get("Alternate Stream").copied() == Some("+")
    {
        return Err(ArchiveError::UnsafeEntry);
    }
    let directory = entry_is_directory(attributes, fields.get("Folder").copied())?;
    let path = if directory {
        path.strip_suffix('/').unwrap_or(path)
    } else {
        path
    };
    if !safe_entry_path(path) || (directory && size != 0) {
        return Err(ArchiveError::UnsafeEntry);
    }
    Ok(ArchiveEntry {
        path: path.to_owned(),
        size,
        crc32,
        encrypted,
        directory,
    })
}

fn entry_is_directory(attributes: &str, folder: Option<&str>) -> Result<bool, ArchiveError> {
    let unix_mode = attributes.split_ascii_whitespace().last().filter(|mode| {
        mode.len() == 10
            && mode
                .bytes()
                .skip(1)
                .all(|byte| matches!(byte, b'r' | b'w' | b'x' | b'-' | b's' | b'S' | b't' | b'T'))
    });
    let unix_type = unix_mode.and_then(|mode| mode.chars().next());
    let dos_attributes = attributes
        .split_ascii_whitespace()
        .find(|part| {
            part.bytes()
                .all(|byte| byte.is_ascii_uppercase() || byte == b'_')
        })
        .unwrap_or_default();
    if unix_type.is_some_and(|kind| !matches!(kind, '-' | 'd' | '0'))
        || dos_attributes.contains('L')
    {
        return Err(ArchiveError::UnsafeEntry);
    }
    // A ZIP created without Unix type bits may show a leading 0 for an ordinary file.
    let attributes_directory = unix_type == Some('d') || dos_attributes.contains('D');
    match folder {
        Some("+") if unix_type != Some('-') => Ok(true),
        Some("-") if !attributes_directory => Ok(false),
        None => Ok(attributes_directory),
        _ => Err(ArchiveError::InvalidListing),
    }
}

fn safe_entry_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 4096
        && !path.contains('\\')
        && !path.chars().any(char::is_control)
        && !matches!(path.as_bytes(), [b'a'..=b'z' | b'A'..=b'Z', b':', ..])
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_traversal_and_nonregular_entries() {
        for path in [
            "../video.mkv",
            "/video.mkv",
            "C:/video.mkv",
            "C:video.mkv",
            "nested/../video.mkv",
            "nested\\video.mkv",
        ] {
            let block = format!(
                "Path = {path}\nFolder = -\nSize = 10\nAttributes = -rw-r--r--\nEncrypted = -"
            );
            assert!(
                matches!(parse_entry(&block), Err(ArchiveError::UnsafeEntry)),
                "{path}"
            );
        }
        for attributes in ["lrwxrwxrwx", "prw-r--r--", "srw-r--r--", "brw-r--r--"] {
            let block = format!(
                "Path = video.mkv\nFolder = -\nSize = 10\nAttributes = {attributes}\nEncrypted = -"
            );
            assert!(
                matches!(parse_entry(&block), Err(ArchiveError::UnsafeEntry)),
                "{attributes}"
            );
        }
        let link = "Path = video.mkv\nFolder = -\nSize = 10\nAttributes = -rw-r--r--\nEncrypted = -\nHard Link = other.mkv";
        assert!(matches!(parse_entry(link), Err(ArchiveError::UnsafeEntry)));
    }

    #[test]
    fn rejects_duplicate_paths_and_split_archives() {
        let entry =
            "Path = video.mkv\nFolder = -\nSize = 10\nAttributes = -rw-r--r--\nEncrypted = -";
        let listing = format!("\n--\nType = zip\n\n----------\n{entry}\n\n{entry}\n");
        assert!(matches!(
            parse_listing(&listing, ArchiveFormat::Zip),
            Err(ArchiveError::DuplicateEntry)
        ));
        let listing =
            format!("\n--\nType = Rar5\nMultivolume = +\nVolumes = 2\n\n----------\n{entry}\n");
        assert!(matches!(
            parse_listing(&listing, ArchiveFormat::Rar5),
            Err(ArchiveError::SplitArchive)
        ));
    }

    #[tokio::test]
    async fn output_cannot_exceed_declared_entry_size() {
        let mut output = Vec::new();
        assert!(matches!(
            copy_bounded(&b"abcd"[..], &mut output, 3).await,
            Err(ArchiveError::SizeMismatch(3))
        ));
        assert_eq!(output, b"abc");
        output.clear();
        assert!(matches!(
            copy_bounded(&b"ab"[..], &mut output, 3).await,
            Ok(2)
        ));
        assert_eq!(output, b"ab");
    }
}

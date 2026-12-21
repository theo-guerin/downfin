#![allow(
    clippy::panic_in_result_fn,
    reason = "Test assertions intentionally fail the test, while Result propagates fixture and I/O errors."
)]

use std::{
    error::Error,
    ffi::OsString,
    fmt::Write,
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use downfin::archive::{Archive, ArchiveEntry, ArchiveError, ArchiveFormat, SevenZip};

const FIXTURE_PASSWORD: &str = "fixture-pass";
const TIMEOUT: Duration = Duration::from_secs(30);

fn executable() -> OsString {
    std::env::var_os("SEVEN_ZIP").unwrap_or_else(|| "7zz".into())
}

fn make_archive(
    dir: &Path,
    name: &str,
    switches: &[&str],
    paths: &[&str],
) -> Result<PathBuf, Box<dyn Error>> {
    let path = dir.join(name);
    let output = Command::new(executable())
        .current_dir(dir)
        .arg("a")
        .args(switches)
        .arg(&path)
        .args(paths)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "fixture creation failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(path)
}

async fn inspect_fixture(
    tool: &SevenZip,
    path: &Path,
    header_password: Option<&str>,
) -> Result<Archive, ArchiveError> {
    if header_password.is_some() {
        let missing = tool.inspect(path, None).await;
        assert!(
            matches!(missing, Err(ArchiveError::PasswordRequired)),
            "{path:?}: {missing:?}"
        );
        let wrong = tool.inspect(path, Some("wrong")).await;
        assert!(
            matches!(wrong, Err(ArchiveError::PasswordRejected)),
            "{path:?}: {wrong:?}"
        );
    }
    tool.inspect(path, header_password).await
}

async fn extract_fixture(
    tool: &SevenZip,
    archive: &Archive,
    entry: &ArchiveEntry,
    password: Option<&str>,
) -> Result<Vec<u8>, ArchiveError> {
    let mut output = Vec::new();
    if password.is_some() {
        let missing = tool
            .extract_entry(archive, entry, None, TIMEOUT, &mut output)
            .await;
        assert!(
            matches!(missing, Err(ArchiveError::PasswordRequired)),
            "{entry:?}: {missing:?}"
        );
        let wrong = tool
            .extract_entry(archive, entry, Some("wrong"), TIMEOUT, &mut output)
            .await;
        assert!(
            matches!(wrong, Err(ArchiveError::PasswordRejected)),
            "{entry:?}: {wrong:?}"
        );
        output.clear();
    }
    tool.extract_entry(archive, entry, password, TIMEOUT, &mut output)
        .await?;
    Ok(output)
}

#[tokio::test]
#[ignore = "requires the official 7-Zip executable (7zz or SEVEN_ZIP)"]
async fn zip_and_7z_inspection_and_passwords() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    fs::create_dir(dir.path().join("nested"))?;
    fs::write(dir.path().join("nested/episode?.MKV"), b"synthetic episode")?;
    fs::write(dir.path().join("nested/episode1.MKV"), b"different episode")?;
    fs::write(dir.path().join("nested/notes.txt"), b"not video")?;
    let tool = SevenZip::new(executable());

    for (name, switches, format, encrypted, encrypted_header) in [
        ("plain.zip", &[][..], ArchiveFormat::Zip, false, false),
        (
            "zipcrypto.zip",
            &["-pfixture-pass"][..],
            ArchiveFormat::Zip,
            true,
            false,
        ),
        (
            "aes.zip",
            &["-pfixture-pass", "-mem=AES256"][..],
            ArchiveFormat::Zip,
            true,
            false,
        ),
        ("plain.7z", &[][..], ArchiveFormat::SevenZip, false, false),
        (
            "encrypted.7z",
            &["-pfixture-pass"][..],
            ArchiveFormat::SevenZip,
            true,
            false,
        ),
        (
            "header.7z",
            &["-pfixture-pass", "-mhe=on"][..],
            ArchiveFormat::SevenZip,
            true,
            true,
        ),
    ] {
        let path = make_archive(dir.path(), name, switches, &["nested"])?;
        let archive =
            inspect_fixture(&tool, &path, encrypted_header.then_some(FIXTURE_PASSWORD)).await?;
        assert_eq!(archive.format(), format);
        if format == ArchiveFormat::SevenZip {
            assert!(archive.is_solid());
        }
        assert_eq!(archive.videos().count(), 2);
        let video = archive
            .videos()
            .find(|entry| entry.path() == "nested/episode?.MKV")
            .ok_or("missing video")?;
        assert_eq!(video.size(), 17);
        assert_eq!(video.encrypted(), encrypted);
        let output = extract_fixture(
            &tool,
            &archive,
            video,
            encrypted.then_some(FIXTURE_PASSWORD),
        )
        .await?;
        assert_eq!(output, b"synthetic episode", "{name}");
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires the official 7-Zip executable with RAR support"]
async fn rar4_and_rar5_inspection_and_passwords() -> Result<(), Box<dyn Error>> {
    let fixture_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rar");
    let tool = SevenZip::new(executable());
    let mut expected_rar5 = String::new();
    for number in 0..512 {
        writeln!(expected_rar5, "{number:03}")?;
    }
    let expected_rar5 = expected_rar5.into_bytes();
    for (name, format, encrypted, encrypted_header, entry_path, expected) in [
        (
            "rar3-comment-plain.rar",
            ArchiveFormat::Rar4,
            false,
            false,
            "file1.txt",
            &[][..],
        ),
        (
            "rar3-comment-psw.rar",
            ArchiveFormat::Rar4,
            true,
            false,
            "file1.txt",
            &[][..],
        ),
        (
            "rar3-comment-hpsw.rar",
            ArchiveFormat::Rar4,
            true,
            true,
            "file1.txt",
            &[][..],
        ),
        (
            "rar5-crc.rar",
            ArchiveFormat::Rar5,
            false,
            false,
            "stest1.txt",
            expected_rar5.as_slice(),
        ),
        (
            "rar5-psw.rar",
            ArchiveFormat::Rar5,
            true,
            false,
            "stest1.txt",
            expected_rar5.as_slice(),
        ),
        (
            "rar5-hpsw.rar",
            ArchiveFormat::Rar5,
            true,
            true,
            "stest1.txt",
            expected_rar5.as_slice(),
        ),
        (
            "rar5-subdirs.rar",
            ArchiveFormat::Rar5,
            false,
            false,
            "sub/dir2/file2.txt",
            &b"file2\n"[..],
        ),
    ] {
        let path = fixture_dir.join(name);
        let archive = inspect_fixture(&tool, &path, encrypted_header.then_some("password")).await?;
        assert_eq!(archive.format(), format);
        let entry = archive
            .entries()
            .iter()
            .find(|entry| entry.path() == entry_path)
            .ok_or("missing RAR fixture entry")?;
        assert_eq!(entry.encrypted(), encrypted);
        assert_eq!(entry.size(), u64::try_from(expected.len())?);
        let output =
            extract_fixture(&tool, &archive, entry, encrypted.then_some("password")).await?;
        assert_eq!(output, expected, "{name}");
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires the official 7-Zip executable (7zz or SEVEN_ZIP)"]
async fn rejects_unsafe_and_corrupt_archives() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    fs::write(dir.path().join("episode.mkv"), b"synthetic media")?;
    let tool = SevenZip::new(executable());

    let absolute = dir.path().join("episode.mkv");
    let path = make_archive(
        dir.path(),
        "absolute.zip",
        &["-spf"],
        &[absolute.to_str().ok_or("invalid fixture path")?],
    )?;
    assert!(matches!(
        tool.inspect(&path, None).await,
        Err(ArchiveError::UnsafeEntry)
    ));

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("episode.mkv", dir.path().join("symlink.mkv"))?;
        let path = make_archive(dir.path(), "links.7z", &["-snl"], &["symlink.mkv"])?;
        assert!(matches!(
            tool.inspect(&path, None).await,
            Err(ArchiveError::UnsafeEntry)
        ));
    }

    let corrupt = dir.path().join("corrupt.zip");
    fs::write(&corrupt, b"PK\x03\x04bad archive")?;
    assert!(matches!(
        tool.inspect(&corrupt, None).await,
        Err(ArchiveError::ToolFailed(_))
    ));
    assert!(matches!(
        tool.inspect(&dir.path().join("episode.mkv"), None).await,
        Err(ArchiveError::UnsupportedFormat)
    ));

    // Break the stored payload while leaving the ZIP directory and sizes intact.
    let path = make_archive(dir.path(), "invalid-crc.zip", &["-mx=0"], &["episode.mkv"])?;
    let mut bytes = fs::read(&path)?;
    let offset = bytes
        .windows(b"synthetic media".len())
        .position(|window| window == b"synthetic media")
        .ok_or("missing stored ZIP payload")?;
    let first = bytes.get_mut(offset).ok_or("missing payload byte")?;
    *first = b'X';
    fs::write(&path, bytes)?;
    let archive = tool.inspect(&path, None).await?;
    let entry = archive.videos().next().ok_or("missing corrupt video")?;
    let mut output = Vec::new();
    assert!(matches!(
        tool.extract_entry(&archive, entry, None, TIMEOUT, &mut output)
            .await,
        Err(ArchiveError::ToolFailed(_))
    ));
    Ok(())
}

#[tokio::test]
#[ignore = "requires the official 7-Zip executable (7zz or SEVEN_ZIP)"]
async fn solid_archive_batch_preserves_entry_order_and_checksums() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    fs::create_dir(dir.path().join("nested"))?;
    fs::write(dir.path().join("z-last.mkv"), b"last video bytes")?;
    fs::write(dir.path().join("nested/a-first.mkv"), b"first")?;
    fs::write(dir.path().join("nested/notes.txt"), b"not selected")?;
    let path = make_archive(
        dir.path(),
        "solid.7z",
        &["-ms=on", "-pfixture-pass", "-mhe=on"],
        &["z-last.mkv", "nested"],
    )?;
    let tool = SevenZip::new(executable());
    let archive = tool.inspect(&path, Some(FIXTURE_PASSWORD)).await?;
    assert!(archive.is_solid());
    let entries = archive.videos().collect::<Vec<_>>();
    assert_eq!(entries.len(), 2);
    let mut expected = Vec::new();
    let crc = crc::Crc::<u32>::new(&crc::CRC_32_ISO_HDLC);
    for entry in &entries {
        let content = fs::read(dir.path().join(entry.path()))?;
        assert_eq!(entry.crc32(), Some(crc.checksum(&content)));
        expected.extend(content);
    }
    let mut output = Vec::new();
    tool.extract_entries(
        &archive,
        &entries,
        Some(FIXTURE_PASSWORD),
        TIMEOUT,
        &mut output,
    )
    .await?;
    assert_eq!(output, expected);
    Ok(())
}

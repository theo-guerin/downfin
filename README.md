# Downfin

Downfin is a self-hosted application for importing authorized 1fichier movie and series downloads into Jellyfin. It uses a configured premium account and the existing Jellyfin administrator accounts.

The project requirements, development status and outstanding verification are in [PLAN.md](PLAN.md).

## Deploy on a Raspberry Pi

The Compose deployment is independent of Jellyfin. It defaults to UID/GID 1000, uses the same media mount as Jellyfin, keeps downloads on the main filesystem and extracts archives on the media HDD.

1. Copy the example configuration.

   ```sh
   cp .env.example .env
   chmod 600 .env
   ```

2. Edit `.env` with the instance's premium 1fichier API key, a Jellyfin API key created for Downfin, and the Jellyfin API base URL. The example uses Docker's host-gateway address. If Jellyfin cannot be reached there, use the Raspberry Pi's LAN IP and Jellyfin's published port.

   Set `DOWNFIN_BIND_ADDRESS` to an appropriate LAN or VPN address. The default allows access from the host only. Enable `SECURE_COOKIES=true` when browsers connect over HTTPS through a reverse proxy.

3. Create the persistent directories on the appropriate filesystems. For the default UID/GID and paths, from the Compose project directory:

   ```sh
   mkdir -p data staging
   sudo install -d -o 1000 -g 1000 -m 0750 /mnt/media/downloads
   ```

   Ensure the configured container account can write to `data`, `staging`, `/mnt/media/downloads`, `/mnt/media/movies` and `/mnt/media/series`. Keep `data` and `staging` on the main filesystem. The three media directories should be on the HDD. The single media bind mount allows completed extracted files to be published without copying them again. Check available capacity with `df -h data staging /mnt/media/downloads /mnt/media/movies /mnt/media/series`.

4. Build and start Downfin.

   ```sh
   docker compose build --pull
   docker compose up -d
   docker compose logs -f downfin
   ```

   The Dockerfile selects the correct official 7-Zip binary and checks its SHA-256. It supports Linux ARM64 and AMD64. To build for ARM64 using a local Buildx builder that supports the target:

   ```sh
   docker buildx build --platform linux/arm64 --load -t downfin:local .
   ```

5. Open Downfin at the configured address and port, then sign in using a Jellyfin administrator username and password. Paste the 1fichier file links into Downloads. Jobs continue after the browser is closed.

The database and application state in `data` contain private session information. Keep that directory and the environment file protected. Each instance should have dedicated state and staging directories.

## Configuration

The Compose example exposes these settings. The application rejects a main-filesystem reserve below 10 GB.

| Variable | Default |
| --- | --- |
| `JELLYFIN_API_BASE_URL` | Required reachable Jellyfin URL |
| `JELLYFIN_API_KEY` | Required server credential |
| `FICHIER_API_KEY` | Required premium server credential |
| `DOWNFIN_BIND_ADDRESS` / `DOWNFIN_PORT` | `127.0.0.1` / `8080` |
| `SECURE_COOKIES` | `false` for direct HTTP |
| `DOWNFIN_UID` / `DOWNFIN_GID` | `1000` / `1000` |
| `DOWNFIN_DATA_DIR` / `DOWNFIN_DOWNLOADS_DIR` | `./data` / `./staging` |
| `MEDIA_DIR` | `/mnt/media` |
| `MAX_CONCURRENT_DOWNLOADS` | `3` |
| `MAX_DOWNLOAD_BYTES_PER_SECOND` | `10000000` (10 MB/s shared by all downloads, `0` disables the cap) |
| `MAIN_MIN_FREE_SPACE_BYTES` | `10000000000` (10 GB) |
| `MEDIA_MIN_FREE_SPACE_BYTES` | `20000000000` (20 GB) |
| `ARCHIVE_EXPANSION_MARGIN_PERCENT` | `10` |
| `DOWNLOAD_ATTEMPTS` | `4` |
| `EXTRACTION_TIMEOUT_SECONDS` | `10800` (3 hours) |
| `DOWNFIN_CPU_LIMIT` | `2.0` (CPU core equivalents) |
| `DOWNFIN_CPU_SHARES` | `512` (lower CPU scheduling priority under contention) |
| `DOWNFIN_MEMORY_LIMIT` | `1g` (container memory) |
| `DOWNFIN_MEMORY_SWAP_LIMIT` | `0` (Docker's default swap allowance) |
| `METADATA_LANGUAGE` | `en` |

For running the binary outside Docker, the paths are configured directly with `DATA_DIR`, `DOWNLOADS_DIR`, `EXTRACTION_DIR`, `MOVIES_DIR` and `SERIES_DIR`. The process also accepts `LISTEN_ADDRESS` and the path to the extractor via `SEVEN_ZIP` (defaults to `7zz` on PATH).

### Sharing the Raspberry Pi with other services

The CPU quota caps Downfin and its archive extractor at the equivalent of two cores in total. The lower CPU share gives other services scheduling priority when they compete for CPU. Tune these limits with `docker stats` during a download and archive extraction. The 1 GiB memory limit leaves room for other services on a 4 GB Raspberry Pi and also covers the extractor. Increase it if an archive needs additional memory and the other services can accommodate it. If swap activity on the system disk affects other services, set `DOWNFIN_MEMORY_SWAP_LIMIT` equal to `DOWNFIN_MEMORY_LIMIT` to disable container swap. Archives with memory requirements exceeding the limit may then fail to extract. [Docker resource controls](https://docs.docker.com/engine/containers/resource_constraints/)

If Docker reports `0B / 0B` memory for all containers, check whether `memory` appears in `/sys/fs/cgroup/cgroup.controllers` on the Pi and whether `docker info` reports missing memory limit support. On recent Raspberry Pi OS kernels, the memory controller is disabled by default and can be enabled by adding `cgroup_enable=memory` to the existing single line in `/boot/firmware/cmdline.txt`, then rebooting and checking the controller again. Back up `cmdline.txt` before editing the boot configuration. [Raspberry Pi kernel maintainers' explanation](https://github.com/raspberrypi/linux/issues/6980) · [Raspberry Pi boot configuration documentation](https://www.raspberrypi.com/documentation/computers/configuration.html#access-and-edit-cmdline-txt)

Downfin limits the combined staging write rate of all active downloads to 10 MB/s by default. This also paces network transfers through the bounded streaming buffer. If the Pi is still slow, reduce `MAX_DOWNLOAD_BYTES_PER_SECOND` to `5000000` (5 MB/s) or `2000000` (2 MB/s). Set `MAX_CONCURRENT_DOWNLOADS=1` to avoid simultaneous transfers competing for storage resources. Docker Compose also supports device-specific read and write throughput caps through `blkio_config`. For example, on a host where `/dev/mmcblk0` is the staging disk, a `compose.override.yaml` could contain:

```yaml
services:
  downfin:
    blkio_config:
      device_write_bps:
        - path: /dev/mmcblk0
          rate: "10mb"
```

Check `lsblk -o NAME,TYPE,SIZE,FSTYPE,MOUNTPOINTS` to identify the actual device and choose a rate appropriate to the disk's measured capacity. Verify enforcement on the host. Support for buffered writes depends on the cgroup and filesystem configuration. [Compose block I/O settings](https://docs.docker.com/reference/compose-file/container-spec/#blkio_config) · [Linux cgroup I/O writeback](https://docs.kernel.org/admin-guide/cgroup-v2.html#writeback)

## Local verification

All automated tests use fake credentials, local HTTP mock servers and temporary staging/library directories. The archive integration tests require the official full `7zz` executable.

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
SEVEN_ZIP=/path/to/7zz cargo test --locked -- --include-ignored
cargo audit
```

### Interactive browser demo

Run the application with its local Jellyfin and 1fichier mocks and generated media fixtures.

```sh
DOWNFIN_BROWSER_DEMO=1 SEVEN_ZIP=/path/to/7zz cargo test --locked --lib app_tests::run_browser_demo -- --ignored --exact --nocapture
```

Open the printed loopback URL. Set `DOWNFIN_BROWSER_DEMO_PORT=8080` to request a specific available port. Sign in as `admin` or `other` with password `fake-password`. The demo starts with a completed import, a duplicate, an ambiguous movie match, an encrypted season (password `fixture-key`), a storage-waiting job and a failed archive in history.

Paste these synthetic links into the Downloads form to try more jobs.

| Link | Scenario |
| --- | --- |
| `https://1fichier.com/?video202` | Successful direct import |
| `https://1fichier.com/?retry101` | Transient provider failure and automatic retry |
| `https://1fichier.com/?slow101` through `https://1fichier.com/?slow104` | Slow transfers, live progress, cancellation and three-slot concurrency |

The demo serves temporary libraries, uses fake credentials throughout and requires no genuine Jellyfin or 1fichier access. Press Ctrl+C to stop the demo and release its temporary directories.

## Verification on the Raspberry Pi

Run these checks using your own configured services and a test link you are authorized to download.

- Confirm Downfin starts, its storage indicators correspond to the mounted filesystems and Jellyfin administrator login succeeds. Check that an ordinary Jellyfin account is denied.
- Submit a small direct video. Verify the file's destination and that Jellyfin indexes it. Check the original staging files are removed after the import.
- Submit a small ZIP, RAR or 7z archive. Verify extraction in `/media/downloads` and correct movie/episode names. Check an encrypted archive's password flow if available.
- Try a duplicate with a disposable test media file. Check the skip or confirmed replacement outcome and the expected existing file.
- Restart Downfin during an eligible test job. Verify the persisted queue, clean transfer restart or staged-download reuse, and the completed result.
- Check network reachability from the intended LAN/VPN, correct file ownership, sufficient main-disk free space, and the media drive's free-space reserve.

Report any deployment or live API issues with the corresponding stage and sanitized diagnostic. The development suite cannot confirm the behavior of your specific Jellyfin release, 1fichier account or Raspberry Pi filesystem.

## Third-party components

The image contains the official [7-Zip 26.06 release](https://github.com/ip7z/7zip/releases/tag/26.06). The binary's licensing information is installed in `/usr/share/doc/downfin/7zip/License.txt`; the release includes the corresponding source archive. HTMX 2.0.11 is distributed under the 0BSD license in [static/htmx-LICENSE.txt](static/htmx-LICENSE.txt).

# Downfin project plan

Status: First release implementation, SQLite recovery and aggregate download throttling verified locally; Raspberry Pi responsiveness pending retest

Last updated: 2026-12-22

This document records the application's requirements, design decisions, implementation plan, and current progress. Keep it up to date as the project develops. The requirements reflect the discussions so far and the decisions still open are identified below.

## 1. Purpose

Downfin is a self-hosted web application that imports movies and series from authorized 1fichier file links into a Jellyfin media library, using the instance's configured premium account. Submitted links may refer to the user's own uploaded files or accessible files shared by friends and other accounts.

The application should remove the manual steps of downloading large files, extracting archives, identifying the media, renaming it, and placing it in the appropriate directory. A user should be able to submit a link, leave the page, and return later to see the result or resolve any issue that requires their input.

### Target environment

- Raspberry Pi 5 with 4 GB of RAM running Docker, with Downfin in its own Compose deployment alongside Jellyfin and the other existing services.
- The user performs the actual Raspberry Pi deployment and on-device verification themselves. All development and agent-run testing takes place locally using fake values and disposable test fixtures or services.
- Access over the user's home network or VPN.
- All Jellyfin administrator accounts can view and manage all jobs.
- The 1 TB media drive is mounted at `/mnt/media` on the host and shared with containers at `/media`. The existing library roots are `/media/movies` and `/media/series`.
- At planning time the main system filesystem had approximately 40 GB free and the media HDD had approximately 126 GB free. The faster main filesystem is used for source downloads, with at least 10 GB kept free. Archive extraction outputs use `/media/downloads` on the media HDD. The user manually removes shows after watching them, so available media storage changes over time.
- Jellyfin publishes TCP port `8096` and runs as UID/GID `1000:1000`. Typical input sizes are 1–10 GB per movie and 10–20 GB per season.
- Media titles and episode names use English metadata.

## 2. First release scope

| Feature | Expected behavior |
| --- | --- |
| Downloads | Accept accessible 1fichier file links, including links hosted by other accounts, and download concurrently using the instance's configured premium API key. Retry unsuccessful transfers from the beginning. |
| Direct videos | Import video files linked through 1fichier. |
| Archives | Import videos from single-file ZIP, RAR, and 7z archives, including videos in nested directories. |
| Encrypted archives | Ask the user for an archive password when required and resume processing after it is provided. |
| Identification | Parse each video filename, search Jellyfin for matching movies or series, and automatically import confident matches. |
| Manual review | Show suggested matches and allow the user to search again, enter metadata manually, or correct the proposed filename. |
| Organization | Import files using the agreed Jellyfin library naming conventions. |
| Authentication | Require standard Jellyfin administrator login. |
| Job management | Provide a shared administrator dashboard with ongoing downloads, live progress, queued and waiting jobs, retry, cancellation, storage usage, and import history. |
| Storage management | Download to the faster main filesystem, preserve at least 10 GB free there, extract archives into staging on the media HDD, reserve final library capacity, defer jobs automatically when capacity is unavailable, and retain failed downloads until explicitly discarded or retried. |
| Duplicate media | Ask the administrator whether to skip or replace each conflicting movie or episode. |

The initial design supports pasting multiple links, several concurrent downloads, and exactly one archive extraction at a time. The user does not require download pause or resume controls, HTTP range-based transfer resumption, split archives, multi-episode videos, absolute episode numbering, or archives mixing movies and series. External subtitles are unnecessary for this collection because they are embedded in the videos. Media files are preserved as supplied, including their container format, audio tracks, and embedded subtitles.

Browsing the contents of the 1fichier account, expanding support to other download providers, and managing existing media are potential later features.

## 3. Technology stack

| Component | Choice | Purpose |
| --- | --- | --- |
| Language | Rust | Application and background processing logic. |
| Web server | Axum | HTTP routes, middleware, form handling, and responses. |
| Runtime | Tokio | Asynchronous network I/O and coordination of background jobs. |
| HTTP client | Reqwest | 1fichier and Jellyfin API requests and streaming downloads. |
| Database | SQLite with SQLx | Persistent job state, import history, metadata decisions, and sessions. |
| Frontend | Askama, HTMX, and CSS | Server-rendered pages, forms, and dynamic progress updates. |
| Authentication | Jellyfin API with server-side SQLite sessions | Use existing Jellyfin administrator accounts. |
| Filename parsing | `parse-torrent-title` with supplemental rules | Extract search hints from release-style filenames and detect cases that require review. |
| Archive extraction | 7-Zip (`7zz`) | Inspect and extract supported archives, including encrypted archives. |
| Logging | `tracing` and `tracing-subscriber` | Structured service logs and job diagnostics. |
| Deployment | Docker Compose | Separate ARM64 deployment with a configurable Jellyfin API base URL, following Upfin. |

Rust is the user's preferred language. Filename validation confirmed `parse-torrent-title` 2.0.15 as the initial parser. Downfin supplements it with edition and alternate-title hints and conservative checks for ambiguous numbering. GuessIt remains a potential fallback if future files expose significant gaps.

Relevant references: [Axum](https://docs.rs/axum/latest/axum/), [Askama](https://docs.rs/askama/latest/askama/), [SQLx](https://docs.rs/sqlx/latest/sqlx/), [Rust filename parser](https://docs.rs/parse-torrent-title/latest/parse_torrent_title/), [GuessIt](https://guessit-io.github.io/guessit/api/), [7-Zip for Linux](https://www.7-zip.org/download.html).

### Rust coding standards

Write idiomatic Rust with an emphasis on simplicity and readability. Prefer clear ownership, typed errors, and straightforward control flow. Reuse the standard library and existing project logic wherever appropriate. Add abstractions or dependencies when they solve a concrete requirement, and avoid speculative features and unnecessary layers.

When initializing `Cargo.toml`, include the user's exact build profile and lint configuration below.

```toml
[profile.dev]
debug = "line-tables-only"

[profile.dev.package."*"]
debug = false

[profile.debug]
inherits = "dev"
debug = true

[profile.debug.package."*"]
debug = true

[lints.rust]
deprecated = "warn"
missing_debug_implementations = "warn"
unsafe_code = "warn"

[lints.clippy]
cargo = { level = "warn", priority = -1 }
cargo_common_metadata = "allow"
multiple_crate_versions = "allow"

nursery = { level = "warn", priority = -1 }

pedantic = { level = "warn", priority = -1 }
missing_errors_doc = "allow"
must_use_candidate = "allow"

arithmetic_side_effects = "warn"
dbg_macro = "warn"
indexing_slicing = "warn"
let_underscore_must_use = "warn"
panic = "warn"
panic_in_result_fn = "warn"
string_slice = "warn"
todo = "warn"
undocumented_unsafe_blocks = "warn"
unimplemented = "warn"
unreachable = "warn"
unused_result_ok = "warn"
unwrap_used = "warn"
```

Address lint warnings through idiomatic code when practical. Allow exceptions only for a substantive, case-specific reason, such as a false positive, a documented invariant that makes the code safe, or a genuine correctness or readability trade-off. Convenience, saving implementation effort, and merely removing a warning are insufficient reasons. Give every exception a concrete `reason` explaining why the lint is inappropriate for that case, and scope the exception appropriately. A crate-level `#![allow(..., reason = "...")]` is permitted when the rationale applies at crate level. [Rust lint reasons](https://doc.rust-lang.org/reference/attributes/diagnostics.html#lint-reasons)

#### Dependency security

- Evaluate the necessity, upstream provenance, maintenance status, and known security advisories of every dependency before adding or updating it. Use a maintained version suitable for the application, including for proposed dependencies listed in this plan.
- Audit direct and transitive resolved Rust dependencies with `cargo audit` against the RustSec advisory database whenever the lockfile changes and during release verification. Include the upstream advisories for external components such as 7-Zip and the container base image in the security review.
- Investigate relevant advisories and select a patched or otherwise appropriate alternative. Record material audit limitations or outstanding risks rather than treating an unavailable check or the absence of known advisories as a guarantee of security.

The [RustSec Advisory Database](https://rustsec.org/) provides the vulnerability data used by `cargo audit`.

The initial dependency review on 2026-12-21 covered the upstream projects and RustSec advisories for the parser, regex, Reqwest, Serde, `serde_json`, `thiserror`, Tokio, `url`, UUID, and the Axum and tempfile test dependencies. Selected patched versions of `serde_json`, `url`, and Tokio. The parser depends on `chrono` 0.4.46 with default features disabled for date parsing. RustSec flags it as unmaintained, with no patched version available. The final review confirmed the upstream parser still uses this date transformer. Retain the evaluated parser for the first release because its bounded filename parsing passes the supplied corpus and date-based episodes go to review. Monitor the upstream migration and the advisory. [Serde JSON advisory](https://rustsec.org/advisories/RUSTSEC-2026-0650.html), [URL advisory](https://rustsec.org/advisories/RUSTSEC-2026-0592.html), [Tokio advisory](https://rustsec.org/advisories/RUSTSEC-2026-0384.html), [Chrono advisory](https://rustsec.org/advisories/RUSTSEC-2026-0543.html), [parser upstream](https://github.com/TheBeastLT/parse-torrent-title).

The official 7-Zip 26.06 release was reviewed against published security advisories and used for local archive validation. Both the tested AMD64 and packaged ARM64 binaries come from upstream release archives with verified SHA-256 hashes. The full official `7zz` build provides the RAR decoders required for deployment. [Upstream release](https://github.com/ip7z/7zip/releases/tag/26.06), [7-Zip security advisory](https://securitylab.github.com/advisories/GHSL-2026-115_GHSL-2026-122_7-zip/).

The application foundation uses Axum 0.8.9, Askama 0.16.1, SQLx 0.9.1 with the bundled SQLite driver, `rustix` 1.1.6 for filesystem statistics and safe Linux file operations, `tracing` 0.1.44, `tracing-subscriber` 0.3.23 and `crc` 3.4.0 for solid-archive entry checks. The upstream releases and RustSec advisories were reviewed before inclusion. These versions address the SQLx protocol, SQLite WAL, rustix xattr and tracing advisories. The final online `cargo audit` 0.23.0 on 2026-12-21 scanned 256 locked packages against 1,673 advisories and checked the crates.io index. It reported zero known RustSec vulnerabilities and the existing parser-related `chrono` maintenance warning. [SQLx advisory](https://rustsec.org/advisories/RUSTSEC-2024-0363.html), [SQLite advisory](https://rustsec.org/advisories/RUSTSEC-2026-0459.html), [rustix advisory](https://rustsec.org/advisories/RUSTSEC-2026-0486.html), [tracing-subscriber advisory](https://rustsec.org/advisories/RUSTSEC-2025-0055.html), [Askama releases](https://github.com/askama-rs/askama/releases), [CRC upstream](https://github.com/mrhooray/crc-rs).

The browser demo uses `tokio-stream` 0.1.19 as a direct dev dependency for throttled mock transfers. It was already locked through SQLx. The upstream Tokio project and RustSec advisories were reviewed. Reauditing the 256-package lockfile against the same freshly fetched advisory database and crates.io index found zero known RustSec vulnerabilities and the existing `chrono` maintenance warning. [Tokio security advisories](https://github.com/tokio-rs/tokio/security/advisories).

SQLx currently bundles SQLite 3.54.1. Recently published SQLite advisories involving full-text-search tables and crafted databases also affect the current upstream 3.55.0 release. Downfin opens its own protected database, uses fixed parameterized queries, uses no full-text-search tables, and sets `trusted_schema=OFF`. Monitor patched upstream releases and SQLx support. [SQLite release history](https://sqlite.org/chronology.html), [CVE-2026-154739 applicability](https://access.redhat.com/security/cve/cve-2026-154739), [CVE-2026-154741 applicability](https://access.redhat.com/security/cve/cve-2026-154741).

HTMX 2.0.11 is vendored with its license and the upstream SHA-384 checksum verified. The supported 2.x release was reviewed against the upstream security policy. It runs locally with evaluation, script-tag processing and history caching disabled. [HTMX docs](https://htmx.org/docs/), [HTMX security policy](https://github.com/bigskysoftware/htmx/security).

Packaging uses the official Rust 1.100.1 Debian Trixie build image and Debian Trixie slim runtime. The runtime build refreshes and upgrades Debian packages and installs the additional CA certificates and C++ runtime needed. The ARM64 runtime was inventoried against the Debian security tracker on 2026-12-21. Its 56 installed source packages met all 944 applicable published fixed-version comparisons. The tracker still lists 30 open issues rated unimportant and 83 open or undetermined issues without an assigned Debian urgency. Most concern unused base utilities or are marked minor or postponed; some concern glibc and libstdc++, which remain in use. The application links its own Rust TLS and bundled SQLite, and dynamically links glibc and libgcc. 7-Zip also links libstdc++. Track base-image updates and rebuild with fresh security packages. Official 7-Zip 26.06 fixes the published LZX vulnerability. [Debian security tracker](https://security-tracker.debian.org/tracker/), [7-Zip release](https://github.com/ip7z/7zip/releases/tag/26.06), [CVE-2026-125742](https://nvd.nist.gov/vuln/detail/CVE-2026-125742).

#### Development troubleshooting

Keep the user's environment intact. Investigate development and setup failures with targeted, reversible attempts grounded in the observed error. If a problem becomes difficult to resolve or requires ambiguous or potentially destructive changes to the existing system, discuss the blocker with the user before attempting those changes. Explain the error, what has been tried, and the help or information needed. Ask clarifying questions when they would prevent a costly wrong turn. Continue independent project work where practical and record unverified or blocked milestone items honestly. Keep all agent-run tests local and use fake credentials and services. The user's actual Raspberry Pi and live service accounts are outside the development and testing boundary. Follow the detailed troubleshooting guidance in [AGENTS.md](AGENTS.md#troubleshooting-and-development-environment).

## 4. Architecture

One Rust application serves the web interface and runs the background job scheduler and workers in the same process. SQLite stores jobs so downloading and processing can continue after the browser closes and recover after an application restart.

The workers perform network requests asynchronously. Archive processing and blocking filesystem operations use appropriate subprocesses or blocking tasks so the web interface remains responsive.

```mermaid
flowchart TD
    Browser[Browser] <--> Web[Axum web server]
    Web <--> DB[(SQLite)]
    Web <--> Jellyfin[Jellyfin API]
    Worker[Job scheduler and workers] <--> DB
    Worker <--> Fichier[1fichier API and download servers]
    Worker <--> Jellyfin
    Worker <--> Staging[Main disk download staging]
    Worker <--> Extracted[Media HDD extraction staging]
    Extracted --> Library[Movies and series directories]
    Worker --> Library[Movies and series directories]
    Library --> Jellyfin
```

Use a persistent job queue with separate concurrency limits for downloading and archive extraction. The default download limit is three concurrent transfers, configurable to fit the user's network and disk. Apply a configurable aggregate download staging write cap of 10 MB/s, the user's chosen initial limit, to protect responsiveness of the Raspberry Pi and its other services. Reduce it if on-device measurements show continued I/O contention. A setting of zero disables the cap. A shared, cancellable pacing mechanism limits bounded download chunks across all workers and provides backpressure to their network streams. Allow exactly one archive extraction at once, independently of ongoing downloads. A direct video import requires no extraction slot. Identification has two slots, inspection and publication one each.

Jobs awaiting user interaction or disk space release their execution slots so other eligible jobs can progress. Coordinate storage reservations and scheduling across all jobs as described in Section 6. Prioritize eligible extraction and import work when new downloads are competing with already downloaded archives for temporary storage.

### Application modules

| Module | Responsibility |
| --- | --- |
| `config` | Read and validate paths, credentials, network settings, and runtime limits. |
| `web` | HTTP handlers, HTML rendering, static assets, and progress views. |
| `auth` | Jellyfin sign-in, authorization, session management, and logout. |
| `db` | SQLite schema, migrations, and persistent queries. |
| `jobs` | Job queue, worker scheduling, state transitions, cancellation, and recovery. |
| `fichier` | 1fichier link validation, file details, premium download URL, and transfer management. |
| `archive` | Archive inspection, password handling, selective extraction, and archive error classification. |
| `media` | Filename parsing and media type hints. |
| `identify` | Candidate search, identity matching, and structured metadata. |
| `jellyfin` | Typed requests and responses for authentication, metadata search, library lookup, episodes, and change notifications. |
| `importer` | Destination planning, conflict detection, file publication, and staging cleanup. |
| `storage`, `staging` | Per-filesystem write reservations, bounded staging writes and artifact validation. |

## 5. End-to-end import workflow

```mermaid
flowchart TD
    A[Submit one or more 1fichier links] --> B[Queue job]
    B --> C[Fetch file details]
    C --> Z{Enough disk space?}
    Z -->|Yes| V[Request download URL]
    V --> D[Download to staging]
    Z -->|No| W[Wait for space]
    W --> Z
    D --> E{Archive or video?}
    E -->|Archive| F[Inspect archive entries]
    E -->|Video| H[Parse video filename]
    F --> G{Password required?}
    G -->|Yes| P[Wait for password]
    P --> F
    G -->|No| Q[Select supported video entries]
    Q --> H
    H --> I[Search Jellyfin]
    I --> J{Confident match?}
    J -->|Yes| T{Import and extraction capacity available?}
    J -->|No| R[Manual review]
    R --> T
    T -->|Yes| K[Plan import and extract if needed]
    T -->|No| U[Wait for processing slot or space]
    U --> T
    K --> L{Destination conflict?}
    L -->|Yes| S[Manual conflict resolution]
    L -->|No| M[Publish complete video]
    S -->|Replace confirmed| M
    S -->|Skip| O
    M --> N[Notify Jellyfin]
    N --> O[Record result and clean up]
```

Each submitted link is represented by a job. Each eligible video discovered in a job is represented by an individual media item. A season archive can contain many media items, and matches are resolved independently. An archive containing 19 identified episodes and one ambiguous episode can import the 19 identified episodes immediately while the remaining episode waits for review.

### 5.1. Downloading

1. Validate and normalize the submitted link. Only supported 1fichier file URLs are accepted, including files shared from another 1fichier account.
2. Obtain the filename and download size in bytes using `POST /file/info.cgi` before starting the transfer.
3. Check and reserve the main filesystem's download capacity and the media HDD's expected extraction and library capacity. Defer the job if insufficient space is available.
4. Request an authorized download URL with the instance's premium API key.
5. Stream the response into a job-owned partial file on disk in bounded chunks.
6. Publish the completed download to the job staging area after checking for a successful transfer and the expected size when provided.

Use the premium API endpoints for file information and download token generation. Handle provider errors, expired URLs, unavailable links, rate limits, timeouts, and transient network failures. Retry transient errors with bounded backoff and resolve a fresh authorized URL when necessary. Partial transfers are restarted from the beginning on retry. Completed, validated staged downloads can be reused by later processing stages. The user does not use password-protected 1fichier links, so report such a link as a clear provider error if submitted accidentally. Password handling for encrypted archive contents remains supported.

Each Downfin instance uses a single premium 1fichier API key supplied through the required `FICHIER_API_KEY` environment variable. All authenticated Jellyfin administrators' jobs use this shared credential. File information and download authorization are requested by the submitted file's link, regardless of which 1fichier account uploaded it. The download workflow must not depend on enumerating the account's own files or checking that it owns the remote object. Report unavailable, restricted, or otherwise inaccessible links clearly. The submitting Jellyfin account is recorded for attribution, and every administrator can view and manage the shared queue. Keep the key in server configuration and exclude it from per-user records, job records, and the web interface.

The initial client accepts `1fichier.com` file links in the `/?FILE_ID` format, normalizes `www`, HTTP links and affiliate parameters to the canonical HTTPS URL, and uses `https://api.1fichier.com/v1/` with bearer authentication. File information takes the link as JSON `url`. Token generation takes `url` and `single: 1`. The transfer client validates HTTPS destinations and redirects within the provider domain, rejects nonpublic DNS resolutions, and checks the declared and received sizes. Missing or unusable file sizes are reported before admission. Coordinate API request pacing and transient retries at the worker stage. The live provider contract still requires the user's deployment verification.

The 1fichier file information response includes a `size` field for the remote object, as demonstrated by rclone's [file information request](https://github.com/rclone/rclone/blob/master/backend/fichier/api.go) and [response structure](https://github.com/rclone/rclone/blob/master/backend/fichier/structs.go). This allows Downfin to reserve the download's declared byte size before fetching its contents. Validate the HTTP download response's `Content-Length` when provided and check the actual bytes received. A missing or unusable file-information size produces a provider-details failure before transfer admission. The API contract is exercised with local mocked responses, including external-account shared links. Real-provider verification is reserved for the user's own deployment testing.

For a direct video, the download size also represents the video data to import. For an archive, the file information describes the compressed archive on 1fichier. The supported media is already encoded and compressed, so an archive's contents are expected to be of a comparable size to the archive. Initially allow a conservative extra 10% above the compressed archive size for the estimated extracted contents and eventual media HDD capacity. This is a planning estimate, not a bound on decompression. Determine the total uncompressed size of the selected video entries through local archive inspection after downloading and before extracting, and adjust the HDD reservation to those actual sizes. Keep accounting for the downloaded archive on the main disk while extracted files are present on the HDD.

### 5.2. Archive inspection and extraction

Use the 7-Zip command-line tool installed in the container. It supports the required archive formats and provides a Linux ARM64 build. Libarchive was considered, but its encryption limitations motivated the choice of 7-Zip. [7-Zip supported formats](https://www.7-zip.org/), [libarchive encryption limitations](https://github.com/libarchive/libarchive/issues/2516).

- Inspect the archive and enumerate its file entries, including nested directories.
- Select regular video entries based on supported extensions and archive entry types. Initial supported video extensions should cover common files such as `.mkv`, `.mp4`, `.avi`, `.mov`, `.m4v`, `.mpg`, `.mpeg`, `.ts`, and `.webm`, regardless of case.
- Ignore unrelated files such as text documents, artwork, and external subtitles. Treat ambiguous video extras or samples conservatively and show their outcome in the job details. Check both the video filename and its enclosing archive directory names for sample, trailer, featurette and extras hints; require manual review even if the filename matches a known identity.
- Treat archive filenames and entry paths as untrusted input. Extract selected content to controlled staging paths rather than letting an archive determine library paths.
- Check declared uncompressed sizes, entry count, and available disk space. Acquire the extraction slot and sufficient disk reservation before starting extraction, then enforce limits during processing.
- Read the downloaded archive directly from the main disk and write extracted video content and archive-tool scratch files to a job-owned directory under `/media/downloads` on the media HDD. This separates network download writes from archive extraction writes and places extracted video files on the same filesystem as their final library paths.
- Extract eligible selected videos in a single pass whenever practical, particularly for solid RAR and 7z archives. Keep the extraction working area outside Jellyfin's indexed directories. After a video is validated, publish it through a same-filesystem move to the library. Keep the original archive on the main disk until its items have been imported or explicitly resolved.
- For an encrypted archive, transition the job to `waiting_for_password`. Ask the user for a password and retry inspection or extraction with the existing downloaded archive. A rejected password returns the job to the same waiting state. Passwords must be excluded from persistent history and logs.
- Distinguish invalid or corrupt archives, unsupported formats, failed integrity checks, and insufficient disk space from a missing password whenever the extractor provides enough information.

Retain the archive or the required staged media until all its items have been imported, intentionally skipped, or discarded by the user. An interrupted or failed extraction must never be treated as a successful import. The worker uses the file signature to select an explicit 7-Zip format, a bounded `l -slt` listing, and literal entry selection with `x -so` to stream validated content into job-owned staging. It batches selected entries in solid archives when per-entry CRCs are available, checking each output's size and CRC before marking the batch ready. When batch boundaries cannot be safely verified, it uses literal individual extraction. Passwords are submitted through standard input and retained only in process memory while the job needs them. The extractor runs with a reduced environment and the job's media-HDD scratch directory.

### 5.3. Filename parsing

Identification starts with each video filename, independent of the name of the enclosing archive. The parser should produce structured information for search and destination planning.

The user's example filename is a useful initial parser fixture.

```text
Game.of.Thrones.S05E01.MULTi.VFi.1080p.HDLight.AC3.5.1.H265-TARDiS.mkv
```

The parser should extract these fields from the example.

| Field | Value |
| --- | --- |
| Media type | Episode |
| Search title | Game of Thrones |
| Season | 5 |
| Episode | 1 |
| Extension | `.mkv` |

A movie such as `The.Matrix.1999.1080p.BluRay.x265.mkv` should produce its title and release year. Support typical separators, quality and language suffixes, resolution and codec tags, and common episode conventions such as `S05E01` and `5x01`.

The parser only supplies clues. Jellyfin metadata resolves the canonical identity. A missing year, unusual numbering, a generic filename, or conflicting parsing results may require manual review. Absolute episode numbering and multi-episode files are outside the normal first-release workflow because the user does not have them. Route unexpected numbering or unexpected mixed-content archives to review when the parser cannot represent them accurately. Never discard an episode number silently.

#### Initial filename corpus

Use the user's supplied examples below as parser fixtures. These are filename parsing expectations and search hints, with canonical English names obtained from Jellyfin.

| Series filename | Expected search title or hint | Year hint | Season / episode |
| --- | --- | --- | --- |
| `Game.of.Thrones.S05E02.MULTi.VFi.1080p.HDLight.AC3.5.1.H265-TARDiS.mkv` | Game of Thrones | — | S05E02 |
| `Star.Wars.Andor.S02E09.MULTi.VFi.1080p.WEBRip.EAC3.5.1.H265-TARDiS.mkv` | Star Wars Andor, with Andor as an alternate query if needed | — | S02E09 |
| `Carrie.S01E02.MULTi.VF2.1080p.WEB.H265-GL0P.mkv` | Carrie | — | S01E02 |
| `Desperate.Housewives.S02E02.MULTi.VFi.1080p.WEBRip.AC3.5.1.H265-TARDiS.mkv` | Desperate Housewives | — | S02E02 |
| `The.Last.of.Us.S02E02.MULTi.VFF.1080p.WEBrip.EAC3.5.1.x265-TyHD.mkv` | The Last of Us | — | S02E02 |
| `The.Paper.2025.S01E03.VOSTFR.FANSUB.1080p.WEBrip.EAC3.5.1.x265-TyHD.mkv` | The Paper | 2025 | S01E03 |
| `The.Simpsons.S06E11.MULTi.1080p.WEB-DL.x265-STEGNER.mkv` | The Simpsons | — | S06E11 |

| Movie filename | Expected search title or hint | Year hint |
| --- | --- | --- |
| `Home Alone (1990) Hybrid MULTi VFI 2160p 10bit 4KLight DV HDR10Plus BluRay DDP 5.1 x265-QTZ.mkv` | Home Alone | 1990 |
| `Avengers.Infinity.War.2018.MULTI.VFF.1080p.10bits.BluRay.x265.AC3-GWEN.mkv` | Avengers Infinity War | 2018 |
| `Le Seigneur des Anneaux La Communauté de l'Anneau Version Longue MULTi VFF 1080p 10bit HDLight BluRay x265 HE-AAC 5.1-MM91.mkv` | Le Seigneur des Anneaux La Communauté de l'Anneau, with Version Longue recognized as an edition hint | — |
| `Le Voyage de Chihiro (Sen to Chihiro no kamikakushi) (2001) MULTI VFF 1080p 10bit Bluray EAC3 5.1 x265-ASKO.mkv` | Le Voyage de Chihiro, with alternate title Sen to Chihiro no kamikakushi | 2001 |
| `Spider.Man.Across.The.Spider.Verse.2023.MULTI.VFF.1080p.10bit.WEBRip.6CH.x265.HEVC-FERVEX.mkv` | Spider Man Across The Spider Verse | 2023 |

These examples demonstrate the need to recognize language flags such as MULTi, VFi, VF2, VFF, and VOSTFR, release-group suffixes, resolution and codec tags, edition hints, accents, and translated or alternate titles. Search using the original parsed title and useful alternative title hints while requesting English result metadata. Treat a translated title or missing year that produces competing candidates as a review case. Extend the corpus with synthetic remakes, ambiguous names, titles containing numbers, and generic filenames during validation.

### 5.4. Jellyfin metadata integration

Jellyfin is the sole metadata service for the first release. Downfin uses Jellyfin's configured metadata providers, so the user only needs their existing Jellyfin configuration and a Jellyfin API key for background operations.

Upfin is the user's existing movie uploader and serves as a reference. Its Jellyfin client calls the remote movie search API and presents title, year, poster, overview, and manual-entry options. Its current search sends the full filename stem. Downfin extends that approach by parsing the filename first, requesting English metadata, retaining provider IDs, and applying conservative automatic matching. Reference code is available in `/home/theo/code/upfin/app/jellyfin.py`, `/home/theo/code/upfin/app/routes.py`, and `/home/theo/code/upfin/frontend/src/components/IdentifyStep.vue`. Keep Upfin independent from Downfin.

| API operation | Use |
| --- | --- |
| `GET /Items` | Search existing movies and series, retrieve provider IDs and library paths, and identify existing media. |
| `POST /Items/RemoteSearch/Movie` | Obtain possible matches for a movie from Jellyfin's metadata providers. |
| `POST /Items/RemoteSearch/Series` | Obtain possible matches for a series from Jellyfin's metadata providers. |
| `GET /Shows/{seriesId}/Episodes` | Retrieve available episode metadata for a known Jellyfin series. |
| `POST /Library/Media/Updated` | Notify Jellyfin that completed media files have been added to the library. |

The search request for the supplied Game of Thrones filename would use the parsed title and English metadata.

```json
{
  "SearchInfo": {
    "Name": "Game of Thrones",
    "MetadataLanguage": "en",
    "IsAutomated": true
  }
}
```

Include the parsed production year as `SearchInfo.Year` when available. Jellyfin uses `ProductionYear` in its results. Model `Name`, `ProductionYear`, `ProviderIds`, `ImageUrl`, and `Overview` according to their API availability, handling absent optional values gracefully. Search results may refer to the same work through multiple providers. Use shared provider IDs to deduplicate them and preserve the selected identity. [Jellyfin movie lookup fields](https://typescript-sdk.jellyfin.org/interfaces/generated-client.MovieInfo.html)

Search the existing library first. A unique compatible local match with a parsed year or a confirmed mapping can resolve the identity without remote metadata. For unconfirmed yearless titles, also search remote metadata to check for competing remakes. If remote metadata fails, retain available candidates for review and allow a sufficiently confident local match or confirmed mapping to resolve the identity. Incomplete remote-only matches require review. Reuse a confirmed series match across episodes and retain confirmed mappings for future imports.

Jellyfin's episode-list endpoint requires an existing Jellyfin series ID and may not have every episode's name before import. When the episode name is available, use it for the filename. Otherwise produce the valid `Series Name - S05E01.mkv` form. Jellyfin will obtain episode metadata as it indexes the imported file, subject to its configured providers. An optional direct metadata provider can be discussed later if users require episode names before every import.

References: [Jellyfin remote search controller](https://github.com/jellyfin/jellyfin/blob/master/Jellyfin.Api/Controllers/ItemLookupController.cs), [search language handling](https://github.com/jellyfin/jellyfin/blob/master/MediaBrowser.Providers/Manager/ProviderManager.cs), [episode lookup](https://github.com/jellyfin/jellyfin/blob/master/Jellyfin.Api/Controllers/TvShowsController.cs), [library notifications](https://github.com/jellyfin/jellyfin/blob/master/Jellyfin.Api/Controllers/LibraryController.cs).

### 5.5. Automatic matching and manual review

Automatic import is appropriate only when the parsed media type and a single canonical candidate agree. Prefer stable provider IDs, confirmed mappings, or an exact normalized title match with a compatible year. Require the season and episode number for standard episode imports. When Jellyfin provides episode metadata, use it to validate the numbering. Avoid guessing solely from result order or popularity.

The implementation normalizes titles by retaining alphanumeric characters and comparing without case. It deduplicates results that share a compatible provider ID or Jellyfin item ID and prefers existing library paths. Automatic matching requires exactly one compatible exact title or alternate-title candidate with a usable release year, or an administrator-confirmed mapping. A competing result with an unknown year also prevents an automatic match. Unsupported numbering, mixed movie/episode archives and other ambiguous parsing results require administrator review. Confirmed mappings are stored by parsed title, media type and year hint.

Send an item to manual review when results are ambiguous, incomplete, inconsistent with the filename, or unavailable. The review interface must provide the following information and controls.

- Original filename and parsed information.
- Suggested movies or series with titles, years, posters and overviews when available.
- A way to search again with a modified title and optional year.
- Editable media type, title, year, season, episode, episode title, and filename when necessary. The original video extension is preserved.
- A preview of the intended library destination.
- Confirmation to import, or an explicit action to skip the file.

Apply the same path validation to automated and manually edited values. A manual decision can resolve a media item without a matching Jellyfin search result. Remember confirmed identities where appropriate, while keeping each episode's numbering independent.

### 5.6. Library organization and publication

Use these naming conventions when creating new folders and files.

```text
/media/movies/{Movie Name} ({Movie Year})/{Movie Name} ({Movie Year}).ext
/media/series/{Series Name} ({Series Year})/Season {Season Number}/{Series Name} - S{Season Number}E{Episode Number} - {Episode Name}.ext
```

Season directory numbers and episode identifiers are zero-padded to at least two digits. Use the series' first release year for the series directory. Omit the final separator and episode name when the latter is unavailable.

The resulting media library could look like this.

```text
/media/
├── movies/
│   └── The Matrix (1999)/
│       └── The Matrix (1999).mkv
└── series/
    └── Game of Thrones (2011)/
        └── Season 05/
            ├── Game of Thrones - S05E01 - The Wars to Come.mkv
            └── Game of Thrones - S05E02.mkv
```

If Jellyfin has already identified the movie or series, use the existing corresponding directory within the configured library to avoid creating duplicate folders, including its existing season folder if appropriate. Sanitize titles and other filename components consistently, handle filesystem length limits, and validate the final destination against the correct configured root.

Check for an existing media identity and destination conflict before import, including files with a different video extension. Present the existing media path and the proposed new file, including available size and format details, and ask an administrator to skip or replace it. Skip records an explicit skipped outcome. Replacement requires explicit confirmation for the particular existing file and must recheck the conflict immediately before publication.

Complete and validate the video in its staging location before publication. Extracted videos in `/media/downloads` are on the same media HDD filesystem as their final library destinations in the intended deployment. Publish them using a collision-safe atomic move, avoiding another full-sized copy. The move changes the file's location without adding another copy's worth of disk usage.

Direct videos downloaded to the main disk use a cross-filesystem import. Copy the completed file sequentially to a job-owned temporary filename beside its final library destination, verify the completed copy, then publish it atomically without exposing partial videos to Jellyfin. Remove the main-disk copy after confirmed publication. Use the same safe cross-filesystem procedure if the configured extraction and library paths are on different filesystems.

For a confirmed replacement, reserve enough storage to keep the valid old file and the complete new file until publication succeeds. Record replacement intent and preserve the original until the new file is fully staged and validated. Use an atomic replacement or a recoverable publication sequence appropriate to the existing and new paths, including when the extension changes. Remove the old version only as part of the confirmed replacement after the new video is ready. Protect a concurrently changed destination and reconcile interrupted replacements safely.

After the final file is published, record the imported path and notify Jellyfin through its library update API. A notification failure is recorded separately from file import failure, and can be retried without copying the media again. Successful imports remain successful even if Jellyfin's indexing takes additional time.

References: [Jellyfin movie naming](https://jellyfin.org/docs/general/server/media/movies/), [Jellyfin series naming](https://jellyfin.org/docs/general/server/media/shows/).

## 6. Job management and persistence

### Job states

| State | Meaning |
| --- | --- |
| Queued | The job is waiting for an available download or processing slot. |
| Resolving | Fetching file details and a premium download URL. |
| Waiting for space | The next step lacks sufficient storage capacity and will be reconsidered automatically when space becomes available. |
| Downloading | Streaming the file into staging. |
| Inspecting | Determining the input format and identifying eligible archive entries. |
| Identifying | Parsing filenames, querying Jellyfin, and resolving candidates. |
| Extracting | Extracting selected video content from an archive. |
| Importing | Publishing identified files to the library. |
| Waiting for password | The archive requires input from an administrator. |
| Needs review | One or more items require manual identification or conflict resolution. |
| Completed | All items are imported or explicitly skipped, with their individual outcomes retained. |
| Failed | A failure prevented the job from progressing and is recorded with its stage and error. |
| Cancelled | An administrator has stopped the job. |

An individual item should track its own identification and import outcome so jobs containing several videos can display partial success. Jobs waiting for a password, review, or disk space release their execution slots. They become eligible for background processing again when the required input or capacity is available.

### Storage-aware scheduling

The host media volume has 1 TB of capacity and is an HDD. The user reported approximately 126 GB free on this volume and 40 GB free on the separate, faster main filesystem at planning time. Keep downloads, archives, and partial network transfers on the main filesystem. The media HDD holds extraction outputs and extractor scratch files under `/media/downloads`, along with the final videos in Jellyfin's library directories. Typical archive inputs range from 1–10 GB for a movie and 10–20 GB for a season. Free-space measurements are snapshots, and the scheduler must always use current availability for both filesystems.

A 20 GB season archive with a provisional 22 GB extraction estimate requires approximately 20 GB of main-disk staging capacity and 22 GB of media HDD capacity, plus filesystem safety reserves and any additional bounded extractor working overhead. The source archive and extraction output coexist on different volumes until publication completes. With 40 GB currently free and the mandatory 10 GB main-disk reserve, about 30 GB is available for the source downloads and their other main-disk requirements. Concurrent transfers are limited by this capacity as well as the configured download slots.

The scheduler must account for concurrent jobs collectively. Checking free space independently for each job creates a race in which multiple downloads can all pass the check against the same available capacity and collectively exhaust the drive.

- Measure real filesystem availability for the main-disk download staging and media HDD extraction and library roots before admitting a job and again before each write-heavy stage.
- Enforce at least 10 GB of free main-filesystem space at all times. Keep the media HDD's minimum free-space reserve separately configurable, with the previously proposed initial default of 20 GB. Active job reservations are additional to these floors.
- Maintain coordinated reservations per filesystem for bytes that active operations still need to write. Account for existing staged files through measured disk usage and avoid counting their occupied bytes twice. Resolve competing admissions atomically in the scheduler.
- For an incoming job, reserve the exact declared download size on the main filesystem and the estimated resulting video size on the HDD. Use the same size for a direct video, and provisionally use 110% of the archive size for an archive. Reconcile this estimate with the actual selected entries' uncompressed sizes after archive inspection. If an input size is unknown, use a bounded reservation and check capacity before expanding it.
- Protect sufficient HDD capacity for the single extraction slot before starting extraction. Use the actual selected entry sizes and any additional bounded working overhead. Account for the still-present archive on the main filesystem separately. Avoid allocating the same HDD capacity to new jobs when it is committed to already downloaded archives.
- Reserve actual additional HDD bytes required for extraction or a direct-video copy before proceeding. Moving completed extracted files from `/media/downloads` to the library on the same filesystem requires no second file-sized reservation. Skipped items should avoid extraction when possible. Account for the existing file as occupied HDD storage until an explicitly authorized replacement is successfully published.
- Prioritize eligible extraction and import work to stop concurrent downloads monopolizing the main disk. Release unused active reservations upon cancellation, completion, or an input-wait state, and re-acquire capacity before continuing. Retained failed downloads, pending archives and pending review files remain counted as actual occupied storage.
- If a reservation cannot be granted, set the job to `waiting_for_space`, release its execution slot, and periodically reconsider it as other jobs finish, staging data is discarded, or disk space is freed. Display which filesystem is insufficient, the required and available capacity, and the blocking step. The scheduler must allow other eligible jobs to run while a storage-blocked job waits.
- Check free space and enforce actual byte limits as data is written, including unexpected archive expansion and concurrent disk usage from Jellyfin. Handle `ENOSPC` as a recoverable storage failure. Incomplete transfers that must be stopped will restart from the beginning when retried.

Imported videos occupy library storage until the user removes them. Completing another job can release main-disk staging while increasing media HDD usage. If capacity remains insufficient, the dashboard must explain which filesystem is blocked, display retained temporary data by job, and allow administrators to discard failed or cancelled jobs' staging data. Waiting jobs become eligible again when sufficient space is available, including when the user manually removes finished shows from Jellyfin or the filesystem. Preserve existing library media unless an administrator explicitly confirms a particular replacement.

When restarting the application, reconstruct scheduling state from persisted job states and actual staging files before accepting new write-heavy work. A lost in-memory reservation must not allow the same storage capacity to be allocated twice.

The scheduler groups configured roots by their filesystem device, combining commitments and applying the highest applicable reserve if roots share a device. It also checks Linux mount IDs when deciding whether a direct rename is possible, since separate bind mounts may share a device. Reservations represent outstanding writes; staged bytes are measured by the filesystem and deducted from the reservation as writes complete. When a downloaded job cannot increase its reservation, record its outstanding demand separately from granted write commitments. Admit new downloads only with capacity beyond physically feasible demands from downloaded jobs. Existing workers can finish their reserved writes, physically oversized jobs release their claim on new admissions until space becomes available, and identification can reduce demand before extraction. Recompute queued and storage-waiting processing demands after a restart. Download and extraction writers check available capacity per bounded chunk. An unrelated process can consume space between measurements; a storage shortfall or disk-full error stops the operation and requeues it for capacity rechecking.

### Persistence model

The initial SQLite schema should represent the following concepts. Final table and field names will be determined by the implementation.

| Record | Information |
| --- | --- |
| Job | Source link or normalized source identifier, submitter's stable Jellyfin user ID, state, current step, stage progress, downloaded and total bytes, retry count, downloaded filename and size, timestamps, staging reference, storage requirements and wait reason, and diagnostic message. |
| Media item | Job reference, original video name, archive entry reference when applicable, parsed metadata, selected metadata and provider IDs, optional manual edits, destination path, import state, replacement or skip decision when relevant, and error or skip reason. |
| Confirmed match | Normalized search identity or alias, media type, optional year, provider IDs, and selected canonical title. |
| Session | Server-side session data needed to authorize the current Jellyfin administrator. |

Use the authenticated Jellyfin user ID to attribute each job to its submitter across browser sessions and application restarts. All authorized administrators have access to the shared queue, history, and job controls, regardless of submitter. Use migrations and short database transactions. Persist important stage transitions, including completed download sizes. Report live download progress from the actual job-owned staging file size so frequent progress polling does not require database writes. Avoid holding a transaction open during network requests or long file operations.

Persist an execution step separately from the visible job state, so queued, interrupted and input-wait jobs resume the correct stage. Claim eligible work with an atomic SQLite update. Downfin owns its state directory exclusively while running.

Use one persistent SQLite writer connection to serialize state changes, and a separate read-only connection to serve committed WAL snapshots during writes. Check for eligible jobs with a read before attempting an atomic claim to avoid unnecessary write lock acquisition when the queue is idle. Network transfers, archive extraction and filesystem work remain concurrent according to their respective limits. A temporary SQLite write lock or connection acquisition timeout defers scheduler claims and is retried during critical state updates. If another worker operation encounters this contention, requeue the affected step with its recoverable artifacts and processing demand intact. Keep SQLite's durable commit settings for important state transitions and publication records.

### Recovery and cancellation

- Persist job state independently of the browser session.
- Requeue interrupted work when the service restarts, using completed staged artifacts where valid. An incomplete network transfer restarts from the beginning when retried, while completed downloads remain available for processing.
- Coordinate database state with file publication so a restart between moving a video and saving its outcome can be reconciled safely. Record publication intent and identify the expected file before attempting the final move.
- Recheck file existence and staged artifacts on retries. Successfully imported items should not be downloaded or imported a second time unnecessarily.
- Cancel active work cooperatively and terminate the extraction subprocess when required. Reconcile any previous successful item imports and present their actual outcomes.
- Clean up completed jobs' temporary files and job-owned artifacts. Keep recoverable data for pending and failed jobs until an administrator explicitly discards them, retries the job, or resolves its remaining items. Reuse valid completed artifacts on retry. Show the storage occupied by retained data. Discarding job staging must preserve already imported library files.
- Distinguish duplicate active links and existing media conflicts from unexpected failures.

## 7. Web interface

Build a responsive server-rendered interface that works well on desktop and phone browsers. Use a dark theme exclusively, including forms, status indicators, and native browser controls.

The earlier UX mockups covered login, the dashboard, active download details, archive job details, password entry, metadata review, duplicate resolution, history, and failed-job details using fictional data. The mockup files are absent from this checkout. The implemented responsive dark interface follows those documented workflows and resides in `templates/` and `static/`.

### Login

- Jellyfin username and password sign-in.
- Clear feedback for incorrect credentials or an account lacking administrator permissions.
- Logout from the Downfin session.

### Download management dashboard

This is the main signed-in application view. Every Jellyfin administrator can see and manage the entire instance's queue and history. Show the submitting administrator where useful to distinguish requests made by different people.

- Form for submitting one or several 1fichier links.
- Active jobs showing the source filename or identified media title, current processing stage, elapsed time, progress bar, downloaded and total size, transfer speed, and estimated time remaining when enough information is available.
- Queued jobs with their queue position or an indication of which concurrency limit is in use, including download slots and the single extraction slot.
- Jobs awaiting a password, manual review, or disk space, with the action or capacity needed to continue clearly visible.
- A summary of the number of items found, imported, or awaiting review for jobs containing multiple videos, with individual identification outcomes in the job details.
- Links to job details and manual review, plus retry and cancel controls where applicable.
- Separate storage indicators for the main download filesystem and media HDD, showing total capacity, current free space, minimum reserve, active reservations, and currently usable space. Show temporary downloads on the main filesystem and retained extraction outputs on the HDD.
- Per-job staged data size, including failed and cancelled jobs, with controls to discard retained temporary data explicitly.
- Access to completed, failed, and cancelled jobs through the shared history.

Refresh active job status, available storage, and progress automatically without a full page reload. Opening another browser tab, signing out, or returning to the management view later must preserve visibility into the instance's ongoing work.

### Job details and review

- Source filename, current status, and step progress.
- Individual discovered videos and their identification or import outcomes.
- Password prompt when required by an archive.
- Metadata search results, manual editing, destination preview, and conflict resolution.
- Diagnostics understandable by the administrator, including what failed, which file is affected, and whether a retry is possible.

### History

- Completed, failed, cancelled, and partially successful jobs across all administrators, with submitter information where useful.
- Imported media and destination paths.
- Retrying or discarding retained staged work where appropriate.

### Progress reporting

Start with periodic HTMX polling because precise real-time progress is unnecessary for every stage. Report progress according to the stage's available information.

| Stage | Example |
| --- | --- |
| Downloading | 65% · 2.6 / 4 GB · 12 MB/s · approximately 2 minutes remaining |
| Waiting for space | Download needs 18 GB on main storage · 12 GB currently available for new work |
| Inspecting | 12 videos found |
| Identifying | Identifying, with discovered items and their current outcomes |
| Extracting | Extracting |
| Importing | 10 / 12 videos imported |
| Waiting for input | Archive password, media identification, or duplicate decision required |
| Completed | 12 videos imported |

If a total is unknown, show bytes transferred, elapsed time, or an indeterminate progress indicator as applicable. Display the stage accurately instead of fabricating percentages. Dedicated identification counts and extraction progress indicators can be added as interface refinements. Job progress continues independently of client connections.

## 8. Authentication and security

### Jellyfin administrator authentication

Use the existing Jellyfin account and authorization model. Submit sign-in credentials to the configured Jellyfin server with `POST /Users/AuthenticateByName`. The authentication response supplies an access token and user data. Require `User.Policy.IsAdministrator` to be true and the account to be enabled before creating a Downfin session.

Keep the Jellyfin access token server-side and issue a Downfin session cookie. Verify administrator authorization on protected routes and periodically revalidate the account with Jellyfin, including before privileged actions when required. Invalidate the local session on logout or when Jellyfin reports the token or user is invalid. All state-changing routes require authenticated administrator access and CSRF protection. The login is the access control boundary for the instance, and any authorized administrator can view and act on any job. Record which administrator submits jobs and confirms replacements for attribution.

Store sessions in the application's existing SQLite database. Generate independent random session identifiers and CSRF tokens using the operating system RNG via UUIDv4. Cookies are host-only, HttpOnly and SameSite=Strict, with Secure configurable for HTTPS. Revalidate administrator status at most five minutes after the last validation on read-only requests and on every privileged form submission. Sessions expire after seven days. The login form also requires CSRF protection. Authentication attempts are limited to five per client IP and 60 across the instance per one-minute window.

The Jellyfin API key used for background metadata requests and notifications is separate from individual administrator login tokens. This allows queued imports to continue after the originating user logs out. Never persist Jellyfin passwords and never expose either service API key to the browser. Apply login attempt throttling and avoid reporting credential or token contents in diagnostics.

Downfin communicates with Jellyfin at the base URL supplied by the administrator through `JELLYFIN_API_BASE_URL`, matching Upfin's configuration approach. Downfin supports the intended local-network and VPN access. For browser access, HTTPS or an encrypted VPN is preferable because plain HTTP does not encrypt credentials or session cookies on the network. HTTPS termination can be provided externally when configured. Use appropriate cookie security settings for the actual deployment.

References: [Jellyfin authentication controller](https://github.com/jellyfin/jellyfin/blob/master/Jellyfin.Api/Controllers/UserController.cs), [authentication result](https://typescript-sdk.jellyfin.org/interfaces/generated-client.AuthenticationResult.html), [user policy](https://typescript-sdk.jellyfin.org/interfaces/generated-client.UserPolicy.html).

### Downloads, archives, and filesystem safety

- Validate pasted links against the supported 1fichier URL format and call a fixed, configured 1fichier API endpoint. Validate download destinations and redirects, restricting the download client to legitimate provider destinations and rejecting internal network addresses. Keep the separately configured Jellyfin client scoped to the user's Jellyfin instance.
- Keep API tokens and archive passwords out of logs, query strings, and frontend responses. Supply archive passwords to the extractor using a suitable secret-safe mechanism where supported and clear them when no longer needed.
- Treat archive entry paths, provider metadata, and manually edited names as untrusted. Reject path traversal, absolute paths outside staging, symbolic links and special files. Reject archive entries declaring hard links and stream extracted data into newly created job-owned regular files. Only publish validated regular video files. Additional link-count checks for files introduced directly into private staging by local processes are optional hardening.
- Run the container and extraction subprocess without root privileges, with only the necessary writable volumes. Invoke the extractor through explicit argument handling rather than a shell.
- Respect disk, memory, and processing limits. Validate entry sizes and extraction progress to address oversized or malicious archives.
- Make cleanup operations job-scoped and ensure resulting paths remain within the owned staging area. Never use an imported media title or archive path as an unrestricted deletion target.

Reference for network input handling: [OWASP SSRF prevention](https://cheatsheetseries.owasp.org/cheatsheets/Server_Side_Request_Forgery_Prevention_Cheat_Sheet.html).

## 9. Configuration and deployment

Downfin should be distributed as an ARM64-compatible Docker image with its own Compose file, independent of the existing Jellyfin Compose deployment. Jellyfin's supplied configuration publishes host TCP port `8096`, uses the `jellyfin/jellyfin` image, and bind mounts `/mnt/media` at `/media` under UID/GID `1000:1000`.

Follow Upfin's deployment approach with a required `JELLYFIN_API_BASE_URL` environment variable containing the address of the Jellyfin API. Keep the two Compose deployments independent and use normal Docker networking by default. The URL can refer to any administrator-configured address reachable from the Downfin container. For the existing Raspberry Pi setup, examples include the host's LAN IP and published Jellyfin port, or `http://host.docker.internal:8096` with a Linux Compose `extra_hosts` mapping of `host.docker.internal:host-gateway`. This retains separate container network namespaces. [Docker Compose networking](https://docs.docker.com/compose/how-tos/networking/#custom-dns-with-extra_hosts)

Bind mount the `/mnt/media` HDD storage at `/media` in Downfin. Provide separate persistent state and download staging directories backed by the main system filesystem. Use UID/GID `1000:1000` as the deployment default aligned with the supplied Jellyfin configuration, and verify that the directories are writable by that account. The exact Jellyfin release and storage filesystem boundaries should be confirmed during deployment testing.

The proposed default container filesystem layout keeps application data and media in dedicated directories.

```text
/data/                         Persistent SQLite database and application state
/staging/                      Original downloads and partial transfers on the main filesystem
/media/downloads/              Archive extraction staging and scratch files on the media HDD
/media/movies/                 Movie library
/media/series/                 Series library
```

Bind mount a configurable host directory on the faster main filesystem at `/staging` (for example `./staging:/staging` if the Compose project resides on that filesystem). Place all remote downloads and partial transfers in this location. Use `/media/downloads` (host path `/mnt/media/downloads`) for job-owned archive extraction directories and archive-tool scratch files. The extraction directory must be outside Jellyfin's indexed movie and series roots, so partial content is invisible to the library. Using separate source and output volumes distributes storage requirements and keeps downloading independent of HDD write throughput. Once extraction succeeds, move validated files to their library directories on the same HDD. Verify the actual filesystem boundaries during deployment and preserve the 10 GB main-filesystem free-space floor even when other processes share the disk with Downfin.

The implemented application configuration variables are listed below. The Compose environment uses the host-directory and bind-address settings documented in [README.md](README.md).

| Setting | Example or purpose |
| --- | --- |
| `JELLYFIN_API_BASE_URL` | Required Jellyfin API base URL, for example `http://host.docker.internal:8096` with a host-gateway mapping. |
| `JELLYFIN_API_KEY` | Server-side Jellyfin service credential. |
| `FICHIER_API_KEY` | Required 1fichier premium API key, shared across all users of the instance. |
| `MOVIES_DIR` | `/media/movies` |
| `SERIES_DIR` | `/media/series` |
| `DOWNLOADS_DIR` | `/staging`, backed by the main filesystem. |
| `EXTRACTION_DIR` | `/media/downloads`, backed by the media HDD. |
| `DATA_DIR` | `/data` |
| `LISTEN_ADDRESS` | `0.0.0.0:8080` inside the container. |
| `METADATA_LANGUAGE` | `en` |
| `SECURE_COOKIES` | `true` for HTTPS browser access. Defaults to `false` for direct HTTP. |
| `MAX_CONCURRENT_DOWNLOADS` | Default `3`, configurable. Archive extraction always has a single slot. |
| `MAX_DOWNLOAD_BYTES_PER_SECOND` | Aggregate staging write cap, default 10,000,000 bytes/second. Set `0` for unlimited transfers. |
| `MAIN_MIN_FREE_SPACE_BYTES` | Main-filesystem minimum free-space reserve of at least 10 GB. |
| `MEDIA_MIN_FREE_SPACE_BYTES` | Configurable media HDD minimum reserve, default 20 GB. |
| `ARCHIVE_EXPANSION_MARGIN_PERCENT` | Default estimate of 10% above archive size before actual entry sizes are available. |
| `DOWNLOAD_ATTEMPTS` | Default four failed transfer attempts before manual retry. |
| `EXTRACTION_TIMEOUT_SECONDS` | Default 10,800 seconds (three hours). |
| `SEVEN_ZIP` | Extractor executable path, defaults to `7zz` on PATH. |

Store real credentials in deployment secrets or a protected environment configuration excluded from version control. The supplied `.env.example` contains placeholders. The Compose example runs UID/GID 1000 by default with a read-only container root and dropped capabilities. It limits Downfin and its archive extractor to two CPU core equivalents, assigns a lower CPU scheduling weight (512 shares), and limits container memory to 1 GiB to leave room for the user's other services on the 4 GB Pi. All three are configurable. Increase the memory limit if archive requirements warrant it and the available capacity permits. The optional swap limit uses Docker's default allowance unless overridden. Verify whether the host memory cgroup controller is enabled before relying on the container memory limit. If downloads interfere with other services through storage or network contention, reduce the aggregate download cap or concurrent download count. Device-specific block I/O limits may be added in a local Compose override after confirming filesystem devices and measuring throughput. Preserve the existing default of three concurrent downloads and exclusive archive extraction.

Publish the web service on a suitable host address and port for the user's LAN and VPN setup and restrict access accordingly. The project requires no public Internet exposure or additional database service. Outbound Internet connectivity is required for 1fichier downloads and Jellyfin's remote metadata providers. Configure Docker log rotation and monitor application-state storage separately from the media drive to preserve main filesystem space.

## 10. Verification strategy

Perform all development and agent-run verification locally. Use generated test files, small synthetic archives, fake API keys and passwords, temporary directories representing both storage volumes, and mocked HTTP services for Jellyfin and 1fichier. Where useful, a disposable local instance can supplement mocks. Test client configuration should allow controlled local mock endpoints while production retains provider URL validation and download destination restrictions. Do not connect to the actual Raspberry Pi, the user's live Jellyfin server, or their live 1fichier account during development or tests. Keep real media files, private links, and genuine credentials outside the repository and test fixtures.

Tests should exercise the following behaviors.

- Common and ambiguous filenames, including the user's example, release years, and episode numbering.
- Canonical naming and sanitization, path containment, and provider-ID matching.
- ZIP, RAR, and 7z inspection and extraction, including password-required, incorrect password, nested paths, corrupt archives, and unsafe entries.
- HTTP download streaming from accessible links hosted by the premium account or other accounts, interrupted transfers and retries from the beginning, token refresh, rate limits, password-protected or inaccessible source link errors, and clean error handling.
- Jellyfin administrator authentication, rejection of ordinary users and expired sessions, CSRF protection, and successful shared job management by different administrators.
- Multiple concurrent downloads, exclusive archive extraction, multiple episodes in one archive, partial import success, and password and review states that release execution slots.
- Separate main-disk and media-HDD reservations with concurrent writers, enforcement of the 10 GB main-disk free-space floor, waiting jobs that automatically become eligible when storage is released, insufficient permanent library capacity, retained failed downloads, and recovery across a restart.
- Extraction directly from main-disk archives to HDD staging, same-filesystem publication without redundant copies, independent cross-filesystem imports of direct videos, and correct cleanup of completed archives.
- Duplicate media skip and confirmed replacement, interrupted publication, disk exhaustion, and preservation of existing media if a replacement fails.
- Shared download and storage dashboard, browser progress display, manual review, and operation after the browser is closed.

Code inspection confirms a single extraction slot. The encrypted-archive integration test covers partial success and password and review transitions. Reservation, reserve-floor, and interrupted-publication tests cover the principal local storage safeguards. Additional competing-archive and disk-full stress simulations are follow-up coverage. Assess external writer pressure on the real deployment. Automatic recovery from a temporary storage wait still requires a scheduler-level test.

Provide reproducible deployment instructions and a verification checklist for the user to run themselves on the Raspberry Pi with their genuine credentials, storage, and Jellyfin instance. The checklist should cover connection and authentication, an accessible test link, successful media import and Jellyfin indexing, filesystem permissions, preservation of existing media, and restart recovery. Record local validation separately from the user's reported on-device results. Do not describe live compatibility as verified until the user has confirmed it.

The opt-in interactive browser demo described in [README.md](README.md#interactive-browser-demo) reuses the application integration harness, serves the real web routes and workers on loopback, and seeds representative jobs through local mock services. It provides synthetic links for automatic import, retry, visible download progress and cancellation, while keeping temporary state and library directories isolated.

## 11. Implementation milestones

Work in dependency order, keeping this checklist current and recording significant design changes. The first milestone reduces uncertainty in the external integrations before building the full application.

### Milestone 1 – Technical validation

- [x] Evaluate `parse-torrent-title` against the user's supplied filename corpus and additional difficult cases.
- [x] Decide whether the Rust parser needs supplementary rules or a different parser based on that evaluation.
- [x] Verify 7-Zip inspection, extraction, and password handling for ZIP, RAR, and 7z using small test archives.
- [x] Derive the 1fichier API contract from published references and verify file details, download authorization, shared external-account links, download size handling, and provider errors against local mocks.
- [x] Verify Jellyfin remote search, local lookup, administrator login, episode lookup, and library notification behavior against local mock services and published API contracts.

Technical validation produced reusable Rust modules for the filename parser, archive inspection and selected-entry extraction, 1fichier API and bounded downloads, and the Jellyfin client. The raw parser produced the expected primary titles for 10 of the 12 supplied filenames and the correct season/episode numbers for all seven series examples. The supplementary edition and alternate-title rules cover the remaining two movie filenames, and all 12 supplied fixtures now pass. Extra tests cover remakes, numbered movie titles, repeated or unsupported episode numbering, and generic filenames.

All 20 initial local tests passed, including ZipCrypto and AES ZIP, encrypted RAR4/RAR5 and 7z, encrypted archive headers, literal nested name selection, corrupt archives and CRC failures, size bounds, path and link rejection, and mocked API calls using fake credentials. RAR fixtures are small upstream synthetic test files with their accompanying license. The 1fichier tests simulate both account-owned and externally shared links. Jellyfin tests cover administrator rejection, user-token revalidation and logout, metadata searches, episode lookup, and library notification requests. The clients are now integrated with the background workers.

Reproduce the archive checks with `SEVEN_ZIP=/path/to/7zz cargo test --locked --test archives -- --ignored`. With official `7zz` on `PATH` or `SEVEN_ZIP` set, `cargo test --locked -- --include-ignored` runs the full suite. Mock HTTP tests require permission to bind to local loopback ports. Local formatting and `cargo clippy --locked --all-targets -- -D warnings` passed using the specified lint levels and profiles. The development sandbox also required disabling the compiler cache for the C dependency build with `CCACHE_DISABLE=1` for the affected commands.

### Milestone 2 – Application foundation

- [x] Create the Rust application, Axum server, Askama templates, configuration, and logging.
- [x] Apply the specified Cargo profiles and lints and review the security of the selected dependencies.
- [x] Add SQLite migrations and persistent job, item, match, and session records.
- [x] Implement Jellyfin administrator authentication, authorization, and session lifecycle.
- [x] Implement the background scheduler, durable job queue, concurrent download slots, and single extraction slot.

### Milestone 3 – Downloads and archive handling

- [x] Implement 1fichier URL validation, premium API integration, and streaming downloads.
- [x] Add progress and bounded retry behavior that restarts incomplete transfers safely.
- [x] Complete video detection, archive inspection, and safe selective extraction from main-disk archives to media-HDD staging. Handle samples and extras indicated by archive directory names.
- [x] Implement archive password requests and continue processing completed archives after user input.
- [x] Complete separate coordinated storage reservations, the mandatory 10 GB main-disk free-space floor, waiting-for-space scheduling, staged storage accounting, and cleanup. Resolve the inspection-time reservation shortfall behavior and verify that waiting jobs resume when competing reservations are released.

### Milestone 4 – Media identification and import

- [x] Implement filename parsing and structured movie and episode metadata.
- [x] Implement Jellyfin remote and existing-library searches.
- [x] Complete conservative matching, provider ID tracking, and remembered decisions. Preserve usable local matches and confirmed mappings when remote metadata search fails.
- [x] Implement manual search, metadata editing, and destination previews.
- [x] Complete library paths, safe file publication, explicit skip or replacement on conflicts, notifications, and cleanup.

### Milestone 5 – Web interface and reliability

- [x] Complete standard Jellyfin administrator login, shared download management and storage dashboard, job details, automatically updating progress, and history.
- [x] Expose archive password, identification review, and conflict resolution actions.
- [x] Add cancellation, retry, explicit staging discard, storage-waiting status, partial success display, and restart recovery.
- [x] Complete verification of representative workflows and relevant failure scenarios, including the remaining storage and identification cases in the conformity report.

The final local suite passed all 37 substantive tests with the official 7-Zip 26.06 executable (38 test entries including the opt-in browser demo’s no-op invocation). The new worker regressions cover nested samples alongside full movies, existing-library candidates and remembered mappings during a remote metadata outage, competing remote remakes, and automatic resumption of downloaded archives after competing capacity is released. Application integration tests exercise the normal Axum routes and worker queue with fake credentials and local mock services, including administrator authorization, expired sessions and CSRF, simultaneous downloads and bounded slots, a transient provider retry, interrupted-transfer recovery and complete staging reuse, storage reservations and cancellation, manual matching and remembered decisions, duplicate skip and replacement rechecking, encrypted solid archives with partial success, symlink rejection, and interrupted publication recovery. The in-app browser smoke test confirmed the dark desktop and phone layouts, fake administrator sign-in, HTMX job-progress polling, and archive password prompt. Formatting and strict Clippy passed with the required profiles.

### Milestone 6 – Packaging and deployment

- [x] Prepare the Dockerfile, separate Compose example with configurable Jellyfin API base URL, and configuration documentation.
- [x] Build and verify the final image for ARM64, including the SQLite transaction and conformity fixes.
- [x] Verify the complete import workflow locally with synthetic archives, fake credentials, mock services, and temporary library directories.
- [x] Provide deployment and on-device verification instructions in `README.md`. Record user-reported Raspberry Pi results when available.
- [x] Record known limitations and outstanding work.
- [ ] Rebuild the image with SQLite recovery, latency improvements and download throttling, and verify stable, responsive Raspberry Pi operation during downloads.

The corrected source was cross-built on 2026-12-22 using the existing Buildx builder and loaded locally as `downfin:arm64-verification-20261222` (image ID `sha256:4a1cd3583fd0d12420743c2e2dda728488faaa304c5d3ee0b5b83cfe7e54b06c`). Docker reports Linux ARM64 and UID/GID 1000:1000. An emulated, network-isolated disposable container with fake credentials and temporary writable volumes returned HTTP 200 for `/login`. Its official ARM64 7-Zip 26.06 binary lists both RAR and RAR5 support. The Compose example passed configuration validation with placeholders. The new image’s Debian package inventory exactly matches the package versions reviewed on 2026-12-21. The refreshed RustSec audit passed with the existing `chrono` maintenance warning. Actual Raspberry Pi operation and live-service compatibility remain pending.

## 12. Outstanding verification and limitations

The user's actual Raspberry Pi, Jellyfin instance and premium 1fichier account remain to be verified using the deployment checklist in `README.md`. Large-file throughput, storage limits during competing external writes, and memory use with large solid archives still need on-device measurements. Local tests use small fixtures and storage admission checks without filling the development disk. Upstream security and maintenance advisories are tracked in Section 3.

On 2026-12-22, the user reported repeated `SQLITE_BUSY` (code 5, `database is locked`) exits on the Raspberry Pi after Downfin logged that it was ready. The deployed checkout was `7840833`, with `/home/theo/downfin/data` on the ext4 system filesystem (`/dev/mmcblk0p2`). The Compose restart policy starts the process again, and interrupted downloads restart from the beginning. A disposable local instance with fake credentials reproduced the same error and exit code 1 by holding a competing SQLite write transaction for just over the configured five-second busy timeout. The first recovery fix serialized database operations, deferred claims on contention and retried critical progress and state writes. A regression test held a competing write lock for 12 seconds throughout an active mock download, confirmed the login page remained available and verified a successful import with exactly one transfer. All 38 substantive tests (39 entries including the no-op browser demo), formatting and strict Clippy passed locally. The previous ARM64 image predates the lock recovery changes. The exact source of contention on the Raspberry Pi is still unconfirmed. Rebuild and verify on-device with an active download and check that the container restart count remains stable.

After the lock recovery rebuild, the user reported successful connection acquisitions taking two to 8.4 seconds. The shared writer connection made reads wait behind durable write operations, and downloading generated a synchronous progress update every second on the system disk. The latency fix separates read-only operations from the serialized writer, avoids empty write claims, and displays live progress from the staged bytes. The local regression now verifies that an authenticated dashboard responds during a 12-second write lock and shows the fully transferred file before the write to record download completion can commit. The idle-claim test also verifies that polling an empty stage completes during a competing write transaction. All 38 substantive tests, strict Clippy and formatting passed. Real on-device latency and disk utilization remain to be measured.

The user subsequently reported very poor Raspberry Pi responsiveness during a single active download. Live `vmstat` samples showed 75–99% I/O wait, 3–4 blocked processes and negligible ongoing swap activity. Docker reported low CPU usage for Downfin but `0B / 0B` memory for every container. The user confirmed 4 GB of RAM, so lower the default Downfin memory limit to 1 GiB and verify whether the memory cgroup controller is enabled. Raspberry Pi kernel maintainers describe the `cgroup_enable=memory` boot parameter required on recent Raspberry Pi OS kernels. See the [README resource controls](README.md#sharing-the-raspberry-pi-with-other-services) for verification. The evidence indicates a storage I/O bottleneck. A configurable aggregate bandwidth cap now paces staging writes across all active transfers, with 10 MB/s selected by the user as the initial setting. The local integration test verifies that two concurrent 1 MiB downloads at a shared 512 KiB/s limit complete no sooner than four seconds, with one successful transfer each. Retest the cap on-device and lower it if I/O wait and SSH responsiveness remain poor. The underlying device throughput and effective memory constraints still need verification.

The independent conformity review on 2026-12-21 and follow-up on 2026-12-22 identified sample-directory handling, metadata fallback and storage-priority issues. These have been corrected and verified by worker-level regression tests. See [CONFORMITY_REPORT.md](CONFORMITY_REPORT.md) for evidence and release verification.

| Topic | Current direction |
| --- | --- |
| Matching criteria | Exact compatible identity and remembered decisions are implemented. Refine the rules if additional real filenames expose ambiguities. |
| Archive processing | Interactive passwords and checksum-verified solid-archive batching are implemented. Verify throughput and extraction memory requirements on the Raspberry Pi. |
| Storage and throughput defaults | Three simultaneous main-disk downloads, exclusive archive extraction, at least 10 GB free on the main filesystem, a configurable 20 GB media HDD reserve, and a 10% archive expansion estimate. Tune using actual free capacity, network throughput, and media volume behavior. |
| Environment verification | The supplied Jellyfin configuration uses `/mnt/media`, published port `8096`, and UID/GID `1000:1000`. The user will verify their installed Jellyfin version, configured API base URL's reachability, filesystem type, live available space, and ARM64 deployment themselves. Agents use local simulated environments. |
| Deployment bind address and port | The Compose example defaults to host loopback port 8080. Set the intended LAN or VPN interface address in the user's configuration. |

## 13. Progress and decisions log

| Date | Progress |
| --- | --- |
| 2026-12-20 | Defined the application scope, target platform, Rust stack, archive formats, Jellyfin-only metadata, administrator login, and automatic versus manual identification workflow. |
| 2026-12-20 | Reviewed the existing Upfin project and identified its Jellyfin search, manual review, and naming behavior as references. Chose 7-Zip after discussing encrypted archives. |
| 2026-12-20 | Created this plan and agent guidance. Implementation has not started. No end-to-end integration has been verified against the user's Raspberry Pi, 1fichier account, or Jellyfin instance. |
| 2026-12-20 | Specified a dedicated download management dashboard with automatically updated progress and account-scoped jobs and history, using a shared background queue. |
| 2026-12-20 | Confirmed that the premium 1fichier API key is configured once per instance using the `FICHIER_API_KEY` environment variable and shared by all authenticated users. |
| 2026-12-20 | Received twelve representative filenames, typical movie and season sizes, the 1 TB storage capacity, and the existing Jellyfin Compose configuration. Added the filenames to the parser corpus and selected a separate Downfin Compose deployment with host networking for Jellyfin's loopback address. |
| 2026-12-20 | Revised the queue and interface to support concurrent downloads, exclusive archive extraction, storage reservations and automatic waiting for space, shared administrator-wide management, and visible retained failed downloads. Confirmed skip or explicit replace for duplicate media, standard username/password authentication, and restarting incomplete downloads on retry without pause/resume support. Removed the earlier per-account visibility, single-active-job, and Quick Connect proposals. |
| 2026-12-20 | Replaced the host-networking requirement with a required configurable `JELLYFIN_API_BASE_URL` matching Upfin. Recorded the current free-space snapshots of 40 GB on the main filesystem and 126 GB on `/media`. Confirmed that staging and extraction use the media drive, that 1fichier exposes the downloadable object's byte size, and that capacity must be remeasured as the user manually frees media storage. |
| 2026-12-20 | Changed all download and extraction staging to the faster main disk instead of the media HDD. Confirmed at least 10 GB must remain free on the main filesystem. Planned separate disk reservations, a proposed 10% margin above the archive size for the initial extracted-size estimate, and batched extraction and library publication to accommodate large season archives. |
| 2026-12-20 | Revised the storage layout to keep original downloads and partial transfers on the faster main disk while extracting archive contents to `/media/downloads` on the HDD. The extracted videos can be moved directly into the media library without an additional copy. Retained the 10 GB main-filesystem reserve, separate per-filesystem reservations, one active extractor, and the proposed 10% archive expansion estimate. The main-disk batch-extraction workaround is no longer needed. |
| 2026-12-20 | Established idiomatic and simple Rust as a coding requirement, recorded the exact Cargo build profiles and lint settings, and required reasoned lint exceptions and dependency security checks. |
| 2026-12-20 | Clarified that lint exceptions require substantive, case-specific justification. Convenience or reduced implementation effort alone is insufficient. |
| 2026-12-20 | Added development troubleshooting guidance requiring targeted, reversible investigation, preservation of the user's existing setup, and early communication and questions when difficult or risky setup failures require the user's help. |
| 2026-12-20 | Confirmed that submitted 1fichier file links can belong to other accounts, including friends' shared files. Restricted agent-run development and testing to local fake credentials, fixtures, and mock services. Actual Raspberry Pi deployment and live-service verification are performed by the user. |
| 2026-12-21 | Created nine linked HTML UX mockups with shared responsive CSS and fictional data for review before implementation. Checked local links, navigation, form markup, JavaScript syntax, and the metadata preview in a simulated DOM. Browser rendering and application milestones remain pending. |
| 2026-12-21 | Confirmed a dark-only interface requirement and converted all nine mockups to a shared dark palette, including native form controls. |
| 2026-12-21 | Completed Milestone 1 locally. Initialized the Rust crate with the required profiles and lints. Selected the Rust filename parser with supplementary rules, implemented reusable 7-Zip and HTTP integration modules, and passed all 20 tests plus formatting and Clippy. Recorded the RustSec maintenance warning for the parser's `chrono` dependency. The next milestone is the Axum application, configuration, SQLite persistence, administrator sessions and scheduler. Raspberry Pi and live-service tests remain pending. |
| 2026-12-21 | Implemented the Axum/Askama application, SQLite persistence, administrator sessions, durable background queue, storage-aware downloads and archive extraction, metadata identification and manual review, safe library publication and dark HTMX dashboard. Added Docker and Compose deployment files and instructions. The final suite passed 33 tests, strict Clippy and formatting. Confirmed desktop and mobile browser rendering and HTMX polling. Reviewed the final dependency graph and Debian runtime advisories. Built and smoke-tested the ARM64 image locally. The planned local implementation and verification milestones are complete; the user's Raspberry Pi and live-service verification remain pending. |
| 2026-12-21 | Added and launched the opt-in browser demo with generated fixtures and loopback mock services. A concurrent-import test exposed SQLite `SQLITE_BUSY_SNAPSHOT` (517) during media discovery. Starting that read/write transaction with `BEGIN IMMEDIATE` prevents stale snapshot upgrades. All 33 automated checks, formatting and strict Clippy passed after the fix. A separate disposable demo verified sign-in, seeded dashboard and history, three concurrent throttled transfers, live progress and cancellation. Shut down the interactive instance at the user's request and verified port closure and temporary directory cleanup. Reaudited the unchanged set of 256 locked packages. |
| 2026-12-21 | Independently audited the implementation against the plan. Reran 33 substantive tests, strict Clippy, formatting, Compose configuration validation and the cached RustSec audit successfully. Reproduced three conformity gaps with disposable tests and confirmed the existing local image is ARM64. Recorded further storage, progress and release-verification gaps in the conformity report and reopened affected checklist items. Application source was left unchanged for this review. |
| 2026-12-22 | Reviewed and pruned the conformity findings. Archive hard-link rejection already protects the untrusted input path. Further link-count checks in private staging are optional hardening. Stage status and per-item outcomes satisfy first-release processing visibility. Additional storage and extraction stress scenarios are follow-up coverage. Retained the identification and storage scheduling issues, the automatic storage-wait recovery check, and final ARM64 verification. Reran the archive link-rejection, reservation and interrupted-publication recovery, and reserve-floor tests successfully. |
| 2026-12-22 | Corrected nested sample and extras identification, local and confirmed metadata fallback with ambiguity checks, and priority handling for downloaded jobs competing for storage. Recomputed processing demand after identification and on restart, retained admissible demands while waiting for capacity, and tested automatic storage-wait recovery. All 37 substantive tests, strict Clippy, formatting and Compose validation passed. Refreshed the RustSec audit of 256 locked dependencies with zero known vulnerabilities and the existing parser-related `chrono` maintenance warning. Rebuilt and smoke-tested the final ARM64 image with fake credentials and isolated temporary volumes; the Debian package inventory matches the previously reviewed runtime. All local milestone items are complete. |
| 2026-12-22 | Investigated the user's reported SQLite crash/restart loop on the Raspberry Pi at `7840833`. Reproduced the exact fatal lock error locally, serialized database operations and added recovery for temporary database contention. Verified that an active mock transfer survives a 12-second competing write lock and still imports in one attempt. All 38 substantive tests, formatting and strict Clippy passed. Dependency versions are unchanged. Rebuilding the corrected image and confirming reliability on the Raspberry Pi remain pending. |
| 2026-12-22 | Investigated slow SQLite connection acquisition warnings from the Raspberry Pi after the recovery fix. Separated reads from the single writer using WAL, made idle job claims read-only, and replaced per-second download progress writes with staged-file measurements. Extended local regression checks for signed-in dashboard responsiveness and idle polling during write contention. All 38 substantive tests, formatting and strict Clippy passed. Rebuild and on-device latency measurements remain pending. |
| 2026-12-22 | Added configurable two-core CPU quota, lower CPU scheduling weight and optional swap limit in Compose to reduce interference with Jellyfin and other services. Retained the existing 2 GB memory limit and download concurrency setting. Documented optional host-specific disk throughput caps and concurrency tuning. Validated default and overridden Compose configurations locally. On-device resource usage remains unverified. |
| 2026-12-22 | Added a shared, configurable download staging rate limit after the user reported severe Raspberry Pi slowdown during downloads. Verified concurrent enforcement through the normal application worker path, ran all 39 substantive tests, formatting and strict Clippy, and validated the Compose setting. The user subsequently selected 10 MB/s aggregate and supplied measurements confirming high I/O wait with one download active. On-device responsiveness after limiting transfers remains unverified. |
| 2026-12-22 | The user confirmed 4 GB of RAM in their Raspberry Pi 5. Lowered the default container memory limit to 1 GiB and documented how to verify memory cgroup support and enable it on recent Raspberry Pi OS kernels if necessary. Actual controller availability and memory use with large archives remain unverified. |

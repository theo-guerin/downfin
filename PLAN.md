# Downfin project plan

Status: Planning  
Last updated: 2026-12-20

This document records the application's requirements, design decisions, implementation plan, and current progress. Keep it up to date as the project develops. The requirements reflect the discussions so far and the decisions still open are identified below.

## 1. Purpose

Downfin is a self-hosted web application that imports a user's personal movie and series collection from their premium 1fichier account into a Jellyfin media library.

The application should remove the manual steps of downloading large files, extracting archives, identifying the media, renaming it, and placing it in the appropriate directory. A user should be able to submit a link, leave the page, and return later to see the result or resolve any issue that requires their input.

### Target environment

- Raspberry Pi 5 running Docker, alongside an existing Jellyfin container.
- Access over the user's home network or VPN.
- One or more Jellyfin administrator accounts can operate Downfin.
- Existing library directories are accessible inside both containers at `/media/movies` and `/media/series`.
- Media titles and episode names use English metadata.

## 2. First release scope

| Feature | Expected behavior |
| --- | --- |
| Downloads | Accept a 1fichier file link and download using the instance's configured premium API key. |
| Direct videos | Import video files linked through 1fichier. |
| Archives | Import videos from single-file ZIP, RAR, and 7z archives, including videos in nested directories. |
| Encrypted archives | Ask the user for an archive password when required and resume processing after it is provided. |
| Identification | Parse each video filename, search Jellyfin for matching movies or series, and automatically import confident matches. |
| Manual review | Show suggested matches and allow the user to search again, enter metadata manually, or correct the proposed filename. |
| Organization | Import files using the agreed Jellyfin library naming conventions. |
| Authentication | Require a Jellyfin administrator account. |
| Job management | Provide a dedicated management dashboard for the signed-in Jellyfin account, with ongoing downloads, live progress, queued and waiting jobs, retry and cancellation, and import history. |

The initial design also supports pasting multiple links at once, with one active job at a time. Split archives are outside the first release because the user does not use them. External subtitles are unnecessary for this collection because they are embedded in the videos. Media files are preserved as supplied, including their container format, audio tracks, and embedded subtitles.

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
| Authentication | Jellyfin API with server-side sessions | Use existing Jellyfin administrator accounts. `tower-sessions` is a candidate for session handling. |
| Filename parsing | `parse-torrent-title` | First candidate for parsing generated and release-style names. Evaluate against real filenames before committing to it. |
| Archive extraction | 7-Zip (`7zz`) | Inspect and extract supported archives, including encrypted archives. |
| Logging | `tracing` and `tracing-subscriber` | Structured service logs and job diagnostics. |
| Deployment | Docker Compose | Deploy alongside the existing Jellyfin container on ARM64. |

Rust is the user's preferred language. GuessIt is a mature Python fallback if the selected Rust parser proves insufficient. The exact parser will be finalized after the filename evaluation.

Relevant references: [Axum](https://docs.rs/axum/latest/axum/), [Askama](https://docs.rs/askama/latest/askama/), [tower-sessions](https://docs.rs/tower-sessions/latest/tower_sessions/), [Rust filename parser](https://docs.rs/parse-torrent-title/latest/parse_torrent_title/), [GuessIt](https://guessit-io.github.io/guessit/api/), [7-Zip for Linux](https://www.7-zip.org/download.html).

## 4. Architecture

One Rust application serves the web interface and runs a background worker in the same process. SQLite stores jobs so downloading and processing can continue after the browser closes and recover after an application restart.

The worker performs network requests asynchronously. Archive processing and blocking filesystem operations use appropriate subprocesses or blocking tasks so the web interface remains responsive.

```mermaid
flowchart TD
    Browser[Browser] <--> Web[Axum web server]
    Web <--> DB[(SQLite)]
    Web <--> Jellyfin[Jellyfin API]
    Worker[Background worker] <--> DB
    Worker <--> Fichier[1fichier API and download servers]
    Worker <--> Jellyfin
    Worker <--> Staging[Private download and extraction directory]
    Worker --> Library[Movies and series directories]
    Library --> Jellyfin
```

Start with a single active job and a persistent queue. Jobs awaiting user interaction release the worker so other queued jobs can progress. Limit download, extraction, and metadata processing concurrency to suit the Raspberry Pi and its shared disk.

### Proposed application modules

| Module | Responsibility |
| --- | --- |
| `config` | Read and validate paths, credentials, network settings, and runtime limits. |
| `web` | HTTP handlers, HTML rendering, static assets, and progress views. |
| `auth` | Jellyfin sign-in, authorization, session management, and logout. |
| `db` | SQLite schema, migrations, and persistent queries. |
| `jobs` | Job queue, worker scheduling, state transitions, cancellation, and recovery. |
| `fichier` | 1fichier link validation, file details, premium download URL, and transfer management. |
| `archive` | Archive inspection, password handling, selective extraction, and archive error classification. |
| `media` | Filename parsing, media type, matching rules, validated metadata, and naming. |
| `jellyfin` | Typed requests and responses for authentication, metadata search, library lookup, episodes, and change notifications. |
| `importer` | Destination planning, conflict detection, file publication, and staging cleanup. |

These are proposed responsibilities. The implementation may adjust the module boundaries as concrete code develops.

## 5. End-to-end import workflow

```mermaid
flowchart TD
    A[Submit one or more 1fichier links] --> B[Queue job]
    B --> C[Resolve download URL]
    C --> D[Download to staging]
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
    J -->|Yes| K[Plan import and extract if needed]
    J -->|No| R[Manual review]
    R --> K
    K --> L{Destination conflict?}
    L -->|Yes| S[Manual conflict resolution]
    L -->|No| M[Publish complete video]
    S --> K
    M --> N[Notify Jellyfin]
    N --> O[Record result and clean up]
```

Each submitted link is represented by a job. Each eligible video discovered in a job is represented by an individual media item. A season archive can contain many media items, and matches are resolved independently. An archive containing 19 identified episodes and one ambiguous episode can import the 19 identified episodes immediately while the remaining episode waits for review.

### 5.1. Downloading

1. Validate and normalize the submitted link. Only supported 1fichier file URLs are accepted.
2. Obtain the filename and file size when available from the 1fichier API.
3. Check available staging storage and any configured job limits.
4. Request an authorized download URL with the instance's premium API key.
5. Stream the response into a job-owned partial file on disk in bounded chunks.
6. Publish the completed download to the job staging area after checking for a successful transfer and the expected size when provided.

Use the premium API endpoints for file information and download token generation. Handle provider errors, expired URLs, unavailable links, rate limits, timeouts, and transient network failures. Retry transient errors with bounded backoff. Resolve a fresh authorized URL when necessary. Resume a partial download when the server supports ranges and the response can be validated against the existing partial file. Restart the transfer safely when resume validation fails.

Each Downfin instance uses a single premium 1fichier API key supplied through the required `FICHIER_API_KEY` environment variable. All authenticated Jellyfin administrators' jobs use this shared credential. The signed-in account controls job ownership and visibility, independently of the premium 1fichier account used for downloading. Keep the key in server configuration and exclude it from per-user records, job records, and the web interface.

Verify the precise API contract and range behavior early against the user's premium access. The API-based workflow is demonstrated by the [rclone 1fichier backend](https://rclone.org/fichier/) and its [implementation](https://github.com/rclone/rclone/blob/master/backend/fichier/api.go).

### 5.2. Archive inspection and extraction

Use the 7-Zip command-line tool installed in the container. It supports the required archive formats and provides a Linux ARM64 build. Libarchive was considered, but its encryption limitations motivated the choice of 7-Zip. [7-Zip supported formats](https://www.7-zip.org/), [libarchive encryption limitations](https://github.com/libarchive/libarchive/issues/2516).

- Inspect the archive and enumerate its file entries, including nested directories.
- Select regular video entries based on supported extensions and archive entry types. Initial supported video extensions should cover common files such as `.mkv`, `.mp4`, `.avi`, `.mov`, `.m4v`, `.mpg`, `.mpeg`, `.ts`, and `.webm`, regardless of case.
- Ignore unrelated files such as text documents, artwork, and external subtitles. Treat ambiguous video extras or samples conservatively and show their outcome in the job details.
- Treat archive filenames and entry paths as untrusted input. Extract selected content to controlled staging paths rather than letting an archive determine library paths.
- Check declared uncompressed sizes, entry count, and available disk space. Enforce limits during extraction as well.
- Where practical, extract selected videos in a single pass so solid RAR and 7z archives are processed efficiently.
- For an encrypted archive, transition the job to `waiting_for_password`. Ask the user for a password and retry inspection or extraction with the existing downloaded archive. A rejected password returns the job to the same waiting state. Passwords must be excluded from persistent history and logs.
- Distinguish invalid or corrupt archives, unsupported formats, failed integrity checks, and insufficient disk space from a missing password whenever the extractor provides enough information.

Retain the archive or the required staged media until all its items have been imported, intentionally skipped, or discarded by the user. An interrupted or failed extraction must never be treated as a successful import. Determine the exact safe 7-Zip invocation and password input mechanism during the extraction milestone, including encrypted ZIP, RAR, and 7z tests.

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

The parser only supplies clues. Jellyfin metadata resolves the canonical identity. A missing year, unusual numbering, a generic filename, or conflicting parsing results may require manual review. Route multi-episode files, absolute episode numbering, and other uncommon forms to review when the parser cannot represent them accurately. Never discard an episode number silently.

Build a representative filename corpus during the first milestone. In particular, include the user's multilingual release-style tags, remakes with the same title, titles containing numbers, complete season packs, and filenames without years.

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

Include the parsed production year in the search when available. Model `Name`, `ProductionYear`, `ProviderIds`, `ImageUrl`, and `Overview` according to their API availability, handling absent optional values gracefully. Search results may refer to the same work through multiple providers. Use shared provider IDs to deduplicate them and preserve the selected identity.

Search an existing library first or otherwise reuse its confirmed matching record and path when the canonical identity is known. Search remote metadata if the title is unknown locally. Reuse a confirmed series match across episodes and retain confirmed mappings for future imports.

Jellyfin's episode-list endpoint requires an existing Jellyfin series ID and may not have every episode's name before import. When the episode name is available, use it for the filename. Otherwise produce the valid `Series Name - S05E01.mkv` form. Jellyfin will obtain episode metadata as it indexes the imported file, subject to its configured providers. An optional direct metadata provider can be discussed later if users require episode names before every import.

References: [Jellyfin remote search controller](https://github.com/jellyfin/jellyfin/blob/master/Jellyfin.Api/Controllers/ItemLookupController.cs), [search language handling](https://github.com/jellyfin/jellyfin/blob/master/MediaBrowser.Providers/Manager/ProviderManager.cs), [episode lookup](https://github.com/jellyfin/jellyfin/blob/master/Jellyfin.Api/Controllers/TvShowsController.cs), [library notifications](https://github.com/jellyfin/jellyfin/blob/master/Jellyfin.Api/Controllers/LibraryController.cs).

### 5.5. Automatic matching and manual review

Automatic import is appropriate only when the parsed media type and a single canonical candidate agree. Prefer stable provider IDs, confirmed mappings, or an exact normalized title match with a compatible year. Require the season and episode number for standard episode imports. When Jellyfin provides episode metadata, use it to validate the numbering. Avoid guessing solely from result order or popularity. Define the precise matching rules using the filename corpus and real Jellyfin search examples.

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

Check for an existing media identity and destination conflict before import, including files with a different video extension. Existing media must never be overwritten automatically. Pause for review when a conflict requires a decision. A policy for replacing or retaining multiple versions can be added if the user requests it.

Complete the video in a staging location before publishing it. Use a collision-safe atomic move on the same filesystem when possible. For cross-filesystem imports, write to a temporary file on the destination filesystem, verify the completed copy, and publish it atomically. Keep incomplete files outside the visible Jellyfin library or in a form that Jellyfin will ignore.

After the final file is published, record the imported path and notify Jellyfin through its library update API. A notification failure is recorded separately from file import failure, and can be retried without copying the media again. Successful imports remain successful even if Jellyfin's indexing takes additional time.

References: [Jellyfin movie naming](https://jellyfin.org/docs/general/server/media/movies/), [Jellyfin series naming](https://jellyfin.org/docs/general/server/media/shows/).

## 6. Job management and persistence

### Job states

| State | Meaning |
| --- | --- |
| Queued | The job is waiting for an available worker. |
| Resolving | Fetching file details and a premium download URL. |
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

An individual item should track its own identification and import outcome so jobs containing several videos can display partial success. Jobs waiting for a password or review yield the worker. They become eligible for background processing again when the user submits the required input.

### Persistence model

The initial SQLite schema should represent the following concepts. Final table and field names will be determined by the implementation.

| Record | Information |
| --- | --- |
| Job | Source link or normalized source identifier, creator's stable Jellyfin user ID, state, current step, stage progress, downloaded and total bytes, retry count, downloaded filename and size, timestamps, staging reference, and diagnostic message. |
| Media item | Job reference, original video name, archive entry reference when applicable, parsed metadata, selected metadata and provider IDs, optional manual edits, destination path, import state, and error or skip reason. |
| Confirmed match | Normalized search identity or alias, media type, optional year, provider IDs, and selected canonical title. |
| Session | Server-side session data needed to authorize the current Jellyfin administrator. |

Use the authenticated Jellyfin user ID to associate each job with the account that submitted it. Job ownership persists across browser sessions and application restarts. The worker and its queue are shared across accounts, so a busy worker can be indicated even when the current account has no active download. Use migrations and short database transactions. Write progress at a reasonable interval and persist important stage transitions. Avoid holding a transaction open during network requests or long file operations.

### Recovery and cancellation

- Persist job state independently of the browser session.
- Resume or requeue interrupted work when the service restarts, using completed staged artifacts where valid.
- Coordinate database state with file publication so a restart between moving a video and saving its outcome can be reconciled safely. Record publication intent and identify the expected file before attempting the final move.
- Recheck file existence and staged artifacts on retries. Successfully imported items should not be downloaded or imported a second time unnecessarily.
- Cancel active work cooperatively and terminate the extraction subprocess when required. Reconcile any previous successful item imports and present their actual outcomes.
- Clean up completed jobs' temporary files and job-owned artefacts. Retain recoverable data for pending or failed items until the user retries, skips, or discards it.
- Distinguish duplicate active links and existing media conflicts from unexpected failures.

## 7. Web interface

Build a responsive server-rendered interface that works well on desktop and phone browsers.

### Login

- Jellyfin username and password sign-in.
- Clear feedback for incorrect credentials or an account lacking administrator permissions.
- Logout from the Downfin session.
- Jellyfin Quick Connect is a candidate additional login method if enabled on the server.

### Download management dashboard

This is the main signed-in application view. It lists the jobs belonging to the current Jellyfin account, with an at-a-glance overview of ongoing work and controls to manage individual downloads. The view and its progress requests are scoped to that account on the server.

- Form for submitting one or several 1fichier links.
- Active jobs showing the source filename or identified media title, current processing stage, elapsed time, progress bar, downloaded and total size, transfer speed, and estimated time remaining when enough information is available.
- Queued jobs with their queue position or an indication that the shared worker is busy.
- Jobs awaiting a password or manual review, with the action needed to continue clearly visible.
- A summary of the number of items found, identified, imported, or awaiting review for jobs containing multiple videos.
- Links to job details and manual review, plus retry and cancel controls where applicable.
- Access to completed, failed, and cancelled jobs through the account's history.

Refresh active job status and progress automatically without a full page reload. Opening another browser tab, signing out, or returning to the management view later must preserve visibility into the account's ongoing work. A separate cross-account administrator view is an open design decision if management of other administrators' jobs becomes necessary.

### Job details and review

- Source filename, current status, and step progress.
- Individual discovered videos and their identification or import outcomes.
- Password prompt when required by an archive.
- Metadata search results, manual editing, destination preview, and conflict resolution.
- Diagnostics understandable by the administrator, including what failed, which file is affected, and whether a retry is possible.

### History

- Completed, failed, cancelled, and partially successful jobs for the signed-in account.
- Imported media and destination paths.
- Retrying or discarding retained staged work where appropriate.

### Progress reporting

Start with periodic HTMX polling because precise real-time progress is unnecessary for every stage. Report progress according to the stage's available information.

| Stage | Example |
| --- | --- |
| Downloading | 65% · 2.6 / 4 GB · 12 MB/s · approximately 2 minutes remaining |
| Inspecting | 12 videos found |
| Identifying | 8 / 12 videos identified |
| Extracting | 5 / 12 videos extracted, or an indeterminate indicator |
| Importing | 10 / 12 videos imported |
| Waiting | Action required: archive password or media identification |
| Completed | 12 videos imported |

If a total is unknown, show bytes transferred, elapsed time, or an indeterminate progress indicator. Display the stage accurately instead of fabricating percentages. Job progress continues independently of client connections.

## 8. Authentication and security

### Jellyfin administrator authentication

Use the existing Jellyfin account and authorization model. Submit sign-in credentials to the configured Jellyfin server with `POST /Users/AuthenticateByName`. The authentication response supplies an access token and user data. Require `User.Policy.IsAdministrator` to be true and the account to be enabled before creating a Downfin session.

Keep the Jellyfin access token server-side and issue a Downfin session cookie. Verify administrator authorization on protected routes and periodically revalidate the account with Jellyfin, including before privileged actions when required. Invalidate the local session on logout or when Jellyfin reports the token or user is invalid. All state-changing routes require authenticated administrator access and CSRF protection. Check the owning Jellyfin user ID for account-scoped job listings, individual job details, progress requests, and management actions.

The Jellyfin API key used for background metadata requests and notifications is separate from individual administrator login tokens. This allows queued imports to continue after the originating user logs out. Never persist Jellyfin passwords and never expose either service API key to the browser. Apply login attempt throttling and avoid reporting credential or token contents in diagnostics.

Jellyfin and Downfin can communicate over HTTP using the private Docker network, for example `http://jellyfin:8096`. Downfin supports the intended local-network and VPN deployment. For browser access, HTTPS or an encrypted VPN is preferable because plain HTTP does not encrypt credentials or session cookies on the network. HTTPS termination can be provided externally when configured. Use appropriate cookie security settings for the actual deployment.

References: [Jellyfin authentication controller](https://github.com/jellyfin/jellyfin/blob/master/Jellyfin.Api/Controllers/UserController.cs), [authentication result](https://typescript-sdk.jellyfin.org/interfaces/generated-client.AuthenticationResult.html), [user policy](https://typescript-sdk.jellyfin.org/interfaces/generated-client.UserPolicy.html), [Jellyfin Quick Connect](https://jellyfin.org/docs/general/server/quick-connect/), [Docker Compose networking](https://docs.docker.com/compose/how-tos/networking/).

### Downloads, archives, and filesystem safety

- Validate pasted links against the supported 1fichier URL format and call a fixed, configured 1fichier API endpoint. Validate download destinations and redirects, restricting the download client to legitimate provider destinations and rejecting internal network addresses. Keep the separately configured Jellyfin client scoped to the user's Jellyfin instance.
- Keep API tokens and archive passwords out of logs, query strings, and frontend responses. Supply archive passwords to the extractor using a suitable secret-safe mechanism where supported and clear them when no longer needed.
- Treat archive entry paths, provider metadata, and manually edited names as untrusted. Reject path traversal, absolute paths outside staging, symbolic links, hard links, and special files. Only publish validated regular video files.
- Run the container and extraction subprocess without root privileges, with only the necessary writable volumes. Invoke the extractor through explicit argument handling rather than a shell.
- Respect disk, memory, and processing limits. Validate entry sizes and extraction progress to address oversized or malicious archives.
- Make cleanup operations job-scoped and ensure resulting paths remain within the owned staging area. Never use an imported media title or archive path as an unrestricted deletion target.

Reference for network input handling: [OWASP SSRF prevention](https://cheatsheetseries.owasp.org/cheatsheets/Server_Side_Request_Forgery_Prevention_Cheat_Sheet.html).

## 9. Configuration and deployment

Downfin should be distributed as an ARM64-compatible Docker image. Place it on a Docker network shared with the existing Jellyfin container, and give both containers access to the same underlying media files. Downfin needs write access to its library and staging directories and Jellyfin needs access to its library files. Align container user and group permissions with the existing media storage.

The proposed default container filesystem layout keeps application data and media in dedicated directories.

```text
/data/                         Persistent SQLite database and application state
/media/movies/                 Movie library
/media/series/                 Series library
/media/downloads/              Private temporary downloads and extraction staging
```

The staging directory must be outside Jellyfin's indexed movie and series roots. Ideally staging and library directories share one filesystem to avoid copying large files unnecessarily. Verify this against the real host volume layout during deployment.

The following configuration variables are proposed. Their final naming will be determined during implementation.

| Setting | Example or purpose |
| --- | --- |
| `JELLYFIN_BASE_URL` | `http://jellyfin:8096` |
| `JELLYFIN_API_KEY` | Server-side Jellyfin service credential. |
| `FICHIER_API_KEY` | Required 1fichier premium API key, shared across all users of the instance. |
| `MOVIES_DIR` | `/media/movies` |
| `SERIES_DIR` | `/media/series` |
| `DOWNLOADS_DIR` | `/media/downloads` |
| `DATA_DIR` | `/data` |
| `LISTEN_ADDRESS` | Container HTTP bind address. |
| `METADATA_LANGUAGE` | `en` |
| `MAX_ACTIVE_JOBS` | `1`, initially. |

Allow appropriate settings for retry limits, available-disk-space reserve, extraction limits, and timeouts. Store real credentials in deployment secrets or a protected environment configuration excluded from version control. Provide an example configuration containing placeholders, and document initial setup, Docker networking, volume mounts, and permissions.

Publish the web port only as appropriate for the user's LAN and VPN setup. The project requires no public Internet exposure or additional database service. Outbound Internet connectivity is required for 1fichier downloads and Jellyfin's remote metadata providers.

## 10. Verification strategy

Use small generated fixtures and mocked HTTP responses for repeatable automated verification. Real media files and secrets should stay outside the repository. Tests should exercise the following behaviors.

- Common and ambiguous filenames, including the user's example, release years, and episode numbering.
- Canonical naming and sanitization, path containment, and provider-ID matching.
- ZIP, RAR, and 7z inspection and extraction, including password-required, incorrect password, nested paths, corrupt archives, and unsafe entries.
- HTTP download streaming, interrupted transfers, resume validation, token refresh, rate limits, and clean error handling.
- Jellyfin administrator authentication and rejection of ordinary users, expired sessions, unauthorized state changes, and requests targeting another account's jobs through account-scoped routes.
- Multiple videos in one job, partial import success, manual metadata edits, and password and review states that release the worker.
- Existing media conflicts, disk exhaustion, interrupted publication, and recovery without overwriting existing files.
- Account-scoped download dashboard and browser progress display, manual review, and operation after the browser is closed.

Validate the complete path on the Raspberry Pi with small, authorized sample archives and direct video links when the necessary credentials and test files are available. Confirm that Jellyfin recognizes the final files, existing media is preserved, and restart recovery works. Record which integration tests have been performed in the progress section.

## 11. Implementation milestones

Work in dependency order, keeping this checklist current and recording significant design changes. The first milestone reduces uncertainty in the external integrations before building the full application.

### Milestone 1 – Technical validation

- [ ] Establish a representative filename corpus and evaluate `parse-torrent-title`, including the supplied example and difficult cases.
- [ ] Decide whether the Rust parser needs supplementary rules or a different parser based on that evaluation.
- [ ] Verify 7-Zip inspection, extraction, and password handling for ZIP, RAR, and 7z using small test archives.
- [ ] Verify 1fichier premium file details, download authorization, and resumable transfer behavior.
- [ ] Verify the installed Jellyfin version's remote search, local lookup, administrator login, episode lookup, and library notification behavior.

### Milestone 2 – Application foundation

- [ ] Create the Rust application, Axum server, Askama templates, configuration, and logging.
- [ ] Add SQLite migrations and persistent job, item, match, and session records.
- [ ] Implement Jellyfin administrator authentication, authorization, and session lifecycle.
- [ ] Implement the background worker and durable job queue.

### Milestone 3 – Downloads and archive handling

- [ ] Implement 1fichier URL validation, premium API integration, and streaming downloads.
- [ ] Add progress, retry, and supported transfer resume behavior.
- [ ] Implement video detection, archive inspection, and safe selective extraction.
- [ ] Implement archive password requests and resumable processing after user input.
- [ ] Add staging and disk-space management.

### Milestone 4 – Media identification and import

- [ ] Implement filename parsing and structured movie and episode metadata.
- [ ] Implement Jellyfin remote and existing-library searches.
- [ ] Apply conservative matching, provider ID tracking, and remembered decisions.
- [ ] Implement manual search, metadata editing, and destination previews.
- [ ] Implement library paths, safe file publication, conflict handling, notifications, and cleanup.

### Milestone 5 – Web interface and reliability

- [ ] Build login, the account-scoped download management dashboard, job details, automatically updating progress, and history.
- [ ] Expose archive password, identification review, and conflict resolution actions.
- [ ] Add cancellation, retry, partial success display, and restart recovery.
- [ ] Verify representative workflows and relevant failure scenarios.

### Milestone 6 – Packaging and deployment

- [ ] Create the Docker image, Compose example, and configuration documentation.
- [ ] Build and verify the image for ARM64.
- [ ] Test the complete import workflow against Jellyfin and confirm filesystem permissions on the Raspberry Pi.
- [ ] Record known limitations and outstanding work.

## 12. Outstanding decisions

These details can be finalized as their relevant implementation milestone begins.

| Topic | Current direction |
| --- | --- |
| Filename parser | Prefer the Rust candidate. Validate accuracy before choosing supplemental rules or GuessIt. |
| Matching criteria | Conservative automatic import, with review for uncertainty. Establish precise rules from representative results. |
| Archive passwords | 7-Zip extraction with an interactive job password prompt. Verify safe password submission and supported encryption modes. |
| Unusual TV numbering | Review uncertain files. Define support for multi-episode and absolute-number filenames based on the actual media collection. |
| Host paths, user/group, and network | User's existing Docker setup determines the final host volume mounts and network name. |
| Quick Connect | Candidate convenience feature, depending on the installed Jellyfin version and configuration. |
| Duplicate media | Never overwrite automatically. An explicit replacement or multi-version workflow can be decided later. |
| Cross-account job management | Each signed-in account sees its own jobs. Decide whether an additional administrator-wide management view is needed. |
| Retention and resource limits | Select sensible operational defaults after observing storage capacity and representative archive sizes. |

## 13. Progress and decisions log

| Date | Progress |
| --- | --- |
| 2026-12-20 | Defined the application scope, target platform, Rust stack, archive formats, Jellyfin-only metadata, administrator login, and automatic versus manual identification workflow. |
| 2026-12-20 | Reviewed the existing Upfin project and identified its Jellyfin search, manual review, and naming behavior as references. Chose 7-Zip after discussing encrypted archives. |
| 2026-12-20 | Created this plan and agent guidance. Implementation has not started. No end-to-end integration has been verified against the user's Raspberry Pi, 1fichier account, or Jellyfin instance. |
| 2026-12-20 | Specified a dedicated download management dashboard with automatically updated progress and account-scoped jobs and history, using a shared background queue. |
| 2026-12-20 | Confirmed that the premium 1fichier API key is configured once per instance using the `FICHIER_API_KEY` environment variable and shared by all authenticated users. |

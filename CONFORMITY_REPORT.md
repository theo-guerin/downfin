# Downfin first-release conformity report

**Audit date** 21 December 2026  
**Scope** Current working tree compared with `PLAN.md`  
**Verdict** Core functionality is implemented. Full local conformity and final release verification remain incomplete.

The application has all the major architectural components and a working locally tested import pipeline. The existing automated suite passed in full. An independent review of the requirements, implementation and tests identified several cases that still need correction, together with gaps in verification. The Pi and live-service checks were already outstanding under the plan.

## Milestone assessment

| Milestone | Assessment | Evidence and remaining work |
| --- | --- | --- |
| 1. Technical validation | Complete locally | All twelve supplied filenames pass. Official 7-Zip passes the ZIP, RAR4, RAR5 and 7z fixture tests. Provider and Jellyfin client contract tests pass with mocks. |
| 2. Application foundation | Complete locally | Rust, Axum, Tokio, Askama, SQLx/SQLite, HTMX and the planned modules are present. Cargo profiles and lint values match the plan. Job states, independent worker limits, shared administrator sessions, migrations and state-directory locking are implemented. |
| 3. Downloads and archives | Mostly conforming | Premium API requests, streaming, retries, password entry, selective extraction and storage accounting are implemented. Archive directory hints and inspection-time capacity handling need attention. |
| 4. Identification and import | Mostly conforming | Matching, metadata editing, previews, canonical paths, duplicate decisions, publication recovery and notifications exist. Local-match fallback and hard-link rejection have confirmed gaps. |
| 5. Web interface and reliability | Mostly conforming | Dark responsive views, shared queue, history, polling, review, retry, cancellation and staging discard are implemented. Processing progress and several failure/recovery cases need additional coverage. |
| 6. Packaging and deployment | Partly verified | Compose and deployment documentation exist. A prior ARM64 image is present locally and its metadata was checked. The image predates the final transaction fix. Latest-source ARM64 and actual Raspberry Pi verification remain outstanding. |

## Confirmed functional deviations

Severity reflects practical consequences for the planned deployment.

### 1. Nested samples and extras can be automatically imported — medium

The plan (§5.2) requires conservative handling of video extras and samples. Archive entries are enumerated with their complete paths, but the worker sends only the last path component to filename identification. The filename parser checks for words such as `sample`, `trailer`, `featurette` and `extras` in the filename itself.

A disposable ZIP containing `Samples/Example.2021.mkv` was inspected using the project's actual 7-Zip integration. Passing its basename through the same parser and automatic matching function used by the worker produced a confident movie match with no review reason. A sample with an ordinary media filename could therefore be imported as the movie or compete with the intended full video.

Relevant implementation: `src/jobs.rs:496`, `src/jobs.rs:548`, `src/media.rs:167`.

Completion requires preserving relevant directory hints during identification and routing these ambiguous entries to review. A worker-level regression scenario should cover an ordinary movie and a nested sample together.

### 2. Remote metadata failure discards known local candidates — medium

The plan (§5.4) calls for reusing an existing library record or confirmed mapping when the identity is known. The implementation searches the local library and subsequently always requests remote metadata. If the remote request fails, the whole search returns an error. The worker enters manual review before consulting remembered matches.

A local fake Jellyfin server returned a valid exact movie match from `/Items` and HTTP 503 from `/Items/RemoteSearch/Movie`. The audit reproduced the failed combined search and loss of the local candidate.

Relevant implementation: `src/identify.rs:264`, `src/identify.rs:297`, `src/jobs.rs:568`, `src/jobs.rs:630`.

Completion requires using confirmed identities and sufficiently confident local results in the intended cases, preserving ambiguity safeguards, and handling remote lookup errors without discarding useful local information.

### 3. Filesystem validation accepts hard links — medium, limited exposure

The plan (§8) requires rejecting hard links and other unsafe file types. Archive listing validation rejects declared hard-link entries, and filesystem publication checks reject symbolic links and special files. However, the staged-file completeness check and importer's `FileVersion` validation accept any regular file of the expected size without checking its link count.

A disposable fixture with two filesystem hard links to the same inode passed `FileVersion::at()` validation. The importer uses the same metadata validation internally. Job directories are private, which reduces exposure. The audit established the validation gap, not an archive-based exploit or a live-service compromise.

Relevant implementation: `src/staging.rs:75`, `src/importer.rs:271`, `src/importer.rs:563`, `src/archive.rs:507`.

Completion requires applying the planned hard-link restriction to relevant staged and publication files and verifying that such files are rejected safely.

## Other conformity and verification gaps

| Priority | Finding | Evidence and consequences |
| --- | --- | --- |
| Medium | Inspection-time storage reservations | The plan (§§5.1 and 6) calls for adjusting the provisional HDD reservation to actual archive entry sizes and prioritizing already downloaded work. If the larger inspection reservation cannot be granted, the worker preserves the old estimate and proceeds to identification. Exact capacity is checked again before extraction, so bounded writers remain protected. During the intervening stage, other admissions may consume capacity needed by already downloaded work. The desired behavior under competing admissions needs clarification in the implementation and a regression check. `src/jobs.rs:515`, `src/storage.rs:135`, `src/jobs.rs:747`. |
| Low | Incomplete processing progress | The plan (§7) includes a count of identified items and an extraction count or indeterminate indicator. The dashboard renders total/imported/review counts and the current job status. The only progress bar is for network downloads. Job detail lists individual item outcomes. The identification count and extraction indicator specified in the plan are absent. `src/web.rs:536`, `src/web.rs:571`, `templates/job_row.html:7`, `templates/job_live.html:38`. |
| Medium | Final ARM64 image pending | The local image `downfin:arm64-verification-20261221` exists and reports `linux/arm64`, user `1000:1000`. The plan records that it was built before the SQLite `BEGIN IMMEDIATE` repair. The current source still needs its own ARM64 build and smoke test. `PLAN.md`, milestone 6; `src/db.rs:727`. |

### Remaining tests from the verification strategy

The existing tests cover the normal workflows and several important failures. Section 10 also specifies scenarios that the current evidence does not fully establish.

- Automatic restart of a storage-waiting job when capacity becomes available. The integration test uses a job too large to fit and verifies that other work continues. The reservation unit test verifies that releasing an allocation permits a subsequent reservation. A full scheduler transition from waiting to completed is still needed. `src/app_tests.rs:767`, `src/app_tests.rs:979`.
- Separate main and media filesystem reservations under realistic competing writer pressure, along with disk-full handling during a write or confirmed replacement. The current host uses separate devices for `target` and `/tmp`, and cross-filesystem imports run in integration tests. Physical disk exhaustion and concurrent external writes have not been simulated. The reserve-floor test uses admission checks. `src/app_tests.rs:393`, `src/app_tests.rs:1242`.
- Exclusive extraction under simultaneous archive workloads and extraction-slot release during password or review waiting. The scheduler uses a single extraction `JoinSet` slot and the encrypted archive test covers partial success, but the suite lacks a dedicated competing-archives scenario verifying those limits throughout execution. `src/jobs.rs:203`, `src/app_tests.rs:844`.
- The three targeted reproductions above should become regression tests when the corresponding code is corrected. Temporary audit tests were removed after the reproductions.

## Verification performed in this audit

| Check | Result |
| --- | --- |
| `cargo fmt --all -- --check` | Pass |
| `CCACHE_DISABLE=1 cargo clippy --locked --offline --all-targets -- -D warnings` | Pass |
| `SEVEN_ZIP=... cargo test --locked --offline -- --include-ignored` | 33 substantive tests passed, zero failures. Cargo also counted the opt-in browser demo's no-op invocation, for a total of 34 test entries. |
| Three temporary audit reproductions | All reproduced the reported behavior using local mock services and generated files. |
| `docker compose --env-file .env.example config --quiet` | Pass with the example placeholders. |
| Existing ARM64 image metadata | Confirmed Linux ARM64 and user 1000:1000. Image ID `sha256:daf8af5f8512934f439348e80229c9ad0b3d5b728ae986168f8a538a60f50993`. |
| Official AMD64 7-Zip used for tests | Version 26.06. The retained upstream download's SHA-256 matches the expected build checksum. |
| `cargo audit` using cached RustSec data | Scanned 256 locked dependencies against 1,673 cached advisories. Zero known vulnerabilities in that data, with one recorded maintenance warning for `chrono` 0.4.46 (RUSTSEC-2026-0543). No fresh database fetch or yanked-crate check was performed during this audit. |
| `git diff --check` | Pass |

The first test attempt was denied permission to bind mock HTTP servers to loopback. The same suite passed with the required local socket permission. The earlier browser smoke test and online dependency and Debian runtime review are recorded in the plan. The browser rendering and online checks were not repeated during this audit.

## Raspberry Pi and live-service verification

The remaining real-environment checks belong to the user as specified by `AGENTS.md` and the plan. The existing deployment checklist in `README.md` covers the following.

- Actual Pi filesystem mounts, UID/GID, available capacity, LAN/VPN access and administrator authentication.
- Real premium download links, including files shared from another 1fichier account.
- Jellyfin API compatibility with the user's installed version, real media metadata resolution and indexing.
- Representative direct videos and encrypted archives, duplicate preservation, memory usage, throughput and recovery across a restart.

No live services were contacted during this audit.

## Conclusion

The previous agent's claim of a completed core implementation and passing local tests is supported. A claim of full conformity would be premature. Correct the confirmed identification and filesystem issues, close the specified storage and processing-progress gaps, verify the remaining local scenarios, and rebuild and verify the final ARM64 image. The user's on-device checklist can then establish deployment readiness.

The audit updates the living plan and its milestone status. Application source code was left unchanged.

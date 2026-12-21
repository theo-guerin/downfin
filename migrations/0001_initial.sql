CREATE TABLE jobs (
    id BLOB PRIMARY KEY NOT NULL,
    source_url TEXT NOT NULL,
    submitter_id BLOB NOT NULL,
    submitter_name TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN (
        'queued', 'resolving', 'waiting_for_space', 'downloading', 'inspecting',
        'identifying', 'extracting', 'importing', 'waiting_for_password',
        'needs_review', 'completed', 'failed', 'cancelled'
    )),
    step TEXT NOT NULL CHECK (step IN ('download', 'inspect', 'identify', 'extract', 'import')),
    filename TEXT,
    download_size INTEGER CHECK (download_size > 0),
    downloaded_bytes INTEGER NOT NULL DEFAULT 0 CHECK (downloaded_bytes >= 0),
    media_bytes INTEGER NOT NULL DEFAULT 0 CHECK (media_bytes >= 0),
    download_attempts INTEGER NOT NULL DEFAULT 0 CHECK (download_attempts >= 0),
    detail TEXT,
    cancel_requested BOOLEAN NOT NULL DEFAULT FALSE,
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    updated_at INTEGER NOT NULL DEFAULT (unixepoch()),
    available_at INTEGER NOT NULL DEFAULT (unixepoch()),
    download_started_at INTEGER,
    staged BOOLEAN NOT NULL DEFAULT FALSE,
    staging_discarded BOOLEAN NOT NULL DEFAULT FALSE
);

CREATE UNIQUE INDEX jobs_active_source ON jobs(source_url)
WHERE state NOT IN ('completed', 'failed', 'cancelled');
CREATE INDEX jobs_queue ON jobs(step, state, available_at, created_at);

CREATE TABLE media_items (
    id BLOB PRIMARY KEY NOT NULL,
    job_id BLOB NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    source_key TEXT NOT NULL,
    filename TEXT NOT NULL,
    entry_path TEXT,
    size INTEGER NOT NULL CHECK (size > 0),
    state TEXT NOT NULL DEFAULT 'pending' CHECK (state IN (
        'pending', 'needs_review', 'ready', 'conflict', 'publishing', 'imported', 'skipped'
    )),
    parsed TEXT,
    candidates TEXT,
    selected TEXT,
    destination TEXT,
    detail TEXT,
    conflict TEXT,
    replacement TEXT,
    decided_by BLOB,
    publication TEXT,
    notification_pending BOOLEAN NOT NULL DEFAULT FALSE,
    UNIQUE (job_id, source_key)
);
CREATE INDEX media_items_job ON media_items(job_id);

CREATE TABLE confirmed_matches (
    kind TEXT NOT NULL CHECK (kind IN ('movie', 'episode')),
    normalized_title TEXT NOT NULL,
    year INTEGER NOT NULL DEFAULT 0,
    identity TEXT NOT NULL,
    PRIMARY KEY (kind, normalized_title, year)
);

CREATE TABLE sessions (
    id BLOB PRIMARY KEY NOT NULL,
    csrf BLOB NOT NULL,
    user_id BLOB NOT NULL,
    username TEXT NOT NULL,
    token TEXT NOT NULL,
    expires_at INTEGER NOT NULL,
    validated_at INTEGER NOT NULL DEFAULT (unixepoch())
);
CREATE INDEX sessions_expiry ON sessions(expires_at);

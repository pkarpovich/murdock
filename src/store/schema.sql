CREATE TABLE jobs (
    row INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    request TEXT NOT NULL,
    priority INTEGER NOT NULL,
    state TEXT NOT NULL CHECK (
        state IN ('queued', 'running', 'waiting', 'done', 'failed', 'cancelled')
    ),
    error TEXT,
    utterances TEXT,
    waiting_since INTEGER,
    retry_at INTEGER,
    retry_delay INTEGER,
    created_at INTEGER NOT NULL,
    ended_at INTEGER,
    deleted_at INTEGER
) STRICT;

CREATE INDEX jobs_open ON jobs (priority, row) WHERE ended_at IS NULL;

CREATE TABLE tracks (
    row INTEGER PRIMARY KEY,
    job INTEGER NOT NULL REFERENCES jobs (row),
    number INTEGER NOT NULL,
    samples INTEGER NOT NULL,
    spans TEXT,
    turns TEXT,
    attempts INTEGER NOT NULL DEFAULT 0,
    UNIQUE (job, number)
) STRICT;

CREATE TABLE segments (
    row INTEGER PRIMARY KEY,
    track INTEGER NOT NULL REFERENCES tracks (row),
    purpose TEXT NOT NULL CHECK (purpose IN ('detect', 'recognize')),
    model TEXT NOT NULL,
    language TEXT,
    first_sample INTEGER NOT NULL,
    end_sample INTEGER NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    words TEXT,
    UNIQUE (track, purpose, first_sample)
) STRICT;

CREATE TABLE events (
    row INTEGER PRIMARY KEY,
    message_id TEXT NOT NULL UNIQUE,
    job INTEGER REFERENCES jobs (row),
    body TEXT NOT NULL,
    sent_at INTEGER
) STRICT;

CREATE INDEX events_unsent ON events (row) WHERE sent_at IS NULL;

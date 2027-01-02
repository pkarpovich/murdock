use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::models::{Language, ModelName};
use crate::request::{JobId, Order, Priority};
use crate::speech::{Span, Turn, Utterance, Word};

const SCHEMA: &str = include_str!("schema.sql");
const SCHEMA_VERSION: i64 = 2;
/// Version 1 had one field for the channels and the voices, and senko was its only speaker model.
/// A job by channel that has no tracks yet loses its speakers, because channels are always mixed now.
const FROM_VERSION_1: &str = "
    UPDATE jobs SET request = json_remove(
        json_set(
            request,
            '$.speaker_model',
            CASE request ->> '$.speakers' WHEN 'voice' THEN 'senko' END
        ),
        '$.speakers'
    )";
const FIRST_RETRY: Duration = Duration::from_mins(1);
const LONGEST_RETRY: Duration = Duration::from_mins(30);
const WAITING_LIMIT: Duration = Duration::from_hours(24);
const EVENT_ERROR_BYTES: usize = 4 * 1024;
const JOB_COLUMNS: &str =
    "row, id, request, state, error, created_at, ended_at, deleted_at IS NOT NULL";

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
    #[error("a stored value is not valid: {0}")]
    Json(#[from] serde_json::Error),
    #[error("the directory `{path}` could not be made")]
    Directory {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("the database has the schema version {0}, this murdock knows {SCHEMA_VERSION}")]
    Version(i64),
    #[error("the job {job} is {from}, it cannot become {to}")]
    Transition {
        job: JobRow,
        from: &'static str,
        to: &'static str,
    },
    #[error("the job {0} does not exist")]
    NoJob(JobRow),
    #[error("the database task ended early")]
    Interrupted,
}

/// Milliseconds since the Unix epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Timestamp(pub i64);

impl Timestamp {
    #[must_use]
    pub fn now() -> Self {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(elapsed) => Self(millis(elapsed)),
            Err(_) => Self(0),
        }
    }

    #[must_use]
    pub fn after(self, wait: Duration) -> Self {
        Self(self.0.saturating_add(millis(wait)))
    }
}

fn millis(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

macro_rules! row_number {
    ($($name:ident),+) => {$(
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(pub i64);

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                self.0.fmt(f)
            }
        }
    )+};
}

row_number!(JobRow, TrackRow, SegmentRow, EventRow);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Queued,
    Running,
    Waiting,
    Done,
    Failed,
    Cancelled,
}

impl State {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    fn parse(text: &str) -> rusqlite::Result<Self> {
        for state in [
            Self::Queued,
            Self::Running,
            Self::Waiting,
            Self::Done,
            Self::Failed,
            Self::Cancelled,
        ] {
            if state.as_str() == text {
                return Ok(state);
            }
        }
        Err(rusqlite::Error::InvalidQuery)
    }

    fn may_become(self, next: Self) -> bool {
        match (self, next) {
            (Self::Queued, Self::Running | Self::Cancelled)
            | (
                Self::Running,
                Self::Queued | Self::Waiting | Self::Done | Self::Failed | Self::Cancelled,
            )
            | (Self::Waiting, Self::Queued | Self::Cancelled) => true,
            (
                Self::Queued
                | Self::Running
                | Self::Waiting
                | Self::Done
                | Self::Failed
                | Self::Cancelled,
                Self::Queued
                | Self::Running
                | Self::Waiting
                | Self::Done
                | Self::Failed
                | Self::Cancelled,
            ) => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Existence {
    Present,
    Deleted,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    pub row: JobRow,
    pub order: Order,
    pub state: State,
    pub error: Option<String>,
    pub created_at: Timestamp,
    pub ended_at: Option<Timestamp>,
    pub existence: Existence,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Inserted {
    New(JobRow),
    Existing(Box<Job>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    Detect,
    Recognize,
}

impl Purpose {
    fn as_str(self) -> &'static str {
        match self {
            Self::Detect => "detect",
            Self::Recognize => "recognize",
        }
    }
}

/// A part of a track, in samples. A silent one is made with no words and never goes to a model.
#[derive(Debug, Clone, PartialEq)]
pub struct NewSegment {
    pub purpose: Purpose,
    pub model: ModelName,
    pub language: Option<Language>,
    pub start: u64,
    pub end: u64,
    pub words: Option<Vec<Word>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NewTrack {
    pub number: u32,
    pub samples: u64,
    pub spans: Option<Vec<Span>>,
    pub segments: Vec<NewSegment>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    pub row: TrackRow,
    pub number: u32,
    pub samples: u64,
    pub spans: Option<Vec<Span>>,
    pub turns: Option<Vec<Turn>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub row: SegmentRow,
    pub purpose: Purpose,
    pub model: ModelName,
    pub language: Option<Language>,
    pub start: u64,
    pub end: u64,
    pub words: Option<Vec<Word>>,
}

/// The segments of a job. After the language is detected, more of them become known.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Progress {
    pub finished: u32,
    pub known: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub row: EventRow,
    pub message_id: String,
    pub body: String,
    /// The trace of its job.
    pub trace: Option<String>,
}

/// The shared handle. Every call runs on a blocking thread, one at a time.
#[derive(Debug, Clone)]
pub struct Store {
    db: Arc<Mutex<Db>>,
}

impl Store {
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self {
            db: Arc::new(Mutex::new(db)),
        }
    }

    /// # Errors
    /// When `action` fails or the runtime is shutting down.
    pub async fn call<T, F>(&self, action: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Db) -> Result<T, StoreError> + Send + 'static,
    {
        let db = Arc::clone(&self.db);
        let call = tokio::task::spawn_blocking(move || {
            let mut db = db.lock().unwrap_or_else(PoisonError::into_inner);
            action(&mut db)
        });
        match call.await {
            Ok(result) => result,
            Err(_) => Err(StoreError::Interrupted),
        }
    }
}

#[derive(Debug)]
pub struct Db {
    connection: Connection,
}

impl Db {
    /// Opens the database and returns the jobs that ran when murdock stopped to the queue.
    /// A database of version 1 is changed to the current version, and an older murdock cannot open it
    /// after that.
    ///
    /// # Errors
    /// When the file cannot be opened or has a version that this murdock does not know.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        if let Some(dir) = path.parent()
            && let Err(source) = std::fs::create_dir_all(dir)
        {
            return Err(StoreError::Directory {
                path: dir.to_path_buf(),
                source,
            });
        }
        let mut connection = Connection::open(path)?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "foreign_keys", "ON")?;
        let version: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
        match version {
            0 => {
                let transaction = connection.transaction()?;
                transaction.execute_batch(SCHEMA)?;
                transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
                transaction.commit()?;
            }
            1 => {
                let transaction = connection.transaction()?;
                transaction.execute_batch(FROM_VERSION_1)?;
                transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
                transaction.commit()?;
            }
            SCHEMA_VERSION => {}
            other => return Err(StoreError::Version(other)),
        }
        connection.execute(
            "UPDATE jobs SET state = 'queued' WHERE state = 'running'",
            [],
        )?;
        Ok(Self { connection })
    }

    /// # Errors
    /// When the database fails.
    pub fn insert_job(&mut self, order: &Order, now: Timestamp) -> Result<Inserted, StoreError> {
        let priority = match order.priority {
            Priority::Urgent => 0,
            Priority::Normal => 1,
        };
        let added = self.connection.execute(
            "INSERT INTO jobs (id, request, priority, state, created_at)
             VALUES (?1, ?2, ?3, 'queued', ?4) ON CONFLICT (id) DO NOTHING",
            params![order.id.as_str(), to_json(order)?, priority, now.0],
        )?;
        if added == 1 {
            return Ok(Inserted::New(JobRow(self.connection.last_insert_rowid())));
        }
        match self.job(&order.id)? {
            Some(job) => Ok(Inserted::Existing(Box::new(job))),
            None => Err(StoreError::Sql(rusqlite::Error::QueryReturnedNoRows)),
        }
    }

    /// The job with this id, a deleted one included.
    ///
    /// # Errors
    /// When the database fails.
    pub fn job(&self, id: &JobId) -> Result<Option<Job>, StoreError> {
        let job = self
            .connection
            .query_row(
                &format!("SELECT {JOB_COLUMNS} FROM jobs WHERE id = ?1"),
                [id.as_str()],
                read_job,
            )
            .optional()?;
        Ok(job)
    }

    /// Jobs that can work now, the urgent ones first, each group in order of arrival.
    ///
    /// # Errors
    /// When the database fails.
    pub fn open_jobs(&self) -> Result<Vec<Job>, StoreError> {
        let mut statement = self.connection.prepare_cached(&format!(
            "SELECT {JOB_COLUMNS} FROM jobs
             WHERE ended_at IS NULL AND state IN ('queued', 'running') ORDER BY priority, row"
        ))?;
        let mut jobs = Vec::new();
        for job in statement.query_map([], read_job)? {
            jobs.push(job?);
        }
        Ok(jobs)
    }

    /// A job that is not in the database has ended too: the audio can be older than the database.
    ///
    /// # Errors
    /// When the database fails.
    pub fn has_ended(&self, job: JobRow) -> Result<bool, StoreError> {
        let ended = self
            .connection
            .query_row(
                "SELECT ended_at IS NOT NULL FROM jobs WHERE row = ?1",
                [job.0],
                |row| row.get(0),
            )
            .optional()?;
        Ok(ended.unwrap_or(true))
    }

    /// Moves a job from `queued` to `running`. A running job stays as it is.
    ///
    /// # Errors
    /// When the job has ended or waits.
    pub fn start(&mut self, job: JobRow) -> Result<(), StoreError> {
        let transaction = self.connection.transaction()?;
        match state_of(&transaction, job)? {
            State::Running => return Ok(()),
            State::Queued | State::Waiting | State::Done | State::Failed | State::Cancelled => {}
        }
        change(&transaction, job, State::Running)?;
        transaction.commit()?;
        Ok(())
    }

    /// Puts a job in `waiting`, each time for twice as long, until a step succeeds. Over the limit
    /// the job fails. The limit is here and not in `wake`, so that a job gets one more attempt after
    /// the Mac was off for longer than the limit.
    ///
    /// # Errors
    /// When the job is not running.
    pub fn wait(&mut self, job: JobRow, problem: &Problem<'_>) -> Result<(), StoreError> {
        let Problem { error, now } = *problem;
        let transaction = self.connection.transaction()?;
        let (last, since): (Option<i64>, Option<i64>) = transaction.query_row(
            "SELECT retry_delay, waiting_since FROM jobs WHERE row = ?1",
            [job.0],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if let Some(since) = since
            && now.0.saturating_sub(since) >= millis(WAITING_LIMIT)
        {
            let error = format!("waited too long: {error}");
            fail(&transaction, job, &Problem { error: &error, now })?;
            transaction.commit()?;
            return Ok(());
        }
        change(&transaction, job, State::Waiting)?;
        let delay = match last {
            Some(last) => last.saturating_mul(2).min(millis(LONGEST_RETRY)),
            None => millis(FIRST_RETRY),
        };
        transaction.execute(
            "UPDATE jobs SET error = ?2, retry_delay = ?3, retry_at = ?4,
                 waiting_since = coalesce(waiting_since, ?5)
             WHERE row = ?1",
            params![job.0, error, delay, now.0.saturating_add(delay), now.0],
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// Returns waiting jobs to the queue when their time has come.
    ///
    /// # Errors
    /// When the database fails.
    pub fn wake(&mut self, now: Timestamp) -> Result<(), StoreError> {
        let transaction = self.connection.transaction()?;
        let mut due = Vec::new();
        {
            let mut statement = transaction.prepare_cached(
                "SELECT row FROM jobs
                 WHERE state = 'waiting' AND retry_at <= ?1",
            )?;
            let rows = statement.query_map([now.0], |row| Ok(JobRow(row.get(0)?)))?;
            for row in rows {
                due.push(row?);
            }
        }
        for job in due {
            change(&transaction, job, State::Queued)?;
        }
        transaction.commit()?;
        Ok(())
    }

    /// # Errors
    /// When the job is not running.
    pub fn fail(&mut self, job: JobRow, problem: &Problem<'_>) -> Result<(), StoreError> {
        let transaction = self.connection.transaction()?;
        fail(&transaction, job, problem)?;
        transaction.commit()?;
        Ok(())
    }

    /// # Errors
    /// When the job is not running.
    pub fn finish(&mut self, job: JobRow, now: Timestamp) -> Result<(), StoreError> {
        let transaction = self.connection.transaction()?;
        change(&transaction, job, State::Done)?;
        transaction.execute(
            "UPDATE jobs SET ended_at = ?2, error = NULL WHERE row = ?1",
            params![job.0, now.0],
        )?;
        add_event(&transaction, job)?;
        transaction.commit()?;
        Ok(())
    }

    /// Marks a job as deleted, and cancels it when it has not ended.
    ///
    /// # Errors
    /// When the database fails.
    pub fn delete(&mut self, id: &JobId, now: Timestamp) -> Result<Option<JobRow>, StoreError> {
        let transaction = self.connection.transaction()?;
        let found = transaction
            .query_row(
                "SELECT row, ended_at IS NULL FROM jobs WHERE id = ?1 AND deleted_at IS NULL",
                [id.as_str()],
                |row| Ok((JobRow(row.get(0)?), row.get::<_, bool>(1)?)),
            )
            .optional()?;
        let Some((job, open)) = found else {
            return Ok(None);
        };
        if open {
            change(&transaction, job, State::Cancelled)?;
        }
        transaction.execute(
            "UPDATE jobs SET deleted_at = ?2, ended_at = coalesce(ended_at, ?2) WHERE row = ?1",
            params![job.0, now.0],
        )?;
        transaction.commit()?;
        Ok(Some(job))
    }

    /// Stores the prepared tracks with their first segments.
    ///
    /// # Errors
    /// When the tracks are already stored or the database fails.
    pub fn add_tracks(&mut self, job: JobRow, tracks: &[NewTrack]) -> Result<(), StoreError> {
        let transaction = self.connection.transaction()?;
        for track in tracks {
            let NewTrack {
                number,
                samples,
                spans,
                segments,
            } = track;
            let spans = match spans {
                Some(spans) => Some(to_json(spans)?),
                None => None,
            };
            transaction.execute(
                "INSERT INTO tracks (job, number, samples, spans) VALUES (?1, ?2, ?3, ?4)",
                params![job.0, number, samples.cast_signed(), spans],
            )?;
            let row = TrackRow(transaction.last_insert_rowid());
            add_segments(&transaction, row, segments)?;
        }
        reset_waiting(&transaction, job)?;
        transaction.commit()?;
        Ok(())
    }

    /// # Errors
    /// When the database fails.
    pub fn tracks(&self, job: JobRow) -> Result<Vec<Track>, StoreError> {
        let mut statement = self.connection.prepare_cached(
            "SELECT row, number, samples, spans, turns FROM tracks WHERE job = ?1 ORDER BY number",
        )?;
        let rows = statement.query_map([job.0], |row| {
            Ok(Track {
                row: TrackRow(row.get(0)?),
                number: row.get(1)?,
                samples: row.get::<_, i64>(2)?.cast_unsigned(),
                spans: optional_json(row, 3)?,
                turns: optional_json(row, 4)?,
            })
        })?;
        let mut tracks = Vec::new();
        for track in rows {
            tracks.push(track?);
        }
        Ok(tracks)
    }

    /// # Errors
    /// When the database fails.
    pub fn segments(&self, track: TrackRow) -> Result<Vec<Segment>, StoreError> {
        let mut statement = self.connection.prepare_cached(
            "SELECT row, purpose, model, language, first_sample, end_sample, words
             FROM segments WHERE track = ?1 ORDER BY purpose, first_sample",
        )?;
        let rows = statement.query_map([track.0], read_segment)?;
        let mut segments = Vec::new();
        for segment in rows {
            segments.push(segment?);
        }
        Ok(segments)
    }

    /// The first segment of a job that has no words yet.
    ///
    /// # Errors
    /// When the database fails.
    pub fn next_segment(&self, job: JobRow) -> Result<Option<(TrackRow, Segment)>, StoreError> {
        let mut statement = self.connection.prepare_cached(
            "SELECT segments.row, purpose, model, language, first_sample, end_sample, words, track
             FROM segments JOIN tracks ON tracks.row = track
             WHERE job = ?1 AND words IS NULL ORDER BY number, purpose, first_sample LIMIT 1",
        )?;
        let found = statement
            .query_row([job.0], |row| {
                Ok((TrackRow(row.get(7)?), read_segment(row)?))
            })
            .optional()?;
        Ok(found)
    }

    /// # Errors
    /// When the database fails.
    pub fn progress(&self, job: JobRow) -> Result<Progress, StoreError> {
        let progress = self.connection.query_row(
            "SELECT count(words), count(*) FROM segments JOIN tracks ON tracks.row = track
             WHERE job = ?1",
            [job.0],
            |row| {
                Ok(Progress {
                    finished: row.get(0)?,
                    known: row.get(1)?,
                })
            },
        )?;
        Ok(progress)
    }

    /// Stores the words of a segment. Their times are from the start of the track.
    ///
    /// # Errors
    /// When the database fails.
    pub fn finish_segment(
        &mut self,
        segment: SegmentRow,
        words: &[Word],
    ) -> Result<(), StoreError> {
        let transaction = self.connection.transaction()?;
        let job: i64 = transaction.query_row(
            "UPDATE segments SET words = ?2 WHERE row = ?1
             RETURNING (SELECT job FROM tracks WHERE tracks.row = segments.track)",
            params![segment.0, to_json(words)?],
            |row| row.get(0),
        )?;
        reset_waiting(&transaction, JobRow(job))?;
        transaction.commit()?;
        Ok(())
    }

    /// Counts a failed attempt and gives the number of attempts so far.
    ///
    /// # Errors
    /// When the database fails.
    pub fn count_segment_attempt(&mut self, segment: SegmentRow) -> Result<u32, StoreError> {
        let attempts = self.connection.query_row(
            "UPDATE segments SET attempts = attempts + 1 WHERE row = ?1 RETURNING attempts",
            [segment.0],
            |row| row.get(0),
        )?;
        Ok(attempts)
    }

    /// Counts a failed attempt to separate the speakers of a track.
    ///
    /// # Errors
    /// When the database fails.
    pub fn count_track_attempt(&mut self, track: TrackRow) -> Result<u32, StoreError> {
        let attempts = self.connection.query_row(
            "UPDATE tracks SET attempts = attempts + 1 WHERE row = ?1 RETURNING attempts",
            [track.0],
            |row| row.get(0),
        )?;
        Ok(attempts)
    }

    /// Stores the languages of a track together with the segments to recognize.
    ///
    /// # Errors
    /// When the database fails.
    pub fn set_spans(
        &mut self,
        track: TrackRow,
        (spans, segments): (&[Span], &[NewSegment]),
    ) -> Result<(), StoreError> {
        let transaction = self.connection.transaction()?;
        let job: i64 = transaction.query_row(
            "UPDATE tracks SET spans = ?2 WHERE row = ?1 RETURNING job",
            params![track.0, to_json(spans)?],
            |row| row.get(0),
        )?;
        add_segments(&transaction, track, segments)?;
        reset_waiting(&transaction, JobRow(job))?;
        transaction.commit()?;
        Ok(())
    }

    /// # Errors
    /// When the database fails.
    pub fn set_turns(&mut self, track: TrackRow, turns: &[Turn]) -> Result<(), StoreError> {
        let transaction = self.connection.transaction()?;
        let job: i64 = transaction.query_row(
            "UPDATE tracks SET turns = ?2 WHERE row = ?1 RETURNING job",
            params![track.0, to_json(turns)?],
            |row| row.get(0),
        )?;
        reset_waiting(&transaction, JobRow(job))?;
        transaction.commit()?;
        Ok(())
    }

    /// # Errors
    /// When the database fails.
    pub fn set_utterances(
        &mut self,
        job: JobRow,
        utterances: &[Utterance],
    ) -> Result<(), StoreError> {
        self.connection.execute(
            "UPDATE jobs SET utterances = ?2 WHERE row = ?1",
            params![job.0, to_json(utterances)?],
        )?;
        Ok(())
    }

    /// # Errors
    /// When the job does not exist or the database fails.
    pub fn utterances(&self, job: JobRow) -> Result<Option<Vec<Utterance>>, StoreError> {
        let utterances = self
            .connection
            .query_row(
                "SELECT utterances FROM jobs WHERE row = ?1",
                [job.0],
                |row| optional_json(row, 0),
            )
            .optional()?;
        utterances.ok_or(StoreError::NoJob(job))
    }

    /// Stores the event about a message that made no job. The same message makes it once.
    ///
    /// # Errors
    /// When the database fails.
    pub fn add_rejection(&mut self, rejection: &Rejection<'_>) -> Result<(), StoreError> {
        let Rejection {
            message,
            id,
            reason,
            metadata,
        } = rejection;
        let body = json!({
            "id": id,
            "accepted": false,
            "state": State::Failed.as_str(),
            "error": shorten(reason),
            "metadata": metadata,
        });
        self.connection.execute(
            "INSERT INTO events (message_id, body) VALUES (?1, ?2)
             ON CONFLICT (message_id) DO NOTHING",
            params![format!("message:{message}:failed"), body.to_string()],
        )?;
        Ok(())
    }

    /// The oldest event that is not sent.
    ///
    /// # Errors
    /// When the database fails.
    pub fn next_event(&self) -> Result<Option<Event>, StoreError> {
        let event = self
            .connection
            .query_row(
                "SELECT events.row, message_id, body, request ->> '$.trace'
                 FROM events LEFT JOIN jobs ON jobs.row = events.job
                 WHERE sent_at IS NULL ORDER BY events.row LIMIT 1",
                [],
                |row| {
                    Ok(Event {
                        row: EventRow(row.get(0)?),
                        message_id: row.get(1)?,
                        body: row.get(2)?,
                        trace: row.get(3)?,
                    })
                },
            )
            .optional()?;
        Ok(event)
    }

    /// # Errors
    /// When the database fails.
    pub fn mark_sent(&mut self, event: EventRow, now: Timestamp) -> Result<(), StoreError> {
        self.connection.execute(
            "UPDATE events SET sent_at = ?2 WHERE row = ?1",
            params![event.0, now.0],
        )?;
        Ok(())
    }
}

/// Why a job cannot go on, and when that was seen.
#[derive(Debug, Clone, Copy)]
pub struct Problem<'a> {
    pub error: &'a str,
    pub now: Timestamp,
}

impl<'a> Problem<'a> {
    #[must_use]
    pub fn now(error: &'a str) -> Self {
        Self {
            error,
            now: Timestamp::now(),
        }
    }
}

/// A message from the queue that made no job.
#[derive(Debug, Clone, Copy)]
pub struct Rejection<'a> {
    /// Tells the message from all others, also after the stream is made again.
    pub message: &'a str,
    pub id: Option<&'a str>,
    pub reason: &'a str,
    pub metadata: &'a Value,
}

fn state_of(transaction: &Transaction<'_>, job: JobRow) -> Result<State, StoreError> {
    let state = transaction
        .query_row("SELECT state FROM jobs WHERE row = ?1", [job.0], |row| {
            State::parse(&row.get::<_, String>(0)?)
        })
        .optional()?;
    state.ok_or(StoreError::NoJob(job))
}

fn change(transaction: &Transaction<'_>, job: JobRow, next: State) -> Result<(), StoreError> {
    let state = state_of(transaction, job)?;
    if !state.may_become(next) {
        return Err(StoreError::Transition {
            job,
            from: state.as_str(),
            to: next.as_str(),
        });
    }
    transaction.execute(
        "UPDATE jobs SET state = ?2 WHERE row = ?1",
        params![job.0, next.as_str()],
    )?;
    Ok(())
}

fn fail(
    transaction: &Transaction<'_>,
    job: JobRow,
    problem: &Problem<'_>,
) -> Result<(), StoreError> {
    let Problem { error, now } = *problem;
    change(transaction, job, State::Failed)?;
    transaction.execute(
        "UPDATE jobs SET error = ?2, ended_at = ?3 WHERE row = ?1",
        params![job.0, error, now.0],
    )?;
    add_event(transaction, job)
}

fn add_event(transaction: &Transaction<'_>, job: JobRow) -> Result<(), StoreError> {
    let job = transaction.query_row(
        &format!("SELECT {JOB_COLUMNS} FROM jobs WHERE row = ?1"),
        [job.0],
        read_job,
    )?;
    let body = json!({
        "id": job.order.id,
        "state": job.state,
        "error": job.error.as_deref().map(shorten),
        "metadata": job.order.metadata,
    });
    let message_id = format!("{}:{}", job.order.id, job.state.as_str());
    transaction.execute(
        "INSERT INTO events (message_id, job, body) VALUES (?1, ?2, ?3)",
        params![message_id, job.row.0, body.to_string()],
    )?;
    Ok(())
}

fn add_segments(
    transaction: &Transaction<'_>,
    track: TrackRow,
    segments: &[NewSegment],
) -> Result<(), StoreError> {
    let mut statement = transaction.prepare_cached(
        "INSERT INTO segments (track, purpose, model, language, first_sample, end_sample, words)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;
    for segment in segments {
        let NewSegment {
            purpose,
            model,
            language,
            start,
            end,
            words,
        } = segment;
        let words = match words {
            Some(words) => Some(to_json(words)?),
            None => None,
        };
        statement.execute(params![
            track.0,
            purpose.as_str(),
            model.as_str(),
            language.as_ref().map(Language::as_str),
            start.cast_signed(),
            end.cast_signed(),
            words,
        ])?;
    }
    Ok(())
}

fn reset_waiting(transaction: &Transaction<'_>, job: JobRow) -> Result<(), StoreError> {
    transaction.execute(
        "UPDATE jobs SET waiting_since = NULL, retry_at = NULL, retry_delay = NULL, error = NULL
         WHERE row = ?1 AND ended_at IS NULL",
        [job.0],
    )?;
    Ok(())
}

fn read_job(row: &Row<'_>) -> rusqlite::Result<Job> {
    let existence = if row.get(7)? {
        Existence::Deleted
    } else {
        Existence::Present
    };
    Ok(Job {
        row: JobRow(row.get(0)?),
        order: json_column(&row.get::<_, String>(2)?, 2)?,
        state: State::parse(&row.get::<_, String>(3)?)?,
        error: row.get(4)?,
        created_at: Timestamp(row.get(5)?),
        ended_at: row.get::<_, Option<i64>>(6)?.map(Timestamp),
        existence,
    })
}

fn read_segment(row: &Row<'_>) -> rusqlite::Result<Segment> {
    let purpose = match row.get::<_, String>(1)?.as_str() {
        "detect" => Purpose::Detect,
        _ => Purpose::Recognize,
    };
    let language = match row.get::<_, Option<String>>(3)? {
        Some(code) => match Language::try_from(code) {
            Ok(language) => Some(language),
            Err(_) => return Err(rusqlite::Error::InvalidQuery),
        },
        None => None,
    };
    Ok(Segment {
        row: SegmentRow(row.get(0)?),
        purpose,
        model: ModelName::new(&row.get::<_, String>(2)?),
        language,
        start: row.get::<_, i64>(4)?.cast_unsigned(),
        end: row.get::<_, i64>(5)?.cast_unsigned(),
        words: optional_json(row, 6)?,
    })
}

fn optional_json<T: DeserializeOwned>(row: &Row<'_>, column: usize) -> rusqlite::Result<Option<T>> {
    let Some(text) = row.get::<_, Option<String>>(column)? else {
        return Ok(None);
    };
    json_column(&text, column).map(Some)
}

fn json_column<T: DeserializeOwned>(text: &str, column: usize) -> rusqlite::Result<T> {
    serde_json::from_str(text).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

fn to_json<T: Serialize + ?Sized>(value: &T) -> Result<String, StoreError> {
    Ok(serde_json::to_string(value)?)
}

fn shorten(text: &str) -> &str {
    &text[..text.floor_char_boundary(EVENT_ERROR_BYTES)]
}

#[cfg(test)]
mod tests;

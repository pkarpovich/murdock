use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::task::spawn_blocking;
use tracing::Instrument;

use crate::audio::prepare::prepare;
use crate::audio::segment::{Levels, detection_limits};
use crate::audio::{RATE, cut};
use crate::files::{ANSWER_LIMIT, FileError, Storages, ask};
use crate::language::{Heard, spans};
use crate::models::{Language, ModelName, Models, Recognizer};
use crate::request::{Order, Speakers};
use crate::speech::{Span, Word};
use crate::store::{
    Db, Job, JobRow, NewSegment, NewTrack, Problem, Purpose, Segment, Store, StoreError, Timestamp,
    Track, TrackRow,
};
use crate::telemetry;
use crate::transcript;
use crate::worker::{self, Audio, WorkerError, Workers};

const ATTEMPTS: u32 = 3;

/// The next piece of work of a job. It is found from the stored results only, so a restart
/// continues where the job stopped.
#[derive(Debug)]
pub enum Unit {
    Prepare,
    Listen { track: TrackRow, segment: Segment },
    Divide(Track),
    Diarize(Track),
    Assemble,
    Write,
}

#[derive(Debug)]
enum Failure {
    /// The fault is outside of the job, so it waits.
    Wait(String),
    Attempt(String),
    Final(String),
    Stopped,
    Store(StoreError),
}

impl From<StoreError> for Failure {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

impl From<FileError> for Failure {
    fn from(error: FileError) -> Self {
        match error {
            FileError::Unavailable(problem) => Self::Wait(problem),
            FileError::Failed(problem) => Self::Final(problem),
        }
    }
}

impl From<WorkerError> for Failure {
    fn from(error: WorkerError) -> Self {
        match error {
            WorkerError::Unavailable(problem) => Self::Wait(problem),
            WorkerError::NotStarted(_) => Self::Final(error.to_string()),
            WorkerError::Failed(_)
            | WorkerError::Exited(_)
            | WorkerError::TimeLimit(_)
            | WorkerError::Protocol(_) => Self::Attempt(error.to_string()),
            WorkerError::Stopped => Self::Stopped,
        }
    }
}

impl From<hound::Error> for Failure {
    fn from(error: hound::Error) -> Self {
        let problem = format!("the audio of the job: {error}");
        match error {
            hound::Error::IoError(error) if error.kind() != ErrorKind::NotFound => {
                Self::Wait(problem)
            }
            hound::Error::IoError(_)
            | hound::Error::FormatError(_)
            | hound::Error::TooWide
            | hound::Error::UnfinishedSample
            | hound::Error::Unsupported
            | hound::Error::InvalidSampleFormat => Self::Final(problem),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    Continues,
    Stopped,
}

/// What the work on a job needs.
pub struct Pipeline {
    pub store: Store,
    pub workers: Workers,
    pub models: Arc<Models>,
    pub storages: Storages,
    /// A directory for the decoded audio of the open jobs.
    pub work: PathBuf,
    pub stages: Stages,
}

/// The spans of the work on the jobs. The segments that follow each other in one step share a span,
/// because a span for each of them would make a trace too large to read.
#[derive(Debug, Default)]
pub struct Stages(Mutex<BTreeMap<JobRow, Stage>>);

#[derive(Debug)]
struct Stage {
    name: &'static str,
    span: tracing::Span,
    segments: i64,
    audio: Duration,
    work: Duration,
}

impl Drop for Stage {
    fn drop(&mut self) {
        if self.work > Duration::ZERO {
            telemetry::set(&self.span, "app.segments", self.segments);
            telemetry::set(&self.span, "app.audio_seconds", self.audio.as_secs_f64());
            telemetry::set(&self.span, "app.work_seconds", self.work.as_secs_f64());
        }
    }
}

impl Stages {
    /// Whether every span has ended. One that stays open is not sent before the daemon stops.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.stages().is_empty()
    }

    fn open(&self, job: &Job, name: &'static str) -> tracing::Span {
        let mut stages = self.stages();
        if let Some(stage) = stages.get(&job.row)
            && stage.name == name
        {
            return stage.span.clone();
        }
        let span = tracing::info_span!("stage", otel.name = name);
        telemetry::follow(&span, job.order.trace.as_deref());
        telemetry::set(&span, "app.job_id", job.order.id.to_string());
        let stage = Stage {
            name,
            span: span.clone(),
            segments: 0,
            audio: Duration::ZERO,
            work: Duration::ZERO,
        };
        stages.insert(job.row, stage);
        span
    }

    fn add_segment(&self, job: JobRow, audio: Duration) {
        if let Some(stage) = self.stages().get_mut(&job) {
            stage.segments += 1;
            stage.audio += audio;
        }
    }

    fn add_work(&self, job: JobRow, work: Duration) {
        if let Some(stage) = self.stages().get_mut(&job) {
            stage.work += work;
        }
    }

    /// Another lane can have opened the next stage of the job already, and that one stays.
    fn finish(&self, job: JobRow, name: &'static str) {
        let mut stages = self.stages();
        if stages.get(&job).is_some_and(|stage| stage.name == name) {
            stages.remove(&job);
        }
    }

    fn fail(&self, job: JobRow, problem: &str) {
        if let Some(stage) = self.stages().remove(&job) {
            telemetry::fail(&stage.span, problem);
        }
    }

    fn close(&self, job: JobRow) {
        self.stages().remove(&job);
    }

    fn stages(&self) -> MutexGuard<'_, BTreeMap<JobRow, Stage>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// # Errors
/// When the database fails.
pub fn next_unit(db: &Db, job: &Job) -> Result<Unit, StoreError> {
    let tracks = db.tracks(job.row)?;
    if tracks.is_empty() {
        return Ok(Unit::Prepare);
    }
    if let Some((track, segment)) = db.next_segment(job.row)? {
        return Ok(Unit::Listen { track, segment });
    }
    for track in tracks {
        if track.spans.is_none() && job.order.single_model().is_none() {
            return Ok(Unit::Divide(track));
        }
        match job.order.speakers {
            Speakers::Voice if track.turns.is_none() => return Ok(Unit::Diarize(track)),
            Speakers::Voice | Speakers::Channel | Speakers::None => {}
        }
    }
    match db.utterances(job.row)? {
        None => Ok(Unit::Assemble),
        Some(_) => Ok(Unit::Write),
    }
}

impl Pipeline {
    /// Does one unit and stores its result or its failure.
    ///
    /// # Errors
    /// When the database fails. Every other failure is a state of the job.
    pub async fn advance(&self, job: &Job, unit: Unit) -> Result<Progress, StoreError> {
        let stage = stage(&unit);
        let span = self.stages.open(job, stage);
        let has_more = match &unit {
            Unit::Listen { .. } => true,
            Unit::Prepare | Unit::Divide(_) | Unit::Diarize(_) | Unit::Assemble | Unit::Write => {
                false
            }
        };
        let result = self.work(job, unit).instrument(span).await;
        if !has_more {
            self.stages.finish(job.row, stage);
        }
        result
    }

    async fn work(&self, job: &Job, unit: Unit) -> Result<Progress, StoreError> {
        let name = name(&unit);
        let attempt = attempt(&unit);
        let result = match unit {
            Unit::Prepare => self.prepare(job).await,
            Unit::Listen { track, segment } => {
                let started = Instant::now();
                let result = self.listen(job, (track, segment)).await;
                self.stages.add_work(job.row, started.elapsed());
                result
            }
            Unit::Divide(track) => self.divide(job, track).await,
            Unit::Diarize(track) => self.diarize(job, &track).await,
            Unit::Assemble => self.assemble(job).await,
            Unit::Write => self.write(job).await,
        };
        let Err(failure) = result else {
            tracing::debug!(job = %job.order.id, unit = name, "done");
            return Ok(Progress::Continues);
        };
        match self.store_failure(job, (failure, name, attempt)).await {
            Err(StoreError::Transition { .. }) => {
                tracing::info!(job = %job.order.id, "the job was deleted during its work");
                self.stages.close(job.row);
                Ok(Progress::Continues)
            }
            result => result,
        }
    }

    async fn store_failure(
        &self,
        job: &Job,
        (failure, unit, attempt): (Failure, String, Attempt),
    ) -> Result<Progress, StoreError> {
        let row = job.row;
        let id = &job.order.id;
        let problem = match failure {
            Failure::Stopped => return Ok(Progress::Stopped),
            Failure::Store(error) => return Err(error),
            Failure::Wait(problem) => {
                let error = format!("{unit}: {problem}");
                tracing::warn!(job = %id, error, "the job waits");
                self.stages.fail(row, &error);
                self.store
                    .call(move |db| db.wait(row, &Problem::now(&error)))
                    .await?;
                return Ok(Progress::Continues);
            }
            Failure::Attempt(problem) => {
                let attempts = self
                    .store
                    .call(move |db| match attempt {
                        Attempt::Segment(segment) => db.count_segment_attempt(segment),
                        Attempt::Track(track) => db.count_track_attempt(track),
                        Attempt::Single => Ok(ATTEMPTS),
                    })
                    .await?;
                if attempts < ATTEMPTS {
                    tracing::warn!(job = %id, unit, attempts, problem, "an attempt failed");
                    match attempt {
                        Attempt::Segment(_) => {}
                        Attempt::Track(_) | Attempt::Single => self.stages.fail(row, &problem),
                    }
                    return Ok(Progress::Continues);
                }
                problem
            }
            Failure::Final(problem) => problem,
        };
        let error = format!("{unit}: {problem}");
        tracing::error!(job = %id, error, "the job failed");
        self.stages.fail(row, &error);
        self.store
            .call(move |db| db.fail(row, &Problem::now(&error)))
            .await?;
        Ok(Progress::Continues)
    }

    /// Removes the audio of jobs that have ended.
    ///
    /// # Errors
    /// When the database fails.
    pub async fn clean(&self) -> Result<(), StoreError> {
        let Ok(mut entries) = tokio::fs::read_dir(&self.work).await else {
            return Ok(());
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let Some(Ok(row)) = entry.file_name().to_str().map(str::parse) else {
                continue;
            };
            if !self.store.call(move |db| db.has_ended(JobRow(row))).await? {
                continue;
            }
            self.stages.close(JobRow(row));
            if let Err(error) = tokio::fs::remove_dir_all(entry.path()).await {
                tracing::warn!(path = %entry.path().display(), %error, "removing old audio");
            }
        }
        Ok(())
    }

    async fn prepare(&self, job: &Job) -> Result<(), Failure> {
        let source = self.storages.locate(&job.order.source)?;
        let files = prepare(&source, job.order.speakers, &self.dir(job)).await?;
        let models = Arc::clone(&self.models);
        let order = job.order.clone();
        let tracks = blocking(move || {
            let mut tracks = Vec::new();
            for (number, file) in (1..).zip(files) {
                let levels = Levels::read(&file)?;
                let segments = first_segments(&order, &levels, &models)?;
                tracks.push(NewTrack {
                    number,
                    samples: levels.samples(),
                    spans: None,
                    segments,
                });
            }
            Ok(tracks)
        })
        .await?;
        let row = job.row;
        self.store
            .call(move |db| db.add_tracks(row, &tracks))
            .await?;
        Ok(())
    }

    async fn listen(
        &self,
        job: &Job,
        (track, segment): (TrackRow, Segment),
    ) -> Result<(), Failure> {
        let Segment {
            row,
            purpose: _,
            model,
            language,
            start,
            end,
            words: _,
        } = segment;
        let model = recognizer(&self.models, &model)?;
        let job = job.row;
        let tracks = self.store.call(move |db| db.tracks(job)).await?;
        let mut number = 0;
        for other in tracks {
            if other.row == track {
                number = other.number;
            }
        }
        let dir = self.work.join(job.to_string());
        let (file, part) = (track_file(&dir, number), dir.join(format!("{row}.wav")));
        let path = part.clone();
        blocking(move || Ok(cut(&file, start..end, &part)?)).await?;
        let segment = worker::Segment {
            audio: Audio {
                path: path.clone(),
                length: length(end - start),
            },
            language,
        };
        let result = self.workers.recognize(model, segment).await;
        if let Err(error) = tokio::fs::remove_file(&path).await {
            tracing::debug!(%error, "removing the audio of a segment");
        }
        let offset = length(start).as_secs_f64();
        let mut words = Vec::new();
        for Word { text, start, end } in result? {
            words.push(Word {
                text,
                start: start + offset,
                end: end + offset,
            });
        }
        self.store
            .call(move |db| db.finish_segment(row, &words))
            .await?;
        self.stages.add_segment(job, length(end - start));
        Ok(())
    }

    async fn divide(&self, job: &Job, track: Track) -> Result<(), Failure> {
        let row = track.row;
        let mut heard = Vec::new();
        for segment in self.store.call(move |db| db.segments(row)).await? {
            heard.push(Heard {
                range: segment.start..segment.end,
                text: text(segment.words.as_deref().unwrap_or_default()),
            });
        }
        let spans = spans(&heard, &job.order.models);
        let file = track_file(&self.dir(job), track.number);
        let models = Arc::clone(&self.models);
        let (spans, segments) = blocking(move || {
            let levels = Levels::read(&file)?;
            let mut segments = Vec::new();
            for Span {
                language,
                model,
                start,
                end,
            } in &spans
            {
                let model = recognizer(&models, model)?;
                let part = Part {
                    range: *start..*end,
                    language: Some(language.clone()),
                };
                segments.extend(recognition(&levels, model, &part));
            }
            Ok((spans, segments))
        })
        .await?;
        self.store
            .call(move |db| db.set_spans(row, (&spans, &segments)))
            .await?;
        Ok(())
    }

    async fn diarize(&self, job: &Job, track: &Track) -> Result<(), Failure> {
        let Some(model) = self.models.diarizer() else {
            let problem = "no model separates speakers by voice".to_string();
            return Err(Failure::Final(problem));
        };
        let audio = Audio {
            path: track_file(&self.dir(job), track.number),
            length: length(track.samples),
        };
        let turns = self.workers.diarize(model, audio).await?;
        let row = track.row;
        self.store.call(move |db| db.set_turns(row, &turns)).await?;
        Ok(())
    }

    async fn assemble(&self, job: &Job) -> Result<(), Failure> {
        let row = job.row;
        let speakers = job.order.speakers;
        self.store
            .call(move |db| {
                let mut tracks = Vec::new();
                for track in db.tracks(row)? {
                    let mut words = Vec::new();
                    for segment in db.segments(track.row)? {
                        match segment.purpose {
                            Purpose::Detect => {}
                            Purpose::Recognize => words.extend(segment.words.unwrap_or_default()),
                        }
                    }
                    tracks.push(match speakers {
                        Speakers::None => transcript::by_pause(words, None),
                        Speakers::Channel => transcript::by_pause(words, Some(track.number)),
                        Speakers::Voice => {
                            transcript::by_voice(words, track.turns.unwrap_or_default())
                        }
                    });
                }
                db.set_utterances(row, &transcript::merge(tracks))
            })
            .await?;
        Ok(())
    }

    async fn write(&self, job: &Job) -> Result<(), Failure> {
        let row = job.row;
        let source = self.storages.locate(&job.order.source)?;
        let utterances = self.store.call(move |db| db.utterances(row)).await?;
        ask(&source, ANSWER_LIMIT, move |source, pulse| {
            let text = transcript::render(&utterances.unwrap_or_default());
            transcript::write(source, &text, pulse)
        })
        .await?;
        self.store
            .call(move |db| db.finish(row, Timestamp::now()))
            .await?;
        tracing::info!(job = %job.order.id, "the job is done");
        Ok(())
    }

    fn dir(&self, job: &Job) -> PathBuf {
        self.work.join(job.row.to_string())
    }
}

#[derive(Debug, Clone, Copy)]
enum Attempt {
    Segment(crate::store::SegmentRow),
    Track(TrackRow),
    Single,
}

fn stage(unit: &Unit) -> &'static str {
    match unit {
        Unit::Prepare => "pipeline.stage.prepare",
        Unit::Listen { track: _, segment } => match segment.purpose {
            Purpose::Detect => "pipeline.stage.detect",
            Purpose::Recognize => "pipeline.stage.recognize",
        },
        Unit::Divide(_) => "pipeline.stage.divide",
        Unit::Diarize(_) => "pipeline.stage.diarize",
        Unit::Assemble => "pipeline.stage.assemble",
        Unit::Write => "pipeline.stage.write",
    }
}

fn attempt(unit: &Unit) -> Attempt {
    match unit {
        Unit::Listen { track: _, segment } => Attempt::Segment(segment.row),
        Unit::Diarize(track) => Attempt::Track(track.row),
        Unit::Prepare | Unit::Divide(_) | Unit::Assemble | Unit::Write => Attempt::Single,
    }
}

fn name(unit: &Unit) -> String {
    match unit {
        Unit::Prepare => "preparing the audio".to_string(),
        Unit::Listen { track: _, segment } => {
            let action = match segment.purpose {
                Purpose::Detect => "detecting the language",
                Purpose::Recognize => "recognizing",
            };
            let (start, end) = (length(segment.start), length(segment.end));
            format!(
                "{action} with {} from {} s to {} s",
                segment.model,
                start.as_secs(),
                end.as_secs()
            )
        }
        Unit::Divide(_) => "dividing the track by language".to_string(),
        Unit::Diarize(_) => "separating the speakers".to_string(),
        Unit::Assemble => "assembling the text".to_string(),
        Unit::Write => "writing the transcript".to_string(),
    }
}

async fn blocking<T: Send + 'static>(
    action: impl FnOnce() -> Result<T, Failure> + Send + 'static,
) -> Result<T, Failure> {
    match spawn_blocking(action).await {
        Ok(result) => result,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(_) => Err(Failure::Stopped),
    }
}

fn track_file(dir: &Path, number: u32) -> PathBuf {
    dir.join(format!("track-{number}.wav"))
}

fn length(samples: u64) -> Duration {
    Duration::from_micros(samples * 1_000_000 / RATE)
}

fn text(words: &[Word]) -> String {
    let mut text = String::new();
    for word in words {
        text.push_str(&word.text);
        text.push(' ');
    }
    text
}

fn recognizer<'a>(models: &'a Models, name: &ModelName) -> Result<&'a Recognizer, Failure> {
    let Some(model) = models.recognizer(name) else {
        let problem = format!("the model `{name}` is no longer installed");
        return Err(Failure::Final(problem));
    };
    Ok(model)
}

/// A part of a track for one model. Without a language the model finds it itself.
struct Part {
    range: Range<u64>,
    language: Option<Language>,
}

fn first_segments(
    order: &Order,
    levels: &Levels,
    models: &Models,
) -> Result<Vec<NewSegment>, Failure> {
    let all = 0..levels.samples();
    if let Some(name) = order.single_model() {
        let mut languages = order.models.keys();
        let language = match (languages.next(), languages.next()) {
            (Some(language), None) => Some(language.clone()),
            (Some(_) | None, _) => None,
        };
        let part = Part {
            range: all,
            language,
        };
        return Ok(recognition(levels, recognizer(models, name)?, &part));
    }
    let Some(detector) = models.detector() else {
        let problem = "no model detects the language".to_string();
        return Err(Failure::Final(problem));
    };
    let mut segments = Vec::new();
    for range in levels.segments(all, detection_limits(detector.limits)) {
        let words = if levels.can_detect(&range) {
            None
        } else {
            Some(Vec::new())
        };
        segments.push(NewSegment {
            purpose: Purpose::Detect,
            model: detector.name.clone(),
            language: None,
            start: range.start,
            end: range.end,
            words,
        });
    }
    Ok(segments)
}

fn recognition(levels: &Levels, model: &Recognizer, part: &Part) -> Vec<NewSegment> {
    let Part { range, language } = part;
    let mut segments = Vec::new();
    for range in levels.segments(range.clone(), model.limits) {
        let words = if levels.can_recognize(&range) {
            None
        } else {
            Some(Vec::new())
        };
        segments.push(NewSegment {
            purpose: Purpose::Recognize,
            model: model.name.clone(),
            language: language.clone(),
            start: range.start,
            end: range.end,
            words,
        });
    }
    segments
}

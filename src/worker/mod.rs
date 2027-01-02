mod process;
mod protocol;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tracing::{Instrument, Span};

use crate::models::{Diarizer, Language, ModelName, Program, Recognizer};
use crate::speech::{Turn, Word};
use crate::telemetry;
use process::{Output, Process};
use protocol::Task;

#[derive(Debug, thiserror::Error)]
pub enum WorkerError {
    /// The worker did not get to `ready`. Another attempt gives the same.
    #[error("the worker did not start: {0}")]
    NotStarted(String),
    /// A later attempt can succeed without a change.
    #[error("the worker cannot do this now: {0}")]
    Unavailable(String),
    #[error("the worker refused the request: {0}")]
    Failed(String),
    #[error("the worker ended during the request: {0}")]
    Exited(String),
    #[error("the worker did not answer in {} s", .0.as_secs())]
    TimeLimit(Duration),
    #[error("the worker broke the protocol: {0}")]
    Protocol(String),
    #[error("the workers are stopped")]
    Stopped,
}

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub ready: Duration,
    /// The limit for a short segment. A long one gets 5 times its audio.
    pub recognition: Duration,
    /// The limit for a short track. A long one gets the length of its audio.
    pub diarization: Duration,
    pub idle: Duration,
    pub exit: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            ready: Duration::from_mins(3),
            recognition: Duration::from_mins(1),
            diarization: Duration::from_mins(5),
            idle: Duration::from_mins(10),
            exit: Duration::from_secs(10),
        }
    }
}

/// A 16 kHz mono WAV file.
#[derive(Debug, Clone)]
pub struct Audio {
    pub path: PathBuf,
    pub length: Duration,
}

/// Without a language the worker finds it itself.
#[derive(Debug, Clone)]
pub struct Segment {
    pub audio: Audio,
    pub language: Option<Language>,
}

struct Order {
    task: Task,
    limit: Duration,
}

struct Call {
    order: Order,
    /// The worker answers in its own task, which does not know the span of the caller.
    span: Span,
    reply: oneshot::Sender<Result<Output, WorkerError>>,
}

struct Running {
    lanes: BTreeMap<ModelName, mpsc::Sender<Call>>,
    tasks: JoinSet<()>,
}

/// Keeps one process for each model. A process starts at the first request.
pub struct Workers {
    limits: Limits,
    running: Mutex<Option<Running>>,
}

impl Workers {
    #[must_use]
    pub fn new(limits: Limits) -> Self {
        let running = Running {
            lanes: BTreeMap::new(),
            tasks: JoinSet::new(),
        };
        Self {
            limits,
            running: Mutex::new(Some(running)),
        }
    }

    /// # Errors
    /// When the worker gives no words. The next call works with a new process if needed.
    pub async fn recognize(
        &self,
        model: &Recognizer,
        segment: Segment,
    ) -> Result<Vec<Word>, WorkerError> {
        let Segment { audio, language } = segment;
        let Audio { path, length } = audio;
        let limit = (length * 5).max(self.limits.recognition);
        let task = Task::Recognize {
            audio: path,
            language,
        };
        let lane = self.lane(&model.name, &model.program)?;
        match call(&lane, Order { task, limit }).await? {
            Output::Words(words) => Ok(words),
            Output::Turns(_) => Err(WorkerError::Protocol("turns, not words".to_string())),
        }
    }

    /// # Errors
    /// When the worker gives no turns. The next call works with a new process if needed.
    pub async fn diarize(&self, model: &Diarizer, audio: Audio) -> Result<Vec<Turn>, WorkerError> {
        let Audio { path, length } = audio;
        let limit = length.max(self.limits.diarization);
        let task = Task::Diarize { audio: path };
        let lane = self.lane(&model.name, &model.program)?;
        match call(&lane, Order { task, limit }).await? {
            Output::Turns(turns) => Ok(turns),
            Output::Words(_) => Err(WorkerError::Protocol("words, not turns".to_string())),
        }
    }

    /// Kills every worker, also one with a request in work.
    pub async fn stop(&self) {
        let running = self.running().take();
        if let Some(Running {
            lanes: _,
            mut tasks,
        }) = running
        {
            tasks.shutdown().await;
        }
    }

    fn running(&self) -> MutexGuard<'_, Option<Running>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lane(
        &self,
        model: &ModelName,
        program: &Program,
    ) -> Result<mpsc::Sender<Call>, WorkerError> {
        let mut running = self.running();
        let Some(Running { lanes, tasks }) = running.as_mut() else {
            return Err(WorkerError::Stopped);
        };
        if let Some(lane) = lanes.get(model) {
            return Ok(lane.clone());
        }
        let (lane, calls) = mpsc::channel(1);
        let worker = Worker {
            model: model.clone(),
            program: program.clone(),
            limits: self.limits,
        };
        tasks.spawn(worker.serve(calls));
        lanes.insert(model.clone(), lane.clone());
        Ok(lane)
    }
}

async fn call(lane: &mpsc::Sender<Call>, order: Order) -> Result<Output, WorkerError> {
    let (reply, answer) = oneshot::channel();
    let span = Span::current();
    let call = Call { order, span, reply };
    if lane.send(call).await.is_err() {
        return Err(WorkerError::Stopped);
    }
    match answer.await {
        Ok(result) => result,
        Err(_) => Err(WorkerError::Stopped),
    }
}

struct Worker {
    model: ModelName,
    program: Program,
    limits: Limits,
}

impl Worker {
    async fn serve(self, mut calls: mpsc::Receiver<Call>) {
        let mut loaded: Option<Process> = None;
        loop {
            let call = match loaded.take() {
                None => calls.recv().await,
                Some(process) => {
                    let Ok(call) = timeout(self.limits.idle, calls.recv()).await else {
                        tracing::info!(model = %self.model, "stopping an idle worker");
                        process.stop(self.limits.exit).await;
                        continue;
                    };
                    loaded = Some(process);
                    call
                }
            };
            let Some(Call { order, span, reply }) = call else {
                return;
            };
            let work = async {
                let result = self.answer(&mut loaded, order).await;
                if let Err(error) = &result {
                    tracing::warn!(model = %self.model, %error, "a request failed");
                }
                result
            };
            let result = work.instrument(span).await;
            if reply.send(result).is_err() {
                tracing::debug!(model = %self.model, "nobody waits for this answer");
            }
        }
    }

    async fn start(&self) -> Result<Process, WorkerError> {
        let span = tracing::info_span!("worker.start");
        telemetry::set(&span, "app.model", self.model.to_string());
        let started = Process::start(&self.model, &self.program, self.limits.ready)
            .instrument(span.clone())
            .await;
        if let Err(error) = &started {
            telemetry::fail(&span, &error.to_string());
        }
        started
    }

    async fn answer(
        &self,
        loaded: &mut Option<Process>,
        order: Order,
    ) -> Result<Output, WorkerError> {
        let Order { task, limit } = order;
        if let Some(process) = loaded.as_mut()
            && process.has_exited()
        {
            *loaded = None;
        }
        let mut process = match loaded.take() {
            Some(process) => process,
            None => self.start().await?,
        };
        let result = process.ask(&task, limit).await;
        match &result {
            Ok(_) | Err(WorkerError::Failed(_) | WorkerError::Unavailable(_)) => {
                *loaded = Some(process);
            }
            Err(
                WorkerError::NotStarted(_)
                | WorkerError::Exited(_)
                | WorkerError::TimeLimit(_)
                | WorkerError::Protocol(_)
                | WorkerError::Stopped,
            ) => {}
        }
        result
    }
}

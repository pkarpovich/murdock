use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustix::process::{Pid, Signal, kill_process_group};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdout, Command};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use super::WorkerError;
use super::protocol::{Answer, Kind, Request, Task, VERSION};
use crate::models::{ModelName, Program};
use crate::speech::{Turn, Word};

const LONGEST_ANSWER: u64 = 16 * 1024 * 1024;
const LONGEST_LOG_LINE: u64 = 64 * 1024;
const TAIL_LINES: usize = 10;
const EXIT_REPORT: Duration = Duration::from_secs(1);

pub enum Output {
    Words(Vec<Word>),
    Turns(Vec<Turn>),
}

/// A loaded worker. Its whole process group is killed when this value is dropped.
pub struct Process {
    child: Child,
    group: Pid,
    stdout: BufReader<ChildStdout>,
    log: Log,
    requests: u64,
}

impl Drop for Process {
    fn drop(&mut self) {
        self.kill_group();
    }
}

impl Process {
    pub async fn start(
        model: &ModelName,
        program: &Program,
        limit: Duration,
    ) -> Result<Self, WorkerError> {
        let mut process = match Self::spawn(model, program) {
            Ok(process) => process,
            Err(error) => return Err(WorkerError::NotStarted(error.to_string())),
        };
        let problem = match timeout(limit, process.read()).await {
            Ok(Ok(Answer::Ready { protocol: VERSION })) => return Ok(process),
            Ok(Ok(answer)) => format!("the first line is not `ready` of protocol 1: {answer:?}"),
            Ok(Err(error)) => error.to_string(),
            Err(_) => format!("it was not ready in {} s", limit.as_secs()),
        };
        process.kill_group();
        let tail = process.log.tail().await;
        Err(WorkerError::NotStarted(format!("{problem}\n{tail}")))
    }

    pub async fn ask(&mut self, task: &Task, limit: Duration) -> Result<Output, WorkerError> {
        match timeout(limit, self.exchange(task)).await {
            Ok(result) => result,
            Err(_) => Err(WorkerError::TimeLimit(limit)),
        }
    }

    /// Closes stdin, as `wait` does, and lets the worker exit by itself. What is left of its group is killed by the drop.
    pub async fn stop(mut self, limit: Duration) {
        if timeout(limit, self.child.wait()).await.is_err() {
            tracing::warn!("a worker did not exit after its input closed");
        }
    }

    pub fn has_exited(&mut self) -> bool {
        match self.child.try_wait() {
            Ok(status) => status.is_some(),
            Err(_) => true,
        }
    }

    fn spawn(model: &ModelName, program: &Program) -> std::io::Result<Self> {
        let Program { dir, command } = program;
        let Some((executable, arguments)) = command.split_first() else {
            return Err(std::io::Error::other("the command is empty"));
        };
        let mut child = Command::new(dir.join(executable))
            .args(arguments)
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()?;
        let id = child.id().expect("a new child has not been waited for");
        let group = Pid::from_raw(id.cast_signed()).expect("a process id is over 0");
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");
        Ok(Self {
            child,
            group,
            stdout: BufReader::new(stdout),
            log: Log::follow(model.clone(), stderr),
            requests: 0,
        })
    }

    async fn exchange(&mut self, task: &Task) -> Result<Output, WorkerError> {
        self.requests += 1;
        let number = self.requests.to_string();
        let request = Request { id: &number, task };
        let mut line = match serde_json::to_vec(&request) {
            Ok(line) => line,
            Err(error) => return Err(WorkerError::Failed(error.to_string())),
        };
        line.push(b'\n');
        let stdin = self.child.stdin.as_mut().expect("stdin is piped");
        if stdin.write_all(&line).await.is_err() {
            return Err(self.exited().await);
        }
        let (id, output) = match self.read().await? {
            Answer::Ready { protocol: _ } => {
                return Err(WorkerError::Protocol("a second `ready`".to_string()));
            }
            Answer::Words { id, words } => (id, Ok(Output::Words(words))),
            Answer::Turns { id, turns } => (id, Ok(Output::Turns(turns))),
            Answer::Error { id, kind, message } => match kind {
                Kind::Unavailable => (id, Err(WorkerError::Unavailable(message))),
                Kind::Failed => (id, Err(WorkerError::Failed(message))),
            },
        };
        if id != number {
            let problem = format!("an answer to request {id}, not to {number}");
            return Err(WorkerError::Protocol(problem));
        }
        match (task, &output) {
            (Task::Recognize { .. }, Ok(Output::Turns(_)))
            | (Task::Diarize { .. }, Ok(Output::Words(_))) => Err(WorkerError::Protocol(
                "an answer of the wrong type".to_string(),
            )),
            (Task::Recognize { .. }, Ok(Output::Words(_)) | Err(_))
            | (Task::Diarize { .. }, Ok(Output::Turns(_)) | Err(_)) => output,
        }
    }

    async fn read(&mut self) -> Result<Answer, WorkerError> {
        let line = match read_line(&mut self.stdout, LONGEST_ANSWER).await {
            Ok(line) => line,
            Err(error) => return Err(WorkerError::Protocol(error.to_string())),
        };
        if line.last() != Some(&b'\n') {
            if line.len() as u64 == LONGEST_ANSWER {
                return Err(WorkerError::Protocol("a line over 16 MiB".to_string()));
            }
            return Err(self.exited().await);
        }
        match serde_json::from_slice(&line) {
            Ok(answer) => Ok(answer),
            Err(error) => Err(WorkerError::Protocol(error.to_string())),
        }
    }

    async fn exited(&mut self) -> WorkerError {
        let Ok(Ok(status)) = timeout(EXIT_REPORT, self.child.wait()).await else {
            return WorkerError::Exited("its output closed".to_string());
        };
        WorkerError::Exited(status.to_string())
    }

    fn kill_group(&self) {
        // The group is gone already when the worker and its children have exited.
        if let Err(error) = kill_process_group(self.group, Signal::KILL) {
            tracing::debug!(%error, "killing a worker");
        }
    }
}

struct Log {
    tail: Arc<Mutex<VecDeque<String>>>,
    reader: JoinHandle<()>,
}

impl Log {
    fn follow(model: ModelName, stderr: ChildStderr) -> Self {
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        let lines = Arc::clone(&tail);
        let reader = tokio::spawn(async move {
            let mut stderr = BufReader::new(stderr);
            while let Ok(line) = read_line(&mut stderr, LONGEST_LOG_LINE).await
                && !line.is_empty()
            {
                let line = String::from_utf8_lossy(&line).trim_end().to_string();
                tracing::info!(%model, "{line}");
                let mut lines = lines.lock().expect("no code panics with this lock");
                if lines.len() == TAIL_LINES {
                    lines.pop_front();
                }
                lines.push_back(line);
            }
        });
        Self { tail, reader }
    }

    async fn tail(&mut self) -> String {
        if timeout(EXIT_REPORT, &mut self.reader).await.is_err() {
            tracing::debug!("the log of a worker is still open");
        }
        let mut lines = self.tail.lock().expect("no code panics with this lock");
        lines.make_contiguous().join("\n")
    }
}

async fn read_line(
    reader: &mut (impl AsyncBufRead + Unpin),
    longest: u64,
) -> std::io::Result<Vec<u8>> {
    let mut line = Vec::new();
    reader.take(longest).read_until(b'\n', &mut line).await?;
    Ok(line)
}

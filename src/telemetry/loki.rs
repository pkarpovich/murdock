use std::collections::BTreeMap;
use std::fmt::Debug;
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use opentelemetry::Context;
use opentelemetry::trace::TraceContextExt;
use reqwest::blocking::Client;
use serde_json::{Map, Value, json};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer;

use super::{SERVICE, TelemetryError};

const BATCH_TIME: Duration = Duration::from_secs(1);
const BATCH_LINES: usize = 100;
const SEND_LIMIT: Duration = Duration::from_secs(5);
const WAITING_LINES: usize = 10_000;

enum Message {
    Line(Line),
    Stop(Sender<()>),
}

struct Line {
    level: &'static str,
    time: String,
    text: String,
}

/// Sends the log to Loki from its own thread. Lines that Loki does not take are lost there, and
/// the log on this Mac has them.
pub struct Loki {
    messages: SyncSender<Message>,
}

impl Loki {
    pub fn start(url: String) -> Result<Self, TelemetryError> {
        let client = Client::builder().timeout(SEND_LIMIT).build()?;
        let (messages, waiting) = sync_channel(WAITING_LINES);
        std::thread::Builder::new()
            .name("loki".to_string())
            .spawn(move || Push::new(client, url).serve(&waiting))?;
        Ok(Self { messages })
    }

    pub fn layer(&self) -> Lines {
        Lines {
            messages: self.messages.clone(),
        }
    }

    pub fn stop(self, limit: Duration) {
        let (sent, all_sent) = channel();
        if self.messages.try_send(Message::Stop(sent)).is_ok() {
            // The lines that are not sent in this time are lost, as when Loki is away.
            let _ = all_sent.recv_timeout(limit);
        }
    }
}

pub struct Lines {
    messages: SyncSender<Message>,
}

impl<S: Subscriber> Layer<S> for Lines {
    fn on_event(&self, event: &Event<'_>, _: layer::Context<'_, S>) {
        let mut fields = Fields(Map::new());
        event.record(&mut fields);
        let Fields(mut fields) = fields;
        let trace = Context::current().span().span_context().trace_id();
        if trace != opentelemetry::TraceId::INVALID {
            // Grafana finds the trace of a line by this name.
            fields.insert("trace_id".to_string(), json!(trace.to_string()));
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let line = Line {
            level: level(*event.metadata().level()),
            time: now.as_nanos().to_string(),
            text: Value::Object(fields).to_string(),
        };
        // A full queue means that Loki is away, and the work must not wait for it.
        let _ = self.messages.try_send(Message::Line(line));
    }
}

fn level(level: Level) -> &'static str {
    match level {
        Level::ERROR => "error",
        Level::WARN => "warn",
        Level::INFO => "info",
        Level::DEBUG | Level::TRACE => "debug",
    }
}

struct Fields(Map<String, Value>);

impl Fields {
    fn insert(&mut self, field: &Field, value: Value) {
        let name = match field.name() {
            "message" => "msg",
            name => name,
        };
        self.0.insert(name.to_string(), value);
    }
}

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        self.insert(field, json!(format!("{value:?}")));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.insert(field, json!(value));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.insert(field, json!(value));
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.insert(field, json!(value));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.insert(field, json!(value));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.insert(field, json!(value));
    }
}

struct Push {
    client: Client,
    url: String,
    is_away: bool,
}

impl Push {
    fn new(client: Client, url: String) -> Self {
        Self {
            client,
            url,
            is_away: false,
        }
    }

    fn serve(mut self, messages: &Receiver<Message>) {
        while let Ok(first) = messages.recv() {
            let mut next = Some(first);
            let mut lines = Vec::new();
            let mut stop = None;
            let end = Instant::now() + BATCH_TIME;
            while let Some(message) = next {
                match message {
                    Message::Line(line) => lines.push(line),
                    Message::Stop(sent) => {
                        stop = Some(sent);
                        break;
                    }
                }
                if lines.len() == BATCH_LINES {
                    break;
                }
                let left = end.saturating_duration_since(Instant::now());
                next = messages.recv_timeout(left).ok();
            }
            if !lines.is_empty() {
                self.send(lines);
            }
            if let Some(sent) = stop {
                let _ = sent.send(());
                return;
            }
        }
    }

    /// Writes to stderr, because a line in the log would come back here.
    fn send(&mut self, lines: Vec<Line>) {
        let result = self
            .client
            .post(&self.url)
            .header("Content-Type", "application/json")
            .body(body(lines).to_string())
            .send()
            .and_then(reqwest::blocking::Response::error_for_status);
        match &result {
            Ok(_) if self.is_away => eprintln!("Loki takes the log again"),
            Err(error) if !self.is_away => eprintln!("Loki does not take the log: {error}"),
            Ok(_) | Err(_) => {}
        }
        self.is_away = result.is_err();
    }
}

fn body(lines: Vec<Line>) -> Value {
    let mut levels: BTreeMap<&str, Vec<[String; 2]>> = BTreeMap::new();
    for Line { level, time, text } in lines {
        levels.entry(level).or_default().push([time, text]);
    }
    let mut streams = Vec::new();
    for (level, values) in levels {
        streams.push(json!({
            "stream": {"service": SERVICE, "level": level},
            "values": values,
        }));
    }
    json!({ "streams": streams })
}

#[cfg(test)]
mod tests {
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;

    /// The time to log and to stop, with a receiver that takes the call and gives no answer.
    fn time_with_silence(lines: usize) -> Duration {
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", silent.local_addr().unwrap());
        let loki = Loki::start(url).unwrap();
        let started = Instant::now();
        tracing::subscriber::with_default(
            tracing_subscriber::registry().with(loki.layer()),
            || {
                for number in 0..lines {
                    tracing::info!(number, "a line");
                }
            },
        );
        loki.stop(Duration::from_millis(100));
        started.elapsed()
    }

    #[test]
    fn a_full_queue_does_not_stop_the_work() {
        assert!(time_with_silence(WAITING_LINES + 2 * BATCH_LINES) < SEND_LIMIT);
    }

    #[test]
    fn the_stop_has_a_limit() {
        assert!(time_with_silence(1) < SEND_LIMIT / 2);
    }
}

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::pin::Pin;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_nats::jetstream::{self, consumer, stream};
use murdock::config::Nats;
use murdock::models::{Language, ModelName, Models};
use murdock::queue::Queue;
use murdock::request::JobId;
use murdock::scheduler::Signal;
use murdock::store::{Db, Job, Problem, State, Store, Timestamp};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::time::timeout;

const MODEL: &str = "name = \"ru-model\"\ntask = \"recognize\"\nlanguages = [\"ru\"]\nsegment_seconds = 22\nmin_segment_seconds = 15\ncommand = [\"none\"]\n";
const PATIENCE: Duration = Duration::from_secs(40);

struct Server {
    port: u16,
    process: Child,
}

impl Server {
    /// Without a port the server takes a free one.
    async fn start(dir: &Path, port: Option<u16>) -> Self {
        let port = port.map_or("-1".to_string(), |port| port.to_string());
        let process = Command::new("nats-server")
            .args(["-js", "-a", "127.0.0.1", "-p", &port, "-sd"])
            .arg(dir.join("nats"))
            .arg("--ports_file_dir")
            .arg(dir)
            .stderr(Stdio::null())
            .spawn()
            .expect("nats-server is installed by mise");
        let file = dir.join(format!("nats-server_{}.ports", process.id()));
        let mut server = Self { port: 0, process };
        let started = Instant::now();
        while server.port == 0 {
            assert!(started.elapsed() < PATIENCE, "nats-server is silent");
            tokio::time::sleep(Duration::from_millis(20)).await;
            let text = std::fs::read(&file).unwrap_or_default();
            let ports: Value = serde_json::from_slice(&text).unwrap_or_default();
            if let Some(address) = ports["nats"][0].as_str() {
                server.port = address.rsplit_once(':').unwrap().1.parse().unwrap();
            }
        }
        server
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.process.kill().unwrap();
        self.process.wait().unwrap();
    }
}

struct Home {
    dir: TempDir,
    store: Store,
    signal: Signal,
}

impl Home {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let models = dir.path().join("workers/fake/models");
        std::fs::create_dir_all(&models).unwrap();
        std::fs::write(models.join("ru.toml"), MODEL).unwrap();
        let store = Store::new(Db::open(&dir.path().join("murdock.db")).unwrap());
        Self {
            dir,
            store,
            signal: Signal::default(),
        }
    }

    async fn server(&self) -> Server {
        Server::start(self.dir.path(), None).await
    }

    fn queue(&self, port: u16) -> Queue {
        let russian = Language::try_from("ru".to_string()).unwrap();
        let defaults = BTreeMap::from([(russian, ModelName::new("ru-model"))]);
        Queue {
            settings: Nats {
                url: format!("nats://127.0.0.1:{port}"),
                jobs_subject: "murdock.jobs".to_string(),
                events_subject: "murdock.events".to_string(),
                durable: "murdock".to_string(),
            },
            store: self.store.clone(),
            signal: self.signal.clone(),
            models: Arc::new(Models::load(&self.dir.path().join("workers"), &defaults).unwrap()),
            storage: BTreeMap::new(),
        }
    }

    async fn job(&self, id: &str) -> Option<Job> {
        let id = JobId::parse(id).unwrap();
        self.store.call(move |db| db.job(&id)).await.unwrap()
    }

    /// Ends a job as the pipeline does.
    async fn end(&self, id: &str, error: Option<&'static str>) {
        let row = self.job(id).await.unwrap().row;
        self.store
            .call(move |db| {
                db.start(row)?;
                match error {
                    Some(error) => db.fail(row, &Problem::now(error)),
                    None => db.finish(row, Timestamp::now()),
                }
            })
            .await
            .unwrap();
        self.signal.notify();
    }

    async fn delete(&self, id: &str) {
        let id = JobId::parse(id).unwrap();
        self.store
            .call(move |db| db.delete(&id, Timestamp::now()))
            .await
            .unwrap();
    }
}

/// A stream with both subjects, and a reader of the events.
struct Outside {
    context: jetstream::Context,
    stream: stream::Stream,
}

impl Outside {
    async fn connect(port: u16) -> Self {
        let client = async_nats::ConnectOptions::new()
            .connect(format!("nats://127.0.0.1:{port}"))
            .await
            .unwrap();
        let context = jetstream::new(client);
        let config = stream::Config {
            name: "WORK".to_string(),
            subjects: vec!["murdock.>".to_string()],
            ..stream::Config::default()
        };
        let stream = context.get_or_create_stream(config).await.unwrap();
        Self { context, stream }
    }

    async fn send(&self, body: &str) {
        let sent = self
            .context
            .publish("murdock.jobs", body.to_string().into());
        sent.await.unwrap().await.unwrap();
    }

    /// Every event in the stream, as its message id and its body.
    async fn events(&self) -> Vec<(String, Value)> {
        let info = self.stream.get_info().await.unwrap();
        let mut events = Vec::new();
        for sequence in 1..=info.state.last_sequence {
            let message = self.stream.get_raw_message(sequence).await.unwrap();
            if message.subject.as_str() == "murdock.events" {
                let id = message.headers.get("Nats-Msg-Id").unwrap().to_string();
                events.push((id, serde_json::from_slice(&message.payload).unwrap()));
            }
        }
        events
    }

    async fn wait_for_events(&self, count: usize) -> Vec<(String, Value)> {
        loop {
            let events = self.events().await;
            if events.len() >= count {
                return events;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn wait_for_answers(&self) {
        loop {
            let consumer: Result<consumer::PullConsumer, _> =
                self.stream.get_consumer("murdock").await;
            if let Ok(consumer) = consumer {
                let info = consumer.get_info().await.unwrap();
                if info.num_pending == 0 && info.num_ack_pending == 0 {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

fn request(id: &str) -> String {
    let source = json!({"path": "/talk.m4a"});
    let metadata = json!({"title": id});
    json!({"id": id, "source": source, "languages": ["ru"], "metadata": metadata}).to_string()
}

async fn run(queue: &Queue, test: Pin<Box<impl Future<Output = ()>>>) {
    tokio::select! {
        never = queue.run() => match never {},
        result = timeout(PATIENCE, test) => result.expect("the test ends in time"),
    }
}

fn ids(events: &[(String, Value)]) -> Vec<&str> {
    let mut ids = Vec::new();
    for (id, _) in events {
        ids.push(id.as_str());
    }
    ids
}

#[tokio::test]
async fn a_message_makes_one_job_and_its_end_makes_one_event() {
    let home = Home::new();
    let server = home.server().await;
    let outside = Outside::connect(server.port).await;
    outside.send(&request("a")).await;
    outside.send(&request("a")).await;
    outside.send(&request("b")).await;
    run(&home.queue(server.port), Box::pin(async {
        outside.wait_for_answers().await;
        assert_eq!(home.job("a").await.unwrap().state, State::Queued);
        home.end("a", None).await;
        home.end("b", Some("a reason")).await;
        let events = outside.wait_for_events(2).await;
        let expected = [
            (
                "a:done".to_string(),
                json!({"id": "a", "state": "done", "error": null, "metadata": {"title": "a"}}),
            ),
            (
                "b:failed".to_string(),
                json!({"id": "b", "state": "failed", "error": "a reason", "metadata": {"title": "b"}}),
            ),
        ];
        assert_eq!(events, expected);
    }))
    .await;
}

#[tokio::test]
async fn a_wrong_message_gives_an_event_and_does_not_come_back() {
    let home = Home::new();
    let server = home.server().await;
    let outside = Outside::connect(server.port).await;
    for id in ["running", "deleted"] {
        outside.send(&request(id)).await;
    }
    run(
        &home.queue(server.port),
        Box::pin(async {
            outside.wait_for_answers().await;
            home.delete("deleted").await;
            let wrong =
                json!({"id": "running", "languages": [], "source": {"path": "x"}, "metadata": 7});
            let no_id = json!({"languages": ["ru"], "source": {"path": "/a.m4a"}});
            let large = json!({"id": "large", "metadata": "x".repeat(70_000)});
            let bodies = [
                "no json".to_string(),
                "{".to_string(),
                "[]".to_string(),
                wrong.to_string(),
                no_id.to_string(),
                large.to_string(),
                request("deleted"),
            ];
            for body in &bodies {
                outside.send(body).await;
            }
            let events = outside.wait_for_events(bodies.len()).await;
            outside.wait_for_answers().await;
            assert_eq!(events.len(), bodies.len());
            let mut found = Vec::new();
            let mut message_ids = BTreeSet::new();
            for (message_id, body) in &events {
                assert!(message_id.starts_with("message:"), "{message_id}");
                message_ids.insert(message_id);
                assert_eq!(body["accepted"], false);
                assert_eq!(body["state"], "failed");
                assert_ne!(body["error"], Value::Null);
                found.push((body["id"].clone(), body["metadata"].clone()));
            }
            assert_eq!(message_ids.len(), bodies.len());
            let none = (Value::Null, Value::Null);
            let expected = [
                none.clone(),
                none.clone(),
                none.clone(),
                (json!("running"), json!(7)),
                none,
                (json!("large"), Value::Null),
                (json!("deleted"), json!({"title": "deleted"})),
            ];
            assert_eq!(found, expected);

            let job = home.job("running").await.unwrap();
            assert_eq!((job.state, job.error), (State::Queued, None));
            home.end("running", None).await;
            let events = outside.wait_for_events(bodies.len() + 1).await;
            assert_eq!(ids(&events).last(), Some(&"running:done"));
        }),
    )
    .await;
}

#[tokio::test]
async fn the_events_wait_for_the_server_and_keep_their_order() {
    let home = Home::new();
    let server = home.server().await;
    let port = server.port;
    let outside = Outside::connect(port).await;
    for id in ["a", "b", "c", "d"] {
        outside.send(&request(id)).await;
    }
    run(
        &home.queue(port),
        Box::pin(async {
            outside.wait_for_answers().await;
            home.end("a", None).await;
            outside.wait_for_events(1).await;
            drop(server);
            for id in ["c", "b", "d"] {
                home.end(id, None).await;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
            let _server = Server::start(home.dir.path(), Some(port)).await;
            let outside = Outside::connect(port).await;
            let events = outside.wait_for_events(4).await;
            assert_eq!(ids(&events), ["a:done", "c:done", "b:done", "d:done"]);
            outside.send(&request("e")).await;
            while home.job("e").await.is_none() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }),
    )
    .await;
}

#[tokio::test]
async fn an_event_without_its_mark_is_sent_again_with_the_same_id() {
    let home = Home::new();
    let server = home.server().await;
    let outside = Outside::connect(server.port).await;
    outside.send(&request("a")).await;
    run(
        &home.queue(server.port),
        Box::pin(async {
            outside.wait_for_answers().await;
            home.end("a", None).await;
            outside.wait_for_events(1).await;
        }),
    )
    .await;
    let database = rusqlite::Connection::open(home.dir.path().join("murdock.db")).unwrap();
    let unsent = "SELECT count(*) FROM events WHERE sent_at IS NULL";
    database
        .execute("UPDATE events SET sent_at = NULL", [])
        .unwrap();
    run(
        &home.queue(server.port),
        Box::pin(async {
            while database
                .query_row(unsent, [], |row| row.get::<_, u32>(0))
                .unwrap()
                > 0
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }),
    )
    .await;
    // The server knows the id, so the reader gets the event once.
    assert_eq!(ids(&outside.events().await), ["a:done"]);
}

#[tokio::test]
async fn a_consumer_of_another_subject_is_not_used() {
    let home = Home::new();
    let server = home.server().await;
    let outside = Outside::connect(server.port).await;
    let config = consumer::pull::Config {
        durable_name: Some("murdock".to_string()),
        filter_subject: "murdock.other".to_string(),
        ..consumer::pull::Config::default()
    };
    outside.stream.create_consumer(config).await.unwrap();
    outside
        .context
        .publish("murdock.other", request("a").into())
        .await
        .unwrap()
        .await
        .unwrap();
    run(
        &home.queue(server.port),
        Box::pin(async {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }),
    )
    .await;
    assert_eq!(home.job("a").await, None);
    let mut consumer: consumer::PullConsumer =
        outside.stream.get_consumer("murdock").await.unwrap();
    assert_eq!(consumer.info().await.unwrap().num_pending, 1);
}

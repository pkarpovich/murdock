//! The log and the traces belong to the whole process, so this file has one test.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_nats::jetstream::{self, stream};
use async_nats::{HeaderMap, HeaderValue};
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::Uri;
use axum::routing::post;
use common::Server;
use hound::{SampleFormat, WavSpec, WavWriter};
use jsonwebtoken::jwk::Jwk;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use murdock::auth::{Authenticator, Keys};
use murdock::config::{self, Nats};
use murdock::files::Storages;
use murdock::http::{Api, router};
use murdock::models::{Defaults, Language, ModelName, Models};
use murdock::pipeline::{Pipeline, Stages};
use murdock::queue::Queue;
use murdock::request::JobId;
use murdock::scheduler::{Scheduler, Signal};
use murdock::store::{Db, Store, Timestamp};
use murdock::telemetry::Telemetry;
use murdock::worker::{Limits, Workers};
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::trace::v1::Span;
use prost::Message;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::task::spawn_blocking;
use tokio::time::timeout;

const PATIENCE: Duration = Duration::from_secs(40);
const ISSUER: &str = "https://auth.example.com";
const PUSH_LINE: &str = "a line about the push itself";
const TRACE: &str = "0af7651916cd43dd8448eb211c80319c";
const PARENT: &str = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";

#[derive(Clone, Default)]
struct Receivers {
    traces: Arc<Mutex<Vec<ExportTraceServiceRequest>>>,
    logs: Arc<Mutex<Vec<Value>>>,
}

impl Receivers {
    async fn start(&self) -> SocketAddr {
        async fn take(State(receivers): State<Receivers>, uri: Uri, body: Bytes) {
            if uri.path().starts_with("/otlp") {
                let traces = ExportTraceServiceRequest::decode(body).unwrap();
                receivers.traces.lock().unwrap().push(traces);
            } else {
                let logs = serde_json::from_slice(&body).unwrap();
                receivers.logs.lock().unwrap().push(logs);
            }
        }
        let app = Router::new()
            .route("/otlp/v1/traces", post(take))
            .route("/loki/api/v1/push", post(take))
            .with_state(self.clone());
        serve(app).await
    }

    fn spans(&self) -> Vec<Span> {
        let mut spans = Vec::new();
        for request in self.traces.lock().unwrap().iter() {
            for resource in &request.resource_spans {
                let service = &resource.resource.as_ref().unwrap().attributes;
                assert!(format!("{service:?}").contains("\"murdock\""));
                for scope in &resource.scope_spans {
                    spans.extend(scope.spans.clone());
                }
            }
        }
        spans
    }

    /// Every line, as its labels and its fields.
    fn lines(&self) -> Vec<(Value, Value)> {
        let mut lines = Vec::new();
        for push in self.logs.lock().unwrap().iter() {
            for stream in push["streams"].as_array().unwrap() {
                for value in stream["values"].as_array().unwrap() {
                    assert_eq!(value[0].as_str().unwrap().len(), 19, "nanoseconds");
                    let fields = serde_json::from_str(value[1].as_str().unwrap()).unwrap();
                    lines.push((stream["stream"].clone(), fields));
                }
            }
        }
        lines
    }
}

async fn serve(app: Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async { axum::serve(listener, app).await });
    address
}

/// 16 s of sounds and silences, which the model gets as 3 segments.
fn record(path: &Path) {
    let spec = WavSpec {
        channels: 1,
        sample_rate: 16_000,
        bits_per_sample: 16,
        sample_format: SampleFormat::Int,
    };
    let mut writer = WavWriter::create(path, spec).unwrap();
    for _ in 0..16 {
        for amplitude in [3000_i16, 0] {
            for _ in 0..8000 {
                writer.write_sample(amplitude).unwrap();
            }
        }
    }
    writer.finalize().unwrap();
}

fn models(dir: &Path) -> Models {
    std::fs::create_dir_all(dir.join("workers/fake/models")).unwrap();
    std::fs::create_dir_all(dir.join("control")).unwrap();
    let text = format!(
        "name = \"ru-model\"\ntask = \"recognize\"\nlanguages = [\"ru\"]\nsegment_seconds = 8\nmin_segment_seconds = 4\ncommand = [{:?}, \"listen\", {:?}]\n",
        env!("CARGO_BIN_EXE_fake_worker"),
        dir.join("control"),
    );
    std::fs::write(dir.join("workers/fake/models/ru.toml"), text).unwrap();
    let russian = Language::try_from("ru".to_string()).unwrap();
    let defaults = Defaults {
        speaker_model: None,
        recognition: BTreeMap::from([(russian, ModelName::new("ru-model"))]),
    };
    Models::load(&dir.join("workers"), &defaults).unwrap()
}

fn attribute(span: &Span, key: &str) -> Option<String> {
    for attribute in &span.attributes {
        if attribute.key == key {
            return Some(format!("{:?}", attribute.value));
        }
    }
    None
}

fn request(id: &str, path: &Path) -> Value {
    json!({"id": id, "source": {"path": path}, "languages": ["ru"], "recognition_model": "default"})
}

struct Daemon {
    store: Store,
    signal: Signal,
    models: Arc<Models>,
}

/// Sends a job that succeeds and a job that fails, both in the trace of the caller, and runs the
/// daemon until the events about them are there. Then deletes a third job during its recognition.
async fn do_jobs(dir: &Path, daemon: &Daemon) {
    let server = Server::start(dir, None).await;
    let url = format!("nats://127.0.0.1:{}", server.port);
    let context = jetstream::new(async_nats::connect(&url).await.unwrap());
    let stream = stream::Config {
        name: "WORK".to_string(),
        subjects: vec!["murdock.>".to_string()],
        ..stream::Config::default()
    };
    let stream = context.create_stream(stream).await.unwrap();
    let mut headers = HeaderMap::new();
    headers.insert("traceparent", PARENT.parse::<HeaderValue>().unwrap());
    let send = async |id: &str, name: &str| {
        let request = request(id, &dir.join(name)).to_string();
        let sent = context.publish_with_headers("murdock.jobs", headers.clone(), request.into());
        sent.await.unwrap().await.unwrap();
    };
    send("good", "talk.wav").await;
    send("bad", "nothing.wav").await;

    let Daemon {
        store,
        signal,
        models,
    } = daemon;
    let queue = Queue {
        settings: Nats {
            url,
            jobs_subject: "murdock.jobs".to_string(),
            events_subject: "murdock.events".to_string(),
            durable: "murdock".to_string(),
        },
        store: store.clone(),
        signal: signal.clone(),
        models: Arc::clone(models),
        storage: BTreeMap::new(),
    };
    let scheduler = Scheduler {
        pipeline: Pipeline {
            store: store.clone(),
            workers: Workers::new(Limits::default()),
            models: Arc::clone(models),
            storages: Storages::new(BTreeMap::new()),
            work: dir.join("work"),
            stages: Stages::default(),
        },
        signal: signal.clone(),
    };
    let work = async {
        wait_until(async || stream.get_info().await.unwrap().state.messages == 4).await;
        let log = dir.join("control/log");
        let heard = std::fs::read_to_string(&log).unwrap();
        std::fs::write(dir.join("control/hold"), "").unwrap();
        send("gone", "talk.wav").await;
        wait_until(async || std::fs::read_to_string(&log).unwrap() != heard).await;
        let gone = JobId::parse("gone").unwrap();
        let deleted = store.call(move |db| db.delete(&gone, Timestamp::now()));
        deleted.await.unwrap().unwrap();
        std::fs::remove_file(dir.join("control/hold")).unwrap();
        // The audio of a job is removed after its end.
        wait_until(async || {
            std::fs::read_dir(dir.join("work"))
                .unwrap()
                .next()
                .is_none()
        })
        .await;
    };
    tokio::select! {
        never = queue.run() => match never {},
        result = scheduler.run() => panic!("the scheduler ended: {result:?}"),
        result = timeout(PATIENCE, work) => result.expect("the work ends in time"),
    }
    assert!(scheduler.pipeline.stages.is_empty());
    scheduler.pipeline.workers.stop().await;
    for sequence in [3, 4] {
        let event = stream.get_raw_message(sequence).await.unwrap();
        let parent = event.headers.get("traceparent").unwrap().as_str();
        assert!(parent.starts_with(&format!("00-{TRACE}-")), "{parent}");
    }
}

async fn wait_until(goal: impl AsyncFn() -> bool) {
    while !goal().await {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Writes the keys where the daemon keeps them, and gives a token that they accept.
fn token(keys: &Path) -> String {
    let made = Command::new("openssl").args(["genrsa", "2048"]).output();
    let key = EncodingKey::from_rsa_pem(&made.unwrap().stdout).unwrap();
    let mut public = Jwk::from_encoding_key(&key, Algorithm::RS256).unwrap();
    public.common.key_id = Some("one".to_string());
    std::fs::write(keys, json!({"keys": [public]}).to_string()).unwrap();
    let mut header = Header::new(Algorithm::RS256);
    header.typ = Some("at+jwt".to_string());
    header.kid = public.common.key_id;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let claims = json!({
        "iss": ISSUER,
        "aud": ["murdock"],
        "sub": "subject",
        "client_id": "caller",
        "exp": now.as_secs() + 300,
        "scope": "murdock:write",
    });
    jsonwebtoken::encode(&header, &claims, &key).unwrap()
}

async fn call(dir: &Path, daemon: Daemon) {
    let file = dir.join("jwks.json");
    let token = token(&file);
    let keys = Keys::new("https://auth.example.com/jwks.json".parse().unwrap(), file);
    let Daemon {
        store,
        signal,
        models,
    } = daemon;
    let api = Api {
        store: store.clone(),
        signal,
        models,
        storage: BTreeMap::new(),
        auth: Authenticator::new(ISSUER, "murdock", keys.unwrap()),
    };
    let address = serve(router(Arc::new(api))).await;
    for path in ["v1/jobs/good", "scanner"] {
        let answer = reqwest::get(format!("http://{address}/{path}")).await;
        assert_eq!(answer.unwrap().status(), 401);
    }
    let answer = reqwest::Client::new()
        .post(format!("http://{address}/v1/jobs"))
        .bearer_auth(token)
        .header("traceparent", PARENT)
        .body(request("posted", &dir.join("talk.wav")).to_string())
        .send();
    assert_eq!(answer.await.unwrap().status(), 202);
    let posted = JobId::parse("posted").unwrap();
    let job = store.call(move |db| db.job(&posted)).await.unwrap();
    let trace = job.unwrap().order.trace.unwrap();
    assert!(trace.starts_with(&format!("00-{TRACE}-")), "{trace}");
}

fn check_names(spans: &[Span]) {
    let mut job = BTreeMap::new();
    let mut others = BTreeSet::new();
    for span in spans {
        let trace = u128::from_be_bytes(span.trace_id.clone().try_into().unwrap());
        if format!("{trace:032x}") == TRACE {
            *job.entry(span.name.as_str()).or_insert(0) += 1;
        } else {
            others.insert(span.name.as_str());
        }
    }
    let expected = [
        ("POST /v1/jobs", 1),
        ("nats.process", 3),
        ("nats.publish", 2),
        ("pipeline.stage.assemble", 1),
        ("pipeline.stage.prepare", 3),
        ("pipeline.stage.recognize", 2),
        ("pipeline.stage.write", 1),
        ("worker.start", 1),
    ];
    assert_eq!(job, BTreeMap::from(expected));
    assert_eq!(others, BTreeSet::from(["GET", "GET /v1/jobs/{id}"]));
}

fn check_details(spans: &[Span]) {
    let mut failed = Vec::new();
    for span in spans {
        match span.name.as_str() {
            "pipeline.stage.recognize" => {
                let segments = attribute(span, "app.segments").unwrap();
                let job = attribute(span, "app.job_id").unwrap();
                let expected = if job.contains("good") { 3 } else { 1 };
                assert!(
                    segments.contains(&format!("IntValue({expected})")),
                    "{segments}"
                );
            }
            "GET /v1/jobs/{id}" => {
                let status = attribute(span, "http.response.status_code").unwrap();
                assert!(status.contains("401"), "{status}");
            }
            _ => {}
        }
        if let Some(status) = &span.status
            && status.code == 2
        {
            failed.push((span.name.as_str(), status.message.as_str()));
        }
    }
    let [("pipeline.stage.prepare", problem)] = failed.as_slice() else {
        panic!("{failed:?}");
    };
    assert!(problem.contains("nothing.wav"), "{problem}");
}

fn check_lines(lines: &[(Value, Value)]) {
    let mut found = BTreeSet::new();
    for (labels, fields) in lines {
        assert_eq!(labels["service"], "murdock");
        assert_ne!(fields["msg"], PUSH_LINE);
        if fields["msg"] == "the job is done" || fields["msg"] == "the job failed" {
            assert_eq!(fields["trace_id"], TRACE);
            found.insert(format!("{} {}", labels["level"], fields["job"]));
        }
    }
    let expected = ["\"error\" \"bad\"", "\"info\" \"good\""];
    assert_eq!(found, BTreeSet::from(expected.map(str::to_string)));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_is_one_trace_from_the_message_to_the_event() {
    let receivers = Receivers::default();
    let address = receivers.start().await;
    let settings = config::Telemetry {
        otlp: format!("http://{address}/otlp/").parse().unwrap(),
        loki: format!("http://{address}").parse().unwrap(),
    };
    let start = spawn_blocking(move || Telemetry::start(Some(&settings)));
    let telemetry = start.await.unwrap().unwrap().unwrap();

    let dir = tempfile::tempdir().unwrap();
    record(&dir.path().join("talk.wav"));
    let daemon = Daemon {
        store: Store::new(Db::open(&dir.path().join("murdock.db")).unwrap()),
        signal: Signal::default(),
        models: Arc::new(models(dir.path())),
    };
    Box::pin(do_jobs(dir.path(), &daemon)).await;
    call(dir.path(), daemon).await;
    tracing::error!(target: "rustls_platform_verifier::verification", "{PUSH_LINE}");
    spawn_blocking(|| telemetry.stop()).await.unwrap();

    let spans = receivers.spans();
    check_names(&spans);
    check_details(&spans);
    check_lines(&receivers.lines());
}

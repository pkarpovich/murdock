use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::routing::get;
use jsonwebtoken::jwk::Jwk;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use murdock::auth::{Authenticator, Keys};
use murdock::http::{Api, router};
use murdock::models::{Defaults, Language, ModelName, Models};
use murdock::request::JobId;
use murdock::scheduler::Signal;
use murdock::speech::{Utterance, Word};
use murdock::store::{Db, Store, Timestamp};
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;

const ISSUER: &str = "https://auth.example.com";
const VOICES: &str = "name = \"voices\"\ntask = \"diarize\"\ncommand = [\"none\"]\n";
const MODEL: &str = "name = \"ru-model\"\ntask = \"recognize\"\nlanguages = [\"ru\"]\nsegment_seconds = 22\nmin_segment_seconds = 15\ncommand = [\"none\"]\n";

static KEY: LazyLock<EncodingKey> = LazyLock::new(make_key);
static OTHER_KEY: LazyLock<EncodingKey> = LazyLock::new(make_key);

fn make_key() -> EncodingKey {
    let made = Command::new("openssl")
        .args(["genrsa", "2048"])
        .stderr(Stdio::null())
        .output()
        .unwrap();
    EncodingKey::from_rsa_pem(&made.stdout).unwrap()
}

fn key_set(ids: &[&str]) -> String {
    let mut keys = vec![json!({"kty": "EC", "kid": "ec", "crv": "P-256", "x": "AA", "y": "AA"})];
    for id in ids {
        let mut key = Jwk::from_encoding_key(&KEY, Algorithm::RS256).unwrap();
        key.common.key_id = Some((*id).to_string());
        keys.push(serde_json::to_value(key).unwrap());
    }
    json!({ "keys": keys }).to_string()
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn header() -> Header {
    let mut header = Header::new(Algorithm::RS256);
    header.typ = Some("at+jwt".to_string());
    header.kid = Some("one".to_string());
    header
}

fn claims() -> Value {
    json!({
        "iss": ISSUER,
        "aud": ["murdock"],
        "sub": "subject",
        "client_id": "caller",
        "exp": now() + 300,
        "scope": "murdock:read murdock:write",
    })
}

fn sign(header: &Header, claims: &Value) -> String {
    jsonwebtoken::encode(header, claims, &KEY).unwrap()
}

fn token() -> String {
    sign(&header(), &claims())
}

/// A server with the key set, which counts the calls. Its keys can change.
#[derive(Clone)]
struct KeyServer {
    address: SocketAddr,
    calls: Arc<AtomicUsize>,
    body: Arc<Mutex<String>>,
}

impl KeyServer {
    async fn start(ids: &[&str]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = Self {
            address: listener.local_addr().unwrap(),
            calls: Arc::default(),
            body: Arc::new(Mutex::new(key_set(ids))),
        };
        let state = server.clone();
        let answer = move || async move {
            state.calls.fetch_add(1, Ordering::SeqCst);
            state.body.lock().unwrap().clone()
        };
        let app = Router::new().route("/jwks.json", get(answer));
        tokio::spawn(async { axum::serve(listener, app).await });
        server
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

struct Server {
    dir: TempDir,
    store: Store,
    address: SocketAddr,
    client: Client,
}

impl Server {
    async fn start(keys: SocketAddr) -> Self {
        Self::start_in(tempfile::tempdir().unwrap(), keys).await
    }

    async fn start_in(dir: TempDir, keys: SocketAddr) -> Self {
        let store = Store::new(Db::open(&dir.path().join("murdock.db")).unwrap());
        let url = format!("http://{keys}/jwks.json").parse().unwrap();
        let keys = Keys::new(url, dir.path().join("jwks.json")).unwrap();
        let api = Api {
            store: store.clone(),
            signal: Signal::default(),
            models: Arc::new(models(&dir.path().join("workers"))),
            storage: BTreeMap::new(),
            auth: Authenticator::new(ISSUER, "murdock", keys),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async { axum::serve(listener, router(Arc::new(api))).await });
        Self {
            dir,
            store,
            address,
            client: Client::new(),
        }
    }

    async fn call(&self, (method, path): (Method, &str), token: &str) -> (StatusCode, Value) {
        self.send((method, path), (token, String::new())).await
    }

    async fn send(
        &self,
        (method, path): (Method, &str),
        (token, body): (&str, String),
    ) -> (StatusCode, Value) {
        let url = format!("http://{}{path}", self.address);
        let request = self.client.request(method, url).bearer_auth(token);
        let response = request.body(body).send().await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    async fn create(&self, body: &Value) -> (StatusCode, Value) {
        let target = (Method::POST, "/v1/jobs");
        self.send(target, (&token(), body.to_string())).await
    }

    async fn finish(&self, id: &str) {
        let id = JobId::parse(id).unwrap();
        let words = vec![Word {
            text: "Привет".to_string(),
            start: 0.5,
            end: 1.0,
        }];
        let utterance = Utterance {
            speaker: Some(1),
            start: 0.5,
            end: 1.0,
            text: "Привет".to_string(),
            words,
        };
        self.store
            .call(move |db| {
                let row = db.job(&id)?.unwrap().row;
                db.start(row)?;
                db.set_utterances(row, &[utterance])?;
                db.finish(row, Timestamp::now())
            })
            .await
            .unwrap();
    }
}

fn models(dir: &Path) -> Models {
    std::fs::create_dir_all(dir.join("fake/models")).unwrap();
    std::fs::write(dir.join("fake/models/ru.toml"), MODEL).unwrap();
    std::fs::write(dir.join("fake/models/voices.toml"), VOICES).unwrap();
    let russian = Language::try_from("ru".to_string()).unwrap();
    let defaults = Defaults {
        speaker_model: Some(ModelName::new("voices")),
        recognition: BTreeMap::from([(russian, ModelName::new("ru-model"))]),
    };
    Models::load(dir, &defaults).unwrap()
}

fn job(id: &str) -> Value {
    json!({
        "id": id,
        "source": {"path": "/talk.m4a"},
        "languages": ["ru"], "recognition_model": "default",
        "speaker_model": "default",
        "metadata": {"title": "Talk"},
    })
}

#[tokio::test]
async fn a_job_is_made_shown_and_deleted() {
    let keys = KeyServer::start(&["one"]).await;
    let server = Server::start(keys.address).await;
    let token = token();
    let (status, body) = server.create(&job("a")).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body, json!({"id": "a", "state": "queued"}));
    assert_eq!(server.create(&job("a")).await.0, StatusCode::OK);

    let (status, body) = server.call((Method::GET, "/v1/jobs/a"), &token).await;
    assert_eq!(status, StatusCode::OK);
    let expected = json!({
        "id": "a",
        "state": "queued",
        "error": null,
        "progress": {"finished": 0, "known": 0},
        "models": {"ru": "ru-model"},
        "speaker_model": "voices",
        "metadata": {"title": "Talk"},
    });
    assert_eq!(body, expected);

    let result = (Method::GET, "/v1/jobs/a/result");
    let (status, body) = server.call(result.clone(), &token).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["errors"][0], "the job is queued, not done");
    server.finish("a").await;
    let (status, body) = server.call(result, &token).await;
    assert_eq!(status, StatusCode::OK);
    let word = json!({"text": "Привет", "start": 0.5, "end": 1.0});
    let said = json!({"speaker": 1, "start": 0.5, "end": 1.0, "text": "Привет", "words": [word]});
    assert_eq!(body, json!({"id": "a", "utterances": [said]}));

    let target = (Method::DELETE, "/v1/jobs/a");
    let (status, _) = server.call(target.clone(), &token).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(server.call(target, &token).await.0, StatusCode::NOT_FOUND);
    for path in [
        "/v1/jobs/a",
        "/v1/jobs/a/result",
        "/v1/jobs/b",
        "/v1/jobs/%20",
    ] {
        let (status, _) = server.call((Method::GET, path), &token).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
    assert_eq!(server.create(&job("a")).await.0, StatusCode::CONFLICT);
}

#[tokio::test]
async fn the_models_are_listed_with_their_defaults() {
    let keys = KeyServer::start(&["one"]).await;
    let server = Server::start(keys.address).await;
    let (status, body) = server.call((Method::GET, "/v1/models"), &token()).await;
    assert_eq!(status, StatusCode::OK);
    let russian = json!({
        "name": "ru-model", "task": "recognize", "languages": ["ru"], "default_for": ["ru"],
    });
    let voices = json!({"name": "voices", "task": "diarize", "default": true});
    assert_eq!(body, json!({"models": [russian, voices]}));
}

#[tokio::test]
async fn a_wrong_request_gets_every_reason() {
    let keys = KeyServer::start(&["one"]).await;
    let server = Server::start(keys.address).await;
    let mut wrong = job("a b");
    wrong["languages"] = json!([]);
    let (status, body) = server.create(&wrong).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["errors"].as_array().unwrap().len(), 2, "{body}");
    let (status, body) = server.create(&json!({"sourse": 1})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body["errors"][0].as_str().unwrap().contains("sourse"));
    let mut large = job("large");
    large["metadata"] = json!("x".repeat(1024 * 1024));
    let (status, _) = server.create(&large).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn a_token_must_follow_every_rule() {
    let keys = KeyServer::start(&["one"]).await;
    let server = Server::start(keys.address).await;
    let with = |name: &str, value: Value| {
        let mut claims = claims();
        claims[name] = value;
        sign(&header(), &claims)
    };
    let without = |name: &str| {
        let mut claims = claims();
        claims.as_object_mut().unwrap().remove(name);
        sign(&header(), &claims)
    };
    let typed = |name: Option<&str>| {
        let mut header = header();
        header.typ = name.map(str::to_string);
        sign(&header, &claims())
    };
    let named = |id: Option<&str>| {
        let mut header = header();
        header.kid = id.map(str::to_string);
        sign(&header, &claims())
    };
    let mut symmetric = header();
    symmetric.alg = Algorithm::HS256;
    let secret = EncodingKey::from_secret(key_set(&["one"]).as_bytes()).unwrap();
    let symmetric = jsonwebtoken::encode(&symmetric, &claims(), &secret).unwrap();
    let foreign = jsonwebtoken::encode(&header(), &claims(), &OTHER_KEY).unwrap();
    let mut scopes = claims();
    scopes.as_object_mut().unwrap().remove("scope");
    scopes["scp"] = json!(["murdock:read"]);

    let (good, bad, poor) = (
        StatusCode::NOT_FOUND,
        StatusCode::UNAUTHORIZED,
        StatusCode::FORBIDDEN,
    );
    let cases = [
        ("right", token(), good),
        ("the long type", typed(Some("application/at+jwt")), good),
        ("one audience", with("aud", json!("murdock")), good),
        ("the scopes as a list", sign(&header(), &scopes), good),
        ("just ended", with("exp", json!(now() - 30)), good),
        ("starts soon", with("nbf", json!(now() + 30)), good),
        ("no client id", without("client_id"), good),
        ("empty", String::new(), bad),
        ("not a token", "abc".to_string(), bad),
        ("no type", typed(None), bad),
        ("an ID token", typed(Some("JWT")), bad),
        ("no key id", named(None), bad),
        ("an unknown key", named(Some("two")), bad),
        ("the key set as a secret", symmetric, bad),
        ("the key of another server", foreign, bad),
        ("another issuer", with("iss", json!("https://other")), bad),
        ("no issuer", without("iss"), bad),
        ("another audience", with("aud", json!(["other"])), bad),
        ("no audience", without("aud"), bad),
        ("ended", with("exp", json!(now() - 90)), bad),
        ("no end", without("exp"), bad),
        ("not started", with("nbf", json!(now() + 90)), bad),
        ("no subject", without("sub"), bad),
        ("an empty subject", with("sub", json!("")), bad),
        ("no scope", without("scope"), poor),
        (
            "the other scope",
            with("scope", json!("murdock:write")),
            poor,
        ),
        (
            "a longer scope",
            with("scope", json!("murdock:reader")),
            poor,
        ),
    ];
    for (name, token, expected) in cases {
        let (status, _) = server.call((Method::GET, "/v1/jobs/none"), &token).await;
        assert_eq!(status, expected, "{name}");
    }
    let url = format!("http://{}/v1/jobs/none", server.address);
    let response = server.client.get(url).send().await.unwrap();
    assert_eq!(response.status(), bad);
}

#[tokio::test]
async fn each_call_needs_its_scope() {
    let keys = KeyServer::start(&["one"]).await;
    let server = Server::start(keys.address).await;
    let calls = [
        (Method::GET, "/v1/models", "murdock:read"),
        (Method::POST, "/v1/jobs", "murdock:write"),
        (Method::GET, "/v1/jobs/a", "murdock:read"),
        (Method::GET, "/v1/jobs/a/result", "murdock:read"),
        (Method::DELETE, "/v1/jobs/a", "murdock:write"),
    ];
    for (method, path, needed) in calls {
        for scope in ["murdock:read", "murdock:write"] {
            let mut claims = claims();
            claims["scope"] = json!(scope);
            let token = sign(&header(), &claims);
            let (status, _) = server.call((method.clone(), path), &token).await;
            let refused = status == StatusCode::FORBIDDEN;
            assert_eq!(refused, scope != needed, "{method} {path} {scope}");
        }
    }
    for (method, path) in [(Method::PUT, "/v1/jobs/a"), (Method::GET, "/healthz")] {
        let (status, _) = server.call((method.clone(), path), &token()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}");
        let (status, _) = server.call((method.clone(), path), "").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
    }
}

#[tokio::test]
async fn the_keys_are_saved_and_fetched_again_for_a_new_one() {
    let keys = KeyServer::start(&["one"]).await;
    let server = Server::start(keys.address).await;
    let target = (Method::GET, "/v1/jobs/none");
    let second = {
        let mut header = header();
        header.kid = Some("two".to_string());
        sign(&header, &claims())
    };
    let (known, unknown) = (StatusCode::NOT_FOUND, StatusCode::UNAUTHORIZED);
    assert_eq!(server.call(target.clone(), &token()).await.0, known);
    *keys.body.lock().unwrap() = key_set(&["one", "two"]);
    for _ in 0..3 {
        assert_eq!(server.call(target.clone(), &second).await.0, unknown);
    }
    assert_eq!(keys.calls(), 1);

    let away = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = away.local_addr().unwrap();
    drop(away);
    let server = Server::start_in(server.dir, address).await;
    assert_eq!(server.call(target.clone(), &token()).await.0, known);

    let server = Server::start_in(server.dir, keys.address).await;
    assert_eq!(server.call(target, &second).await.0, known);
    assert_eq!(keys.calls(), 2);
}

#[tokio::test]
async fn the_daemon_works_without_the_authorization_server_and_logs_no_token() {
    let home = tempfile::tempdir().unwrap();
    let data = home.path().join("Library/Application Support/murdock");
    models(&data.join("workers"));
    std::fs::write(data.join("jwks.json"), key_set(&["one"])).unwrap();
    std::fs::create_dir_all(home.path().join(".config/murdock")).unwrap();
    let free = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = free.local_addr().unwrap();
    drop(free);
    let config = format!(
        "listen = \"{address}\"\n[auth]\nissuer = \"{ISSUER}\"\naudience = \"murdock\"\n\
         jwks_url = \"https://127.0.0.1:1/jwks.json\"\n[nats]\nurl = \"nats://127.0.0.1:1\"\n\
         jobs_subject = \"jobs\"\nevents_subject = \"events\"\ndurable = \"murdock\"\n\
         [defaults]\nru = \"ru-model\"\n"
    );
    std::fs::write(home.path().join(".config/murdock/config.toml"), config).unwrap();
    let log = home.path().join("log");
    let start = || {
        let log = std::fs::File::options()
            .create(true)
            .append(true)
            .open(&log);
        Command::new(env!("CARGO_BIN_EXE_murdock"))
            .env("HOME", home.path())
            .env("RUST_LOG", "trace")
            .stderr(log.unwrap())
            .spawn()
            .unwrap()
    };
    let mut daemon = start();
    let mut ended = claims();
    ended["exp"] = json!(1);
    let mut poor = claims();
    poor["scope"] = json!("other");
    let tokens = [token(), sign(&header(), &ended), sign(&header(), &poor)];
    let request = |token: &str| {
        Client::new()
            .get(format!("http://{address}/v1/jobs/none"))
            .bearer_auth(token)
            .send()
    };
    let mut status = None;
    for _ in 0..200 {
        if let Ok(response) = request(&tokens[0]).await {
            status = Some(response.status());
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(status, Some(StatusCode::NOT_FOUND));
    for token in &tokens[1..] {
        request(token).await.unwrap();
    }
    assert!(
        !start().wait().unwrap().success(),
        "a second daemon started"
    );

    let pid = rustix::process::Pid::from_child(&daemon);
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
    let ended = tokio::task::spawn_blocking(move || daemon.wait());
    let ended = tokio::time::timeout(Duration::from_secs(20), ended).await;
    assert!(ended.unwrap().unwrap().unwrap().success());

    let log = std::fs::read_to_string(log).unwrap();
    for expected in [
        "client=\"caller\"",
        "wrong signature, lifetime",
        "without the scope",
    ] {
        assert!(log.contains(expected), "{expected}: {log}");
    }
    for token in &tokens {
        for part in token.split('.') {
            assert!(!log.contains(part), "a part of a token is in the log");
        }
    }
}

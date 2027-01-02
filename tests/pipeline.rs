use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use hound::{SampleFormat, WavSpec, WavWriter};
use murdock::files::Storages;
use murdock::models::{Defaults, Language, ModelName, Models};
use murdock::pipeline::{Pipeline, Progress, Stages, Unit};
use murdock::request::{Order, Origin, Request, Rules, validate};
use murdock::scheduler::{Scheduler, Signal};
use murdock::speech::Word;
use murdock::store::{
    Db, Inserted, Job, NewSegment, NewTrack, Problem, Purpose, State, Store, Timestamp,
};
use murdock::worker::{Limits, Workers};
use serde_json::json;
use tempfile::TempDir;
use tokio::time::timeout;

const RUSSIAN: i16 = 3000;
const ENGLISH: i16 = 8000;
const PATIENCE: Duration = Duration::from_secs(30);

/// A directory with everything a daemon needs. It outlives the daemons started in it.
struct Home {
    dir: TempDir,
    store: Store,
}

impl Home {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for name in ["media", "workers/fake/models", "control", "control-other"] {
            std::fs::create_dir_all(dir.path().join(name)).unwrap();
        }
        let worker = env!("CARGO_BIN_EXE_fake_worker");
        let descriptors = [
            (
                "ru-model",
                "task = \"recognize\"\nlanguages = [\"ru\"]\nsegment_seconds = 8\nmin_segment_seconds = 4\n",
            ),
            (
                "both-model",
                "task = \"recognize\"\nlanguages = [\"ru\", \"en\"]\nsegment_seconds = 12\nmin_segment_seconds = 6\ndetector = true\n",
            ),
            ("voices", "task = \"diarize\"\n"),
            ("other-voices", "task = \"diarize\"\n"),
        ];
        for (name, text) in descriptors {
            let path = dir.path().join(format!("workers/fake/models/{name}.toml"));
            // A directory of its own shows which of the two speaker models did the work.
            let control = dir.path().join(match name {
                "other-voices" => "control-other",
                _ => "control",
            });
            let command = format!("command = [{worker:?}, \"listen\", {control:?}]\n");
            std::fs::write(path, format!("name = {name:?}\n{text}{command}")).unwrap();
        }
        let store = Store::new(Db::open(&dir.path().join("murdock.db")).unwrap());
        Self { dir, store }
    }

    fn restart(self) -> Self {
        let Self { dir, store } = self;
        drop(store);
        let store = Store::new(Db::open(&dir.path().join("murdock.db")).unwrap());
        Self { dir, store }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn storage(&self) -> BTreeMap<String, PathBuf> {
        BTreeMap::from([("media".to_string(), self.path("media"))])
    }

    fn models(&self) -> Models {
        let mut recognition = BTreeMap::new();
        for (code, model) in [("ru", "ru-model"), ("en", "both-model")] {
            let language = Language::try_from(code.to_string()).unwrap();
            recognition.insert(language, ModelName::new(model));
        }
        let defaults = Defaults {
            speaker_model: Some(ModelName::new("voices")),
            recognition,
        };
        Models::load(&self.path("workers"), &defaults).unwrap()
    }

    fn daemon(&self) -> Scheduler {
        Scheduler {
            pipeline: Pipeline {
                store: self.store.clone(),
                workers: Workers::new(Limits::default()),
                models: Arc::new(self.models()),
                storages: Storages::new(self.storage()),
                work: self.path("work"),
                stages: Stages::default(),
            },
            signal: Signal::default(),
        }
    }

    async fn submit(&self, request: serde_json::Value) -> Order {
        let request: Request = serde_json::from_value(request).unwrap();
        let models = self.models();
        let rules = Rules {
            models: &models,
            storage: &self.storage(),
        };
        let order = validate(request, Origin::Queue, rules).unwrap();
        let stored = order.clone();
        let inserted = self
            .store
            .call(move |db| db.insert_job(&stored, Timestamp::now()))
            .await
            .unwrap();
        match inserted {
            Inserted::New(_) => order,
            Inserted::Existing(job) => panic!("{job:?} exists"),
        }
    }

    async fn job(&self, order: &Order) -> Job {
        let id = order.id.clone();
        let job = self.store.call(move |db| db.job(&id)).await.unwrap();
        job.unwrap()
    }

    fn text(&self, name: &str) -> String {
        std::fs::read_to_string(self.path(&format!("media/{name}.txt"))).unwrap()
    }

    /// The requests that the models got, as the name of the audio file and the language.
    fn log(&self) -> Vec<String> {
        let text = std::fs::read_to_string(self.path("control/log")).unwrap_or_default();
        let mut log = Vec::new();
        for line in text.lines() {
            let (path, language) = line.rsplit_once(' ').unwrap();
            let name = Path::new(path).file_stem().unwrap().to_string_lossy();
            log.push(format!("{name} {language}"));
        }
        log
    }

    fn control(&self, name: &str, text: &str) {
        std::fs::write(self.path("control").join(name), text).unwrap();
    }

    fn release(&self) {
        std::fs::remove_file(self.path("control/hold")).unwrap();
    }

    /// Writes half a second of sound and half a second of silence for each word.
    fn record(&self, name: &str, channels: &[&[(i16, usize)]]) {
        let spec = WavSpec {
            channels: u16::try_from(channels.len()).unwrap(),
            sample_rate: 16_000,
            bits_per_sample: 16,
            sample_format: SampleFormat::Int,
        };
        let mut tracks = Vec::new();
        for channel in channels {
            let mut samples = Vec::new();
            for (amplitude, words) in *channel {
                for _ in 0..*words {
                    samples.extend([*amplitude; 8000]);
                    samples.extend([0; 8000]);
                }
            }
            tracks.push(samples);
        }
        let path = self.path(&format!("media/{name}.wav"));
        let mut writer = WavWriter::create(path, spec).unwrap();
        for index in 0..tracks[0].len() {
            for track in &tracks {
                writer.write_sample(track[index]).unwrap();
            }
        }
        writer.finalize().unwrap();
    }
}

fn request(name: &str) -> serde_json::Value {
    json!({
        "id": name,
        "source": {"storage": "media", "path": format!("{name}.wav")},
        "languages": ["ru"],
        "recognition_model": "default",
    })
}

fn with(mut request: serde_json::Value, key: &str, value: serde_json::Value) -> serde_json::Value {
    request[key] = value;
    request
}

/// Runs a daemon until `goal` is true after a change.
async fn run_until(home: &Home, goal: impl AsyncFn() -> bool) {
    let daemon = home.daemon();
    drive(&daemon, goal).await;
    daemon.pipeline.workers.stop().await;
}

async fn drive(daemon: &Scheduler, goal: impl AsyncFn() -> bool) {
    let wait = async {
        while !goal().await {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        result = daemon.run() => panic!("the scheduler ended: {result:?}"),
        result = timeout(PATIENCE, wait) => result.expect("the goal is reached in time"),
    }
}

async fn finish(home: &Home, orders: &[&Order]) {
    run_until(home, async || {
        for order in orders {
            if home.job(order).await.ended_at.is_none() {
                return false;
            }
        }
        // The audio of a job is removed after its end.
        std::fs::read_dir(home.path("work")).is_ok_and(|mut left| left.next().is_none())
    })
    .await;
}

#[tokio::test]
async fn speakers_are_separated_only_with_a_model() {
    let home = Home::new();
    home.record("none", &[&[(RUSSIAN, 2)]]);
    home.record("voice", &[&[(RUSSIAN, 1), (ENGLISH, 1)]]);
    home.record(
        "two-channels",
        &[&[(RUSSIAN, 1), (0, 2)], &[(0, 1), (2 * ENGLISH, 1), (0, 1)]],
    );
    let mut orders = Vec::new();
    for (name, model) in [
        ("none", json!(null)),
        ("voice", json!("default")),
        ("two-channels", json!("other-voices")),
    ] {
        let request = with(request(name), "speaker_model", model);
        orders.push(home.submit(request).await);
    }
    finish(&home, &[&orders[0], &orders[1], &orders[2]]).await;
    for order in &orders {
        let job = home.job(order).await;
        assert_eq!((job.state, job.error), (State::Done, None));
    }
    let (ru, en) = ("превосходительство", "internationalization");
    assert_eq!(
        home.text("none"),
        format!("[00:00:00 - 00:00:01] {ru} {ru}\n")
    );
    assert_eq!(
        home.text("voice"),
        format!("[00:00:00 - 00:00:00] Speaker 1: {ru}\n[00:00:01 - 00:00:01] Speaker 2: {en}\n")
    );
    assert_eq!(
        home.text("two-channels"),
        format!("[00:00:00 - 00:00:00] Speaker 1: {ru}\n[00:00:01 - 00:00:01] Speaker 2: {en}\n")
    );
    let log = home.log();
    let separated = log.iter().filter(|line| *line == "track-1 null").count();
    assert_eq!((log.len(), separated), (4, 1), "{log:?}");
    let other = std::fs::read_to_string(home.path("control-other/log")).unwrap();
    assert_eq!(other.lines().count(), 1, "{other}");
}

#[tokio::test]
async fn the_channel_tracks_of_version_1_keep_their_speakers() {
    let home = Home::new();
    home.record("meeting", &[&[(RUSSIAN, 3)], &[(RUSSIAN, 3)]]);
    let order = home.submit(request("meeting")).await;
    let row = home.job(&order).await.row;
    let track = |number, start: f64| NewTrack {
        number,
        samples: 48_000,
        spans: None,
        segments: vec![NewSegment {
            purpose: Purpose::Recognize,
            model: ModelName::new("ru-model"),
            language: None,
            start: 0,
            end: 48_000,
            words: Some(vec![Word {
                text: format!("word-{number}"),
                start,
                end: start + 0.5,
            }]),
        }],
    };
    let tracks = [track(1, 2.0), track(2, 0.0)];
    home.store
        .call(move |db| db.add_tracks(row, &tracks))
        .await
        .unwrap();
    run_until(&home, async || home.job(&order).await.ended_at.is_some()).await;
    assert_eq!(
        home.text("meeting"),
        "[00:00:00 - 00:00:00] Speaker 2: word-2\n[00:00:02 - 00:00:02] Speaker 1: word-1\n"
    );
}

#[tokio::test]
async fn two_languages_go_to_their_models() {
    let home = Home::new();
    home.record("mixed", &[&[(0, 13), (RUSSIAN, 24), (ENGLISH, 24)]]);
    let request = with(request("mixed"), "languages", json!(["ru", "en"]));
    let order = home.submit(request).await;
    finish(&home, &[&order]).await;
    let text = home.text("mixed");
    assert_eq!(text.matches("превосходительство").count(), 24, "{text}");
    assert_eq!(text.matches("internationalization").count(), 24, "{text}");
    let row = home.job(&order).await.row;
    let (tracks, segments) = home
        .store
        .call(move |db| {
            let tracks = db.tracks(row)?;
            let segments = db.segments(tracks[0].row)?;
            Ok((tracks, segments))
        })
        .await
        .unwrap();
    let mut languages = Vec::new();
    for span in tracks[0].spans.as_ref().unwrap() {
        languages.push(format!("{} {}", span.language, span.model));
    }
    assert_eq!(languages, ["ru ru-model", "en both-model"]);
    let log = home.log();
    for segment in segments {
        let request = match segment.purpose {
            Purpose::Detect => format!("{} null", segment.row),
            Purpose::Recognize => format!("{} \"{}\"", segment.row, segment.language.unwrap()),
        };
        // The first 12 seconds have no sound.
        assert_eq!(
            log.contains(&request),
            segment.end > 12 * 16_000,
            "{request}"
        );
    }
}

#[tokio::test]
async fn an_urgent_job_gets_the_next_unit() {
    let home = Home::new();
    home.record("long", &[&[(RUSSIAN, 40)]]);
    home.record("quick", &[&[(ENGLISH, 2)]]);
    home.control("hold", "");
    let normal = home.submit(request("long")).await;
    let daemon = home.daemon();
    let urgent = async {
        while home.log().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let urgent = with(request("quick"), "priority", json!("urgent"));
        let urgent = home.submit(urgent).await;
        daemon.signal.notify();
        let row = home.job(&urgent).await.row;
        // The urgent job is prepared while the normal one holds the model.
        loop {
            let tracks = home.store.call(move |db| db.tracks(row)).await.unwrap();
            if !tracks.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        home.release();
        loop {
            if home.job(&urgent).await.state == State::Done {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(home.job(&normal).await.state, State::Running);
        while home.job(&normal).await.ended_at.is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        result = daemon.run() => panic!("the scheduler ended: {result:?}"),
        result = timeout(PATIENCE, urgent) => result.unwrap(),
    }
    daemon.pipeline.workers.stop().await;
    assert_eq!(home.job(&normal).await.error, None);
    assert_eq!(home.text("long").matches("превосходительство").count(), 40);
}

/// An hour of silence, which takes seconds to decode and has nothing for a model.
fn record_silence(path: &Path) {
    let bytes: u32 = 3600 * 16_000 * 2;
    let mut header = Vec::new();
    header.extend(b"RIFF");
    header.extend((bytes + 36).to_le_bytes());
    header.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    header.extend(16_000_u32.to_le_bytes());
    header.extend(32_000_u32.to_le_bytes());
    header.extend(b"\x02\0\x10\0data");
    header.extend(bytes.to_le_bytes());
    std::fs::write(path, header).unwrap();
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_len(u64::from(bytes) + 44).unwrap();
}

#[tokio::test]
async fn a_long_prepare_holds_up_no_job_of_the_other_priority() {
    for (slow, quick) in [("urgent", "normal"), ("normal", "urgent")] {
        let home = Home::new();
        record_silence(&home.path("media/slow.wav"));
        home.record("quick", &[&[(RUSSIAN, 20)]]);
        let slow = home
            .submit(with(request("slow"), "priority", json!(slow)))
            .await;
        let quick = home
            .submit(with(request("quick"), "priority", json!(quick)))
            .await;
        let row = home.job(&slow).await.row;
        run_until(&home, async || home.job(&quick).await.state == State::Done).await;
        let tracks = home.store.call(move |db| db.tracks(row)).await.unwrap();
        assert_eq!(tracks, []);
        assert_eq!(home.job(&slow).await.state, State::Running);
    }
}

/// Stops the daemon after a number of changes and starts a new one. Gives the state at the stop
/// and the text at the end.
fn restart_after(stop: usize) -> (State, String) {
    let (home, order) = runtime().block_on(stop_after(stop));
    // The end of the first runtime waits for its threads, which a real kill would end.
    runtime().block_on(go_on(home.restart(), order))
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

async fn stop_after(stop: usize) -> (Home, Order) {
    let home = Home::new();
    home.record("talk", &[&[(RUSSIAN, 24), (ENGLISH, 24)]]);
    let request = with(request("talk"), "languages", json!(["ru", "en"]));
    let order = home
        .submit(with(request, "speaker_model", json!("default")))
        .await;

    let daemon = home.daemon();
    let mut changes = daemon.signal.subscribe();
    changes.mark_unchanged();
    let stopped = async {
        for _ in 0..stop {
            changes.changed().await.unwrap();
            if home.job(&order).await.ended_at.is_some() {
                break;
            }
        }
    };
    tokio::select! {
        result = daemon.run() => panic!("the scheduler ended: {result:?}"),
        result = timeout(PATIENCE, stopped) => result.unwrap(),
    }
    daemon.pipeline.workers.stop().await;
    drop(daemon);
    (home, order)
}

async fn go_on(home: Home, order: Order) -> (State, String) {
    let job = home.job(&order).await;
    let Job { row, state, .. } = job;
    let finished = home
        .store
        .call(move |db| {
            let mut finished = BTreeSet::new();
            for track in db.tracks(row)? {
                for segment in db.segments(track.row)? {
                    if segment.words.is_some() {
                        finished.insert(segment.row.to_string());
                    }
                }
                if track.turns.is_some() {
                    finished.insert("track-1".to_string());
                }
            }
            Ok(finished)
        })
        .await
        .unwrap();
    let before = home.log().len();
    finish(&home, &[&order]).await;
    for line in &home.log()[before..] {
        let (name, _) = line.split_once(' ').unwrap();
        assert!(!finished.contains(name), "{name} is repeated");
    }
    (state, home.text("talk"))
}

#[test]
fn a_restart_after_any_unit_gives_the_same_text() {
    let mut expected = None;
    for first in (0..).step_by(8) {
        let mut runs = Vec::new();
        for stop in first..first + 8 {
            runs.push(std::thread::spawn(move || (stop, restart_after(stop))));
        }
        let mut over = false;
        for run in runs {
            let (stop, (state, text)) = run.join().unwrap();
            assert_eq!(
                &text,
                expected.get_or_insert_with(|| text.clone()),
                "{stop}"
            );
            if state == State::Done {
                assert!(stop > 10, "{stop} units are too few");
                over = true;
            }
        }
        if over {
            break;
        }
    }
}

#[tokio::test]
async fn faults_of_a_model_follow_the_table() {
    let cases = [
        ("failed exit ", State::Done, ""),
        (
            "failed exit failed ",
            State::Failed,
            "recognizing with ru-model from 0 s to 2 s: the worker refused the request: a reason",
        ),
        (
            "exit exit exit ",
            State::Failed,
            "recognizing with ru-model from 0 s to 2 s: the worker ended during the request",
        ),
    ];
    for (faults, state, error) in cases {
        let home = Home::new();
        home.record("talk", &[&[(RUSSIAN, 2)]]);
        home.control("faults", faults);
        let order = home.submit(request("talk")).await;
        finish(&home, &[&order]).await;
        let job = home.job(&order).await;
        assert_eq!(job.state, state, "{faults}");
        let found = job.error.unwrap_or_default();
        assert!(found.starts_with(error), "{faults}: {found}");
    }
}

#[tokio::test]
async fn a_model_that_does_not_start_fails_the_job_at_once() {
    let home = Home::new();
    home.record("talk", &[&[(RUSSIAN, 2)]]);
    let path = home.path("workers/fake/models/ru-model.toml");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, text.replace("\"listen\"", "\"broken\"")).unwrap();
    let order = home.submit(request("talk")).await;
    finish(&home, &[&order]).await;
    let job = home.job(&order).await;
    assert_eq!(job.state, State::Failed);
    let error = job.error.unwrap();
    assert!(error.contains("no weights for the model"), "{error}");
}

#[tokio::test]
async fn a_fault_outside_the_job_waits_and_uses_no_attempts() {
    let home = Home::new();
    home.record("talk", &[&[(RUSSIAN, 2)]]);
    home.control("faults", "failed failed unavailable unavailable ");
    let order = home.submit(request("talk")).await;
    let daemon = home.daemon();
    for _ in 0..2 {
        drive(&daemon, async || {
            home.job(&order).await.state == State::Waiting
        })
        .await;
        let error = home.job(&order).await.error.unwrap();
        assert!(error.contains("a reason"), "{error}");
        let later = Timestamp::now().after(Duration::from_hours(1));
        home.store.call(move |db| db.wake(later)).await.unwrap();
        daemon.signal.notify();
    }
    daemon.pipeline.workers.stop().await;
    finish(&home, &[&order]).await;
    assert_eq!(home.job(&order).await.state, State::Done);
}

#[tokio::test]
async fn a_storage_that_is_away_makes_the_job_wait_until_the_limit() {
    let home = Home::new();
    let order = home.submit(request("talk")).await;
    let waits = async || home.job(&order).await.state == State::Waiting;
    run_until(&home, waits).await;
    let error = home.job(&order).await.error.unwrap();
    assert!(error.contains("is not available: it is empty"), "{error}");
    let later = Timestamp::now().after(Duration::from_hours(25));
    let row = home.job(&order).await.row;
    home.store
        .call(move |db| {
            db.wake(later)?;
            db.start(row)?;
            db.wait(
                row,
                &Problem {
                    error: "away",
                    now: later,
                },
            )
        })
        .await
        .unwrap();
    let job = home.job(&order).await;
    assert_eq!(job.state, State::Failed);
    assert!(job.error.unwrap().starts_with("waited too long: "));
}

#[tokio::test]
async fn a_storage_that_goes_away_before_the_write_keeps_the_words() {
    let home = Home::new();
    home.record("talk", &[&[(RUSSIAN, 2)]]);
    home.control("hold", "");
    let order = home.submit(request("talk")).await;
    let daemon = home.daemon();
    drive(&daemon, async || home.log().len() == 1).await;
    let (media, away) = (home.path("media"), home.path("away"));
    std::fs::rename(&media, &away).unwrap();
    home.release();
    drive(&daemon, async || {
        home.job(&order).await.state == State::Waiting
    })
    .await;
    let error = home.job(&order).await.error.unwrap();
    assert!(error.starts_with("writing the transcript: "), "{error}");
    let before = home.log().len();
    std::fs::rename(&away, &media).unwrap();
    let later = Timestamp::now().after(Duration::from_mins(2));
    home.store.call(move |db| db.wake(later)).await.unwrap();
    drive(&daemon, async || {
        home.job(&order).await.state == State::Done
    })
    .await;
    daemon.pipeline.workers.stop().await;
    assert_eq!(home.log().len(), before);
    assert!(home.text("talk").contains("превосходительство"));
}

#[tokio::test]
async fn a_source_that_cannot_be_used_fails_the_job() {
    let home = Home::new();
    std::fs::write(home.path("media/text.wav"), "text").unwrap();
    let cases = [
        (request("missing"), "No such file"),
        (request("text"), "ffprobe"),
    ];
    for (request, expected) in cases {
        let order = home.submit(request).await;
        finish(&home, &[&order]).await;
        let job = home.job(&order).await;
        assert_eq!(job.state, State::Failed);
        let error = job.error.unwrap();
        assert!(error.starts_with("preparing the audio: "), "{error}");
        assert!(error.contains(expected), "{error}");
    }
}

#[tokio::test]
async fn a_job_deleted_in_work_leaves_nothing() {
    let home = Home::new();
    home.record("talk", &[&[(RUSSIAN, 2)]]);
    home.control("hold", "");
    let order = home.submit(request("talk")).await;
    let daemon = home.daemon();
    drive(&daemon, async || home.log().len() == 1).await;
    let id = order.id.clone();
    home.store
        .call(move |db| db.delete(&id, Timestamp::now()))
        .await
        .unwrap();
    home.release();
    daemon.pipeline.workers.stop().await;
    finish(&home, &[&order]).await;
    assert_eq!(home.job(&order).await.state, State::Cancelled);
    assert!(!home.path("media/talk.txt").exists());
}

#[tokio::test]
async fn a_unit_that_ends_after_the_deletion_does_not_stop_the_daemon() {
    let home = Home::new();
    home.record("talk", &[&[(RUSSIAN, 2)]]);
    let pipeline = home.daemon().pipeline;
    // The first unit fails on the cancelled job, and the second one finishes it.
    for (name, unit) in [("missing", Unit::Prepare), ("talk", Unit::Write)] {
        let order = home.submit(request(name)).await;
        let job = home.job(&order).await;
        let (row, id) = (job.row, order.id.clone());
        home.store
            .call(move |db| {
                db.start(row)?;
                db.delete(&id, Timestamp::now())
            })
            .await
            .unwrap();
        let progress = pipeline.advance(&job, unit).await.unwrap();
        assert_eq!(progress, Progress::Continues, "{name}");
        assert_eq!(home.job(&order).await.state, State::Cancelled);
    }
}

#[tokio::test]
async fn old_audio_without_a_job_is_removed() {
    let home = Home::new();
    std::fs::create_dir_all(home.path("work/12")).unwrap();
    home.daemon().pipeline.clean().await.unwrap();
    assert!(!home.path("work/12").exists());
}

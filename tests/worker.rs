use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use murdock::models::{Diarizer, Language, ModelName, Program, Recognizer, SegmentLimits};
use murdock::worker::{Audio, Limits, Segment, WorkerError, Workers};
use rustix::process::{
    Pid, Signal, WaitId, WaitIdOptions, kill_process, test_kill_process, waitid,
};

const FAKE: &str = env!("CARGO_BIN_EXE_fake_worker");

fn program(mode: &str) -> Program {
    Program {
        dir: PathBuf::from("/"),
        command: vec![FAKE.to_string(), mode.to_string()],
    }
}

fn model(mode: &str) -> Recognizer {
    Recognizer {
        name: ModelName::new(mode),
        languages: Vec::new(),
        limits: SegmentLimits {
            shortest: Duration::from_secs(15),
            longest: Duration::from_secs(22),
        },
        program: program(mode),
    }
}

fn audio(path: impl Into<PathBuf>) -> Audio {
    Audio {
        path: path.into(),
        length: Duration::from_millis(10),
    }
}

fn segment(path: impl Into<PathBuf>, language: Option<Language>) -> Segment {
    Segment {
        audio: audio(path),
        language,
    }
}

fn limits() -> Limits {
    Limits {
        ready: Duration::from_secs(20),
        recognition: Duration::from_secs(20),
        diarization: Duration::from_secs(20),
        idle: Duration::from_secs(20),
        exit: Duration::from_secs(20),
    }
}

async fn pid(workers: &Workers, model: &Recognizer) -> i32 {
    let words = workers
        .recognize(model, segment("/good", None))
        .await
        .unwrap();
    let (pid, _) = words[0].text.split_once(' ').unwrap();
    pid.parse().unwrap()
}

async fn wait_for_end(pid: i32) {
    let pid = Pid::from_raw(pid).unwrap();
    let started = Instant::now();
    while test_kill_process(pid).is_ok() {
        assert!(started.elapsed() < Duration::from_secs(10), "{pid:?} lives");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn hanging_pids(dir: &Path) -> Vec<i32> {
    let path = dir.join("hang.pids");
    let started = Instant::now();
    while !path.exists() {
        assert!(started.elapsed() < Duration::from_secs(10), "no request");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let mut pids = Vec::new();
    for pid in std::fs::read_to_string(path).unwrap().split(' ') {
        pids.push(pid.parse().unwrap());
    }
    pids
}

#[tokio::test]
async fn one_process_answers_several_requests() {
    let workers = Workers::new(limits());
    let model = model("normal");
    let first = pid(&workers, &model).await;
    let language = Language::try_from("ru".to_string()).unwrap();
    let words = workers
        .recognize(&model, segment("/good", Some(language)))
        .await
        .unwrap();
    assert_eq!(words[0].text, format!("{first} \"ru\""));
    workers.stop().await;
    wait_for_end(first).await;
    let error = workers.recognize(&model, segment("/good", None)).await;
    assert!(error.unwrap_err().to_string().contains("stopped"));
}

#[tokio::test]
async fn a_diarizer_gives_turns() {
    let workers = Workers::new(limits());
    let model = Diarizer {
        name: ModelName::new("voices"),
        program: program("normal"),
    };
    let turns = workers.diarize(&model, audio("/turns")).await.unwrap();
    assert_eq!(turns[0].speaker, "1");
    let error = workers.diarize(&model, audio("/good")).await.unwrap_err();
    assert!(error.to_string().contains("wrong type"), "{error}");
}

#[tokio::test]
async fn an_idle_worker_ends_and_starts_again() {
    for mode in ["normal", "stubborn"] {
        let workers = Workers::new(Limits {
            idle: Duration::from_millis(50),
            exit: Duration::from_millis(300),
            ..limits()
        });
        let model = model(mode);
        let first = pid(&workers, &model).await;
        wait_for_end(first).await;
        assert_ne!(pid(&workers, &model).await, first, "{mode}");
    }
}

#[tokio::test]
async fn a_worker_that_died_while_idle_costs_no_attempt() {
    let workers = Workers::new(limits());
    let model = model("normal");
    let first = pid(&workers, &model).await;
    let process = Pid::from_raw(first).unwrap();
    kill_process(process, Signal::KILL).unwrap();
    // Only looks: the supervisor must find the dead process itself.
    let look = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
    waitid(WaitId::Pid(process), look).unwrap();
    assert_ne!(pid(&workers, &model).await, first);
}

enum Next {
    SameProcess,
    NewProcess,
}

#[tokio::test]
async fn the_next_request_works_after_a_failure() {
    let cases = [
        ("failed", "refused the request: a reason", Next::SameProcess),
        (
            "unavailable",
            "cannot do this now: a reason",
            Next::SameProcess,
        ),
        (
            "exit",
            "ended during the request: exit status: 4",
            Next::NewProcess,
        ),
        (
            "garbage",
            "broke the protocol: expected value",
            Next::NewProcess,
        ),
        (
            "long",
            "broke the protocol: a line over 16 MiB",
            Next::NewProcess,
        ),
        (
            "other",
            "broke the protocol: an answer to request other",
            Next::NewProcess,
        ),
        (
            "turns",
            "broke the protocol: an answer of the wrong type",
            Next::NewProcess,
        ),
    ];
    let workers = Workers::new(limits());
    let model = model("normal");
    for (name, expected, next) in cases {
        let before = pid(&workers, &model).await;
        let path = Path::new("/").join(name);
        let result = workers.recognize(&model, segment(path, None)).await;
        let error = result.unwrap_err().to_string();
        assert!(error.contains(expected), "{name}: {error}");
        let after = pid(&workers, &model).await;
        match next {
            Next::SameProcess => assert_eq!(before, after, "{name}"),
            Next::NewProcess => {
                assert_ne!(before, after, "{name}");
                wait_for_end(before).await;
            }
        }
    }
}

#[tokio::test]
async fn a_worker_that_does_not_start_says_why() {
    let cases = [
        ("broken", "no weights for the model"),
        ("slow", "not ready in 1 s"),
        ("old", "not `ready` of protocol 1"),
    ];
    let workers = Workers::new(Limits {
        ready: Duration::from_secs(1),
        ..limits()
    });
    for (mode, expected) in cases {
        let result = workers
            .recognize(&model(mode), segment("/good", None))
            .await;
        let Err(WorkerError::NotStarted(reason)) = result else {
            panic!("{mode}: {result:?}");
        };
        assert!(reason.contains(expected), "{mode}: {reason}");
    }
    let mut missing = model("missing");
    missing.program.command = vec!["/no/such/file".to_string()];
    let error = workers.recognize(&missing, segment("/good", None)).await;
    assert!(error.unwrap_err().to_string().contains("No such file"));
}

#[tokio::test]
async fn a_time_limit_ends_the_whole_group() {
    let dir = tempfile::tempdir().unwrap();
    let workers = Workers::new(Limits {
        recognition: Duration::from_secs(1),
        ..limits()
    });
    let model = model("normal");
    let result = workers
        .recognize(&model, segment(dir.path().join("hang"), None))
        .await;
    assert!(result.unwrap_err().to_string().contains("in 1 s"));
    for pid in hanging_pids(dir.path()).await {
        wait_for_end(pid).await;
    }
    pid(&workers, &model).await;
}

#[tokio::test]
async fn a_stop_ends_a_request_in_work() {
    let dir = tempfile::tempdir().unwrap();
    let workers = Workers::new(limits());
    let model = model("normal");
    let request = workers.recognize(&model, segment(dir.path().join("hang"), None));
    let stop = async {
        let pids = hanging_pids(dir.path()).await;
        workers.stop().await;
        pids
    };
    let (result, pids) = tokio::join!(request, stop);
    assert!(result.unwrap_err().to_string().contains("stopped"));
    for pid in pids {
        wait_for_end(pid).await;
    }
}

#[tokio::test]
async fn a_killed_daemon_leaves_no_worker() {
    let dir = tempfile::tempdir().unwrap();
    let mut daemon = std::process::Command::new(FAKE)
        .arg("supervise")
        .arg(dir.path().join("hang"))
        .spawn()
        .unwrap();
    let pids = hanging_pids(dir.path()).await;
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    for pid in pids {
        wait_for_end(pid).await;
    }
}

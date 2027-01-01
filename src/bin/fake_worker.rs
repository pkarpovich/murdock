//! A worker for the tests. Its argument says how it starts and ends. The file name of the audio
//! says how it answers.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, bail};
use murdock::models::{ModelName, Program, Recognizer, SegmentLimits};
use murdock::worker::{Audio, Limits, Segment, Workers};
use rustix::process::{Signal, kill_current_process_group};
use serde_json::{Value, json};

fn main() -> anyhow::Result<()> {
    let mode = std::env::args().nth(1).context("a mode is required")?;
    match mode.as_str() {
        "normal" | "stubborn" => {}
        "slow" => hang(),
        "broken" => {
            eprintln!("no weights for the model");
            std::process::exit(3);
        }
        "old" => return send(&json!({"type": "ready", "protocol": 0})).map(|()| hang()),
        "supervise" => return supervise(),
        other => bail!("unknown mode `{other}`"),
    }
    let (sender, requests) = mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let line = line.expect("stdin is readable");
            sender.send(line).expect("the main thread reads");
        }
        if mode == "stubborn" {
            hang();
        }
        kill_current_process_group(Signal::TERM).expect("the group exists");
    });
    send(&json!({"type": "ready", "protocol": 1}))?;
    for line in requests {
        answer(&serde_json::from_str(&line)?)?;
    }
    Ok(())
}

fn answer(request: &Value) -> anyhow::Result<()> {
    let id = &request["id"];
    let audio = Path::new(request["audio"].as_str().context("no audio")?);
    let name = audio.file_name().context("no file name")?.to_string_lossy();
    match name.as_ref() {
        "good" => {
            let text = format!("{} {}", std::process::id(), request["language"]);
            send(&json!({"type": "words", "id": id, "words": [word(&text)]}))
        }
        "turns" => send(
            &json!({"type": "turns", "id": id, "turns": [{"speaker": "1", "start": 0, "end": 1}]}),
        ),
        "hang" => {
            let child = Command::new("/bin/sleep")
                .arg("300")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?;
            let pids = format!("{} {}", std::process::id(), child.id());
            std::fs::write(audio.with_extension("part"), pids)?;
            std::fs::rename(audio.with_extension("part"), audio.with_extension("pids"))?;
            hang();
            Ok(())
        }
        "exit" => std::process::exit(4),
        "garbage" => print("Loading the model..."),
        "long" => print(&"x".repeat(17 * 1024 * 1024)),
        "other" => send(&json!({"type": "words", "id": "other", "words": []})),
        "failed" | "unavailable" => {
            send(&json!({"type": "error", "id": id, "kind": name, "message": "a reason"}))
        }
        other => bail!("unknown audio `{other}`"),
    }
}

fn word(text: &str) -> Value {
    json!({"text": text, "start": 0.5, "end": 1})
}

fn send(message: &Value) -> anyhow::Result<()> {
    print(&message.to_string())
}

fn print(line: &str) -> anyhow::Result<()> {
    println!("{line}");
    Ok(std::io::stdout().flush()?)
}

fn hang() {
    std::thread::sleep(Duration::from_mins(5));
}

/// Acts as a daemon that waits for a worker that hangs.
fn supervise() -> anyhow::Result<()> {
    let audio = std::env::args_os().nth(2).context("audio is required")?;
    let executable = std::env::current_exe()?;
    let model = Recognizer {
        name: ModelName::new("fake"),
        languages: Vec::new(),
        limits: SegmentLimits {
            shortest: Duration::from_secs(1),
            longest: Duration::from_secs(2),
        },
        program: Program {
            dir: std::env::current_dir()?,
            command: vec![executable.display().to_string(), "normal".to_string()],
        },
    };
    let segment = Segment {
        audio: Audio {
            path: PathBuf::from(audio),
            length: Duration::from_secs(1),
        },
        language: None,
    };
    let workers = Workers::new(Limits::default());
    tokio::runtime::Runtime::new()?.block_on(workers.recognize(&model, segment))?;
    Ok(())
}

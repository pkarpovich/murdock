//! A worker for the tests. Its argument says how it starts and ends. The file name of the audio
//! says how it answers.

use std::fs::OpenOptions;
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
        "listen" => return listen(),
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

/// Hears a word in each sound of a WAV file, Russian in a quiet one and English in a loud one.
/// The directory in the second argument has the log of the requests. It can hold a file `hold`,
/// which stops the answers, and a file `faults` with the kinds of the next answers.
fn listen() -> anyhow::Result<()> {
    let dir = PathBuf::from(
        std::env::args_os()
            .nth(2)
            .context("a directory is required")?,
    );
    send(&json!({"type": "ready", "protocol": 1}))?;
    for line in std::io::stdin().lock().lines() {
        let request: Value = serde_json::from_str(&line?)?;
        let audio = Path::new(request["audio"].as_str().context("no audio")?);
        let mut log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("log"))?;
        writeln!(log, "{} {}", audio.display(), request["language"])?;
        while dir.join("hold").exists() {
            std::thread::sleep(Duration::from_millis(5));
        }
        let id = &request["id"];
        let faults = std::fs::read_to_string(dir.join("faults")).unwrap_or_default();
        if let Some((fault, rest)) = faults.split_once(' ') {
            std::fs::write(dir.join("faults"), rest)?;
            if fault == "exit" {
                std::process::exit(4);
            }
            send(&json!({"type": "error", "id": id, "kind": fault, "message": "a reason"}))?;
            continue;
        }
        let mut words = Vec::new();
        let mut turns = Vec::new();
        for Sound { peak, start, end } in sounds(audio)? {
            let (text, speaker) = if peak < 5000 {
                ("превосходительство", "first")
            } else {
                ("internationalization", "second")
            };
            words.push(json!({"text": text, "start": start, "end": end}));
            turns.push(json!({"speaker": speaker, "start": start, "end": end}));
        }
        if request["type"] == "diarize" {
            send(&json!({"type": "turns", "id": id, "turns": turns}))?;
        } else {
            send(&json!({"type": "words", "id": id, "words": words}))?;
        }
    }
    Ok(())
}

struct Sound {
    peak: u16,
    start: f64,
    end: f64,
}

/// A silence of 0.1 s ends a sound.
fn sounds(audio: &Path) -> anyhow::Result<Vec<Sound>> {
    let mut sounds: Vec<Sound> = Vec::new();
    let samples = hound::WavReader::open(audio)?.into_samples::<i16>();
    for (number, sample) in (0_u32..).zip(samples) {
        let peak = sample?.unsigned_abs();
        let time = f64::from(number) / 16_000.0;
        if peak < 1000 {
            continue;
        }
        match sounds.last_mut() {
            Some(sound) if time - sound.end < 0.1 => {
                sound.end = time;
                sound.peak = sound.peak.max(peak);
            }
            Some(_) | None => sounds.push(Sound {
                peak,
                start: time,
                end: time,
            }),
        }
    }
    Ok(sounds)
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

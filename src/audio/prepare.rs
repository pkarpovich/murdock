use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;
use tokio::time::timeout;
use uuid::Uuid;

use crate::files::{ANSWER_LIMIT, FileError, Location, Pulse, ask};

const DECODE_LIMIT: Duration = Duration::from_mins(30);
const COPY_BLOCK: usize = 1024 * 1024;

/// Decodes a source into one 16 kHz mono WAV file, with all channels mixed. ffmpeg reads only a local
/// copy: from a storage that goes away it makes a short file and reports no error.
///
/// # Errors
/// When the source is not available or has no usable audio.
pub async fn prepare(source: &Location, dir: &Path) -> Result<PathBuf, FileError> {
    // An attempt that was stopped can leave a copy here, and it can be as large as the free space.
    match tokio::fs::remove_dir_all(dir).await {
        Err(error) if error.kind() != ErrorKind::NotFound => return Err(local(dir, &error)),
        Ok(()) | Err(_) => {}
    }
    if let Err(error) = tokio::fs::create_dir_all(dir).await {
        return Err(local(dir, &error));
    }
    // An attempt that was given up can still wake up, so each one has its own name.
    let copy = dir.join(format!("source-{}", Uuid::now_v7()));
    let target = copy.clone();
    ask(source, ANSWER_LIMIT, move |source, pulse| {
        copy_source(source, &target, pulse)
    })
    .await?;
    check_audio(&copy).await?;
    let track = decode(&copy, dir).await?;
    if let Err(error) = tokio::fs::remove_file(&copy).await {
        return Err(local(&copy, &error));
    }
    Ok(track)
}

/// The copy does not take over the mode of the source: a copy that cannot be written would stop the
/// next attempt.
fn copy_source(source: &Location, copy: &Path, pulse: &Pulse) -> Result<(), FileError> {
    source.check_root()?;
    let metadata = match std::fs::metadata(source.path()) {
        Ok(metadata) => metadata,
        Err(error) => return Err(source.explain(&error)),
    };
    if !metadata.is_file() {
        let problem = format!("`{}` is not a file", source.path().display());
        return Err(FileError::Failed(problem));
    }
    let input = match File::open(source.path()) {
        Ok(input) => input,
        Err(error) => return Err(source.explain(&error)),
    };
    pulse.beat()?;
    let copied = save(input, (source, copy), pulse)?;
    check_size(copied, metadata.len())
}

/// Leaves no file after an error: while the job waits, half a copy would keep the disk full.
fn save(
    input: impl Read,
    (source, copy): (&Location, &Path),
    pulse: &Pulse,
) -> Result<u64, FileError> {
    let result = transfer(input, (source, copy), pulse);
    if result.is_err()
        && let Err(error) = std::fs::remove_file(copy)
    {
        tracing::debug!(%error, "removing an unfinished copy");
    }
    result
}

fn transfer(
    mut input: impl Read,
    (source, copy): (&Location, &Path),
    pulse: &Pulse,
) -> Result<u64, FileError> {
    let mut output = match File::create_new(copy) {
        Ok(output) => output,
        Err(error) => return Err(local(copy, &error)),
    };
    let mut buffer = vec![0; COPY_BLOCK];
    let mut copied = 0;
    loop {
        let count = match input.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(source.explain(&error)),
        };
        pulse.beat()?;
        if let Err(error) = output.write_all(&buffer[..count]) {
            return Err(local(copy, &error));
        }
        copied += count as u64;
    }
    Ok(copied)
}

fn check_size(copied: u64, expected: u64) -> Result<(), FileError> {
    if copied == expected {
        return Ok(());
    }
    let problem = format!("the copy of the source has {copied} bytes, not {expected}");
    Err(FileError::Unavailable(problem))
}

async fn check_audio(copy: &Path) -> Result<(), FileError> {
    let mut command = Command::new("ffprobe");
    command
        .args(["-v", "error", "-select_streams", "a:0"])
        .args(["-show_entries", "stream=index", "-of", "csv=p=0"])
        .arg(copy);
    let output = run(command).await?;
    if output.trim().is_empty() {
        return Err(FileError::Failed("the source has no audio".to_string()));
    }
    Ok(())
}

async fn decode(copy: &Path, dir: &Path) -> Result<PathBuf, FileError> {
    let track = dir.join("track-1.wav");
    let mut command = Command::new("ffmpeg");
    command
        .args(["-nostdin", "-v", "error", "-y", "-i"])
        .arg(copy)
        .args(["-map", "0:a:0", "-ac", "1", "-ar", "16000"])
        .args(["-c:a", "pcm_s16le", "-f", "wav"])
        .arg(track.with_extension("part"));
    run(command).await?;
    if let Err(error) = keep(&track).await {
        return Err(local(&track, &error));
    }
    Ok(track)
}

/// The database must not know a track that a loss of power can still take away.
async fn keep(track: &Path) -> std::io::Result<()> {
    let part = track.with_extension("part");
    tokio::fs::File::open(&part).await?.sync_all().await?;
    tokio::fs::rename(&part, track).await?;
    let Some(dir) = track.parent() else {
        return Ok(());
    };
    tokio::fs::File::open(dir).await?.sync_all().await
}

async fn run(mut command: Command) -> Result<String, FileError> {
    command.stdin(Stdio::null()).kill_on_drop(true);
    let name = command.as_std().get_program().display().to_string();
    let output = match timeout(DECODE_LIMIT, command.output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => return Err(FileError::Failed(format!("{name}: {error}"))),
        Err(_) => {
            let minutes = DECODE_LIMIT.as_secs() / 60;
            let problem = format!("{name} did not end in {minutes} min");
            return Err(FileError::Failed(problem));
        }
    };
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let log = String::from_utf8_lossy(&output.stderr);
    let problem = format!(
        "{name}: {}",
        log.lines().next_back().unwrap_or("no message")
    );
    if log.contains("No space left on device") {
        return Err(FileError::Unavailable(problem));
    }
    Err(FileError::Failed(problem))
}

fn local(path: &Path, error: &std::io::Error) -> FileError {
    FileError::Unavailable(format!("`{}`: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use hound::WavReader;

    use super::*;
    use crate::audio::testing::{LOUD, write_wav};
    use crate::files::testing::{location, pulse};

    fn peak(track: &Path) -> i16 {
        let mut reader = WavReader::open(track).unwrap();
        assert_eq!(
            (reader.spec().sample_rate, reader.spec().channels),
            (16_000, 1)
        );
        assert_eq!(reader.len(), 16_000);
        let mut peak = 0;
        for sample in reader.samples::<i16>() {
            peak = sample.unwrap().max(peak);
        }
        peak
    }

    #[tokio::test]
    async fn channels_become_one_mix() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.wav");
        let mut samples = Vec::new();
        for _ in 0..16_000 {
            samples.extend([LOUD, 1000]);
        }
        write_wav(&source, &samples, 2);
        let source = location(None, &source);
        let work = dir.path().join("work");
        let track = prepare(&source, &work).await.unwrap();
        assert_eq!(peak(&track), 2000);
        assert_eq!(std::fs::read_dir(&work).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn the_audio_of_a_video_is_used() {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("video.mp4");
        let mut command = Command::new("ffmpeg");
        command
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=size=32x32:rate=5",
            ])
            .args(["-f", "lavfi", "-i", "sine=sample_rate=44100", "-t", "1"])
            .args(["-c:v", "mpeg4", "-c:a", "pcm_s16le", "-f", "mov"])
            .arg(&video);
        run(command).await.unwrap();
        let source = location(None, &video);
        let track = prepare(&source, &dir.path().join("work")).await.unwrap();
        assert!(peak(&track) > 1000);
    }

    #[tokio::test]
    async fn each_problem_has_its_kind() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let write = |name: &str| {
            let path = root.join(name);
            std::fs::write(&path, "this is not audio").unwrap();
            path
        };
        let text = write("text.mp3");
        let closed = write("closed.mp3");
        let closed_mode = std::os::unix::fs::PermissionsExt::from_mode(0o000);
        std::fs::set_permissions(&closed, closed_mode).unwrap();
        let silent = root.join("silent.mp4");
        let mut command = Command::new("ffmpeg");
        command
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=size=32x32:rate=5",
            ])
            .args(["-t", "1", "-c:v", "mpeg4"])
            .arg(&silent);
        run(command).await.unwrap();
        let empty = dir.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        let cases = [
            (&root, text, "failed: ffprobe: "),
            (&root, silent, "failed: the source has no audio"),
            (&root, root.join("missing.mp3"), "failed: `"),
            (&root, root.clone(), "failed: `"),
            (&root, closed, "unavailable: `"),
            (&empty, empty.join("a.mp3"), "unavailable: the storage `"),
        ];
        for (root, path, expected) in cases {
            let source = location(Some(root), &path);
            let result = prepare(&source, &dir.path().join("work")).await;
            let error = match result.unwrap_err() {
                FileError::Unavailable(problem) => format!("unavailable: {problem}"),
                FileError::Failed(problem) => format!("failed: {problem}"),
            };
            assert!(error.starts_with(expected), "{path:?}: {error}");
        }
    }

    #[test]
    fn a_source_that_was_cut_off_is_not_used() {
        check_size(4, 4).unwrap();
        match check_size(4, 8).unwrap_err() {
            FileError::Unavailable(problem) => assert!(problem.contains("4 bytes, not 8")),
            FileError::Failed(problem) => panic!("{problem}"),
        }
    }

    #[tokio::test]
    async fn a_read_only_source_is_prepared_over_the_copy_of_a_stopped_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let read_only = || std::os::unix::fs::PermissionsExt::from_mode(0o444);
        let recording = dir.path().join("talk.wav");
        write_wav(&recording, &vec![LOUD; 16_000], 1);
        std::fs::set_permissions(&recording, read_only()).unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir(&work).unwrap();
        let left = work.join("source-left");
        std::fs::write(&left, "half").unwrap();
        std::fs::set_permissions(&left, read_only()).unwrap();
        let track = prepare(&location(None, &recording), &work).await.unwrap();
        assert!(peak(&track) > 1000);
        assert!(!left.exists());
    }

    #[test]
    fn a_copy_that_was_given_up_makes_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let recording = dir.path().join("talk.wav");
        std::fs::write(&recording, "audio").unwrap();
        let copy = dir.path().join("copy");
        let (given_up, beats) = pulse();
        drop(beats);
        // Something at this name shows that the call does not even touch it.
        std::fs::write(&copy, "other").unwrap();
        copy_source(&location(None, &recording), &copy, &given_up).unwrap_err();
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "other");
    }

    /// Gives one block and then the error of a disk that went away.
    struct Broken(bool);

    impl Read for Broken {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if std::mem::replace(&mut self.0, true) {
                return Err(std::io::Error::from_raw_os_error(5));
            }
            Ok(buffer.len())
        }
    }

    #[test]
    fn a_copy_that_fails_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("copy");
        let source = location(None, &dir.path().join("talk.wav"));
        let (pulse, _beats) = pulse();
        save(Broken(false), (&source, &copy), &pulse).unwrap_err();
        assert!(!copy.exists());
    }
}

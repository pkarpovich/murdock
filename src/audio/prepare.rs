use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;
use tokio::time::timeout;

use crate::files::{ANSWER_LIMIT, FileError, Location, ask};
use crate::request::Speakers;

const DECODE_LIMIT: Duration = Duration::from_mins(30);

/// Decodes a source into 16 kHz mono WAV files, one for each track. ffmpeg reads only a local
/// copy: from a storage that goes away it makes a short file and reports no error.
///
/// # Errors
/// When the source is not available or has no usable audio.
pub async fn prepare(
    source: &Location,
    speakers: Speakers,
    dir: &Path,
) -> Result<Vec<PathBuf>, FileError> {
    if let Err(error) = tokio::fs::create_dir_all(dir).await {
        return Err(local(dir, &error));
    }
    let copy = dir.join("source");
    copy_source(source, &copy).await?;
    let channels = count_channels(&copy).await?;
    let filters = match speakers {
        Speakers::None | Speakers::Voice => vec!["anull"],
        Speakers::Channel => {
            if channels != 2 {
                let problem = format!("`speakers: channel` needs 2 channels, not {channels}");
                return Err(FileError::Failed(problem));
            }
            vec!["pan=mono|c0=c0", "pan=mono|c0=c1"]
        }
    };
    let tracks = decode(&copy, &filters, dir).await?;
    if let Err(error) = tokio::fs::remove_file(&copy).await {
        return Err(local(&copy, &error));
    }
    Ok(tracks)
}

async fn copy_source(source: &Location, copy: &Path) -> Result<(), FileError> {
    let expected = ask(source, ANSWER_LIMIT, size).await?;
    match tokio::fs::copy(source.path(), copy).await {
        Ok(_) => check_size(copy, expected).await,
        Err(error) => {
            ask(source, ANSWER_LIMIT, move |source| {
                Err(source.explain(&error))
            })
            .await
        }
    }
}

fn size(source: &Location) -> Result<u64, FileError> {
    source.check_root()?;
    match std::fs::metadata(source.path()) {
        Ok(metadata) if metadata.is_file() => Ok(metadata.len()),
        Ok(_) => {
            let problem = format!("`{}` is not a file", source.path().display());
            Err(FileError::Failed(problem))
        }
        Err(error) => Err(source.explain(&error)),
    }
}

async fn check_size(copy: &Path, expected: u64) -> Result<(), FileError> {
    let size = match tokio::fs::metadata(copy).await {
        Ok(metadata) => metadata.len(),
        Err(error) => return Err(local(copy, &error)),
    };
    if size == expected {
        return Ok(());
    }
    let problem = format!("the copy of the source has {size} bytes, not {expected}");
    Err(FileError::Unavailable(problem))
}

async fn count_channels(copy: &Path) -> Result<u32, FileError> {
    let mut command = Command::new("ffprobe");
    command
        .args(["-v", "error", "-select_streams", "a:0"])
        .args(["-show_entries", "stream=channels", "-of", "csv=p=0"])
        .arg(copy);
    let output = run(command).await?;
    let Some(channels) = output.lines().next() else {
        return Err(FileError::Failed("the source has no audio".to_string()));
    };
    match channels.trim_end_matches(',').parse() {
        Ok(channels) => Ok(channels),
        Err(_) => Err(FileError::Failed(format!(
            "ffprobe gave `{channels}` as the channel count"
        ))),
    }
}

async fn decode(copy: &Path, filters: &[&str], dir: &Path) -> Result<Vec<PathBuf>, FileError> {
    let mut command = Command::new("ffmpeg");
    command
        .args(["-nostdin", "-v", "error", "-y", "-i"])
        .arg(copy);
    let mut tracks = Vec::new();
    for (index, filter) in filters.iter().enumerate() {
        let track = dir.join(format!("track-{}.wav", index + 1));
        command
            .args(["-map", "0:a:0", "-af", filter, "-ac", "1", "-ar", "16000"])
            .args(["-c:a", "pcm_s16le", "-f", "wav"])
            .arg(track.with_extension("part"));
        tracks.push(track);
    }
    run(command).await?;
    for track in &tracks {
        if let Err(error) = tokio::fs::rename(track.with_extension("part"), track).await {
            return Err(local(track, &error));
        }
    }
    Ok(tracks)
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
    use crate::files::testing::location;

    fn peaks(tracks: &[PathBuf]) -> Vec<i16> {
        let mut peaks = Vec::new();
        for track in tracks {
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
            peaks.push(peak);
        }
        peaks
    }

    #[tokio::test]
    async fn channels_become_tracks_or_a_mix() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.wav");
        let mut samples = Vec::new();
        for _ in 0..16_000 {
            samples.extend([LOUD, 1000]);
        }
        write_wav(&source, &samples, 2);
        let source = location(None, &source);
        let work = dir.path().join("work");
        let cases = [
            (Speakers::Channel, vec![LOUD, 1000]),
            (Speakers::None, vec![2000]),
            (Speakers::Voice, vec![2000]),
        ];
        for (speakers, expected) in cases {
            let tracks = prepare(&source, speakers, &work).await.unwrap();
            assert_eq!(peaks(&tracks), expected, "{speakers:?}");
            assert!(!work.join("source").exists());
        }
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
        let tracks = prepare(&source, Speakers::None, &dir.path().join("work"))
            .await
            .unwrap();
        assert!(peaks(&tracks)[0] > 1000);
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
        let mono = root.join("mono.wav");
        write_wav(&mono, &[LOUD; 1600], 1);
        let empty = dir.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        let cases = [
            (&root, text, "failed: ffprobe: "),
            (
                &root,
                mono,
                "failed: `speakers: channel` needs 2 channels, not 1",
            ),
            (&root, root.join("missing.mp3"), "failed: `"),
            (&root, root.clone(), "failed: `"),
            (&root, closed, "unavailable: `"),
            (&empty, empty.join("a.mp3"), "unavailable: the storage `"),
        ];
        for (root, path, expected) in cases {
            let source = location(Some(root), &path);
            let result = prepare(&source, Speakers::Channel, &dir.path().join("work")).await;
            let error = match result.unwrap_err() {
                FileError::Unavailable(problem) => format!("unavailable: {problem}"),
                FileError::Failed(problem) => format!("failed: {problem}"),
            };
            assert!(error.starts_with(expected), "{path:?}: {error}");
        }
    }

    #[tokio::test]
    async fn a_source_that_was_cut_off_is_not_used() {
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("copy");
        std::fs::write(&copy, "half").unwrap();
        check_size(&copy, 4).await.unwrap();
        match check_size(&copy, 8).await.unwrap_err() {
            FileError::Unavailable(problem) => assert!(problem.contains("4 bytes, not 8")),
            FileError::Failed(problem) => panic!("{problem}"),
        }
    }
}

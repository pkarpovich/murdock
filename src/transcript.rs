use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use uuid::Uuid;

use crate::files::{FileError, Location, Pulse};
use crate::speech::{Turn, Utterance, Word};

const LONGEST_PAUSE: f64 = 1.5;
const LEAST_PAUSE: f64 = 0.1;
const PAUSE_DISTANCE: f64 = 0.5;

/// Groups the words of a track by the voice that says them.
#[must_use]
pub fn by_voice(words: Vec<Word>, mut turns: Vec<Turn>) -> Vec<Utterance> {
    turns.sort_by(|a, b| a.start.total_cmp(&b.start));
    let mut voices = voices(&words, &turns);
    move_changes(&words, &mut voices);

    let mut numbers = BTreeMap::new();
    let mut utterances: Vec<Utterance> = Vec::new();
    for (word, voice) in words.into_iter().zip(voices) {
        let next = u32::try_from(numbers.len() + 1).unwrap_or(u32::MAX);
        let speaker = Some(*numbers.entry(voice).or_insert(next));
        match utterances.last_mut() {
            Some(utterance) if utterance.speaker == speaker => add(utterance, word),
            Some(_) | None => utterances.push(begin(word, speaker)),
        }
    }
    utterances
}

/// Groups the words of a track by its pauses.
#[must_use]
pub fn by_pause(words: Vec<Word>) -> Vec<Utterance> {
    let mut utterances: Vec<Utterance> = Vec::new();
    for word in words {
        match utterances.last_mut() {
            Some(utterance) if word.start - utterance.end <= LONGEST_PAUSE => add(utterance, word),
            Some(_) | None => utterances.push(begin(word, None)),
        }
    }
    utterances
}

/// Puts the utterances of all tracks in the order of speech. Only a job of an older version has more
/// than one track.
#[must_use]
pub fn merge(tracks: Vec<Vec<Utterance>>) -> Vec<Utterance> {
    let mut utterances = Vec::new();
    for track in tracks {
        utterances.extend(track);
    }
    utterances.sort_by(|a, b| a.start.total_cmp(&b.start));
    utterances
}

#[must_use]
pub fn render(utterances: &[Utterance]) -> String {
    let mut text = String::new();
    for Utterance {
        speaker,
        start,
        end,
        text: said,
        words: _,
    } in utterances
    {
        let speaker = match speaker {
            Some(number) => format!("Speaker {number}: "),
            None => String::new(),
        };
        let (start, end) = (clock(*start), clock(*end));
        writeln!(text, "[{start} - {end}] {speaker}{said}").expect("a string takes any text");
    }
    text
}

/// Where the transcript of a source is.
#[must_use]
pub fn path(source: &Location) -> PathBuf {
    source.path().with_extension("txt")
}

/// Replaces the transcript beside the source. A reader never sees half of it.
///
/// # Errors
/// When the directory of the source is not available or does not accept the file.
pub fn write(source: &Location, text: &str, pulse: &Pulse) -> Result<(), FileError> {
    source.check_root()?;
    pulse.beat()?;
    let path = path(source);
    let unfinished = unfinished(&path);
    let result = replace(source, (text, &path, &unfinished), pulse);
    if result.is_err()
        && let Err(error) = std::fs::remove_file(&unfinished)
    {
        tracing::debug!(%error, "removing an unfinished transcript");
    }
    result
}

fn replace(
    source: &Location,
    (text, path, unfinished): (&str, &Path, &Path),
    pulse: &Pulse,
) -> Result<(), FileError> {
    let written = (|| {
        let mut file = File::create_new(unfinished)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()
    })();
    if let Err(error) = written {
        return Err(source.explain(&error));
    }
    pulse.beat()?;
    match std::fs::rename(unfinished, path) {
        Ok(()) => Ok(()),
        Err(error) => Err(source.explain(&error)),
    }
}

/// Each attempt has its own name, because one that was given up can still wake up. The name is not
/// made from the name of the transcript, which can be too long for that.
fn unfinished(path: &Path) -> PathBuf {
    path.with_file_name(format!(".{}.murdock", Uuid::now_v7()))
}

fn begin(word: Word, speaker: Option<u32>) -> Utterance {
    Utterance {
        speaker,
        start: word.start,
        end: word.end,
        text: word.text.clone(),
        words: vec![word],
    }
}

fn add(utterance: &mut Utterance, word: Word) {
    utterance.text.push(' ');
    utterance.text.push_str(&word.text);
    utterance.end = word.end;
    utterance.words.push(word);
}

fn clock(seconds: f64) -> String {
    let seconds = Duration::try_from_secs_f64(seconds)
        .unwrap_or_default()
        .as_secs();
    let (hours, minutes) = (seconds / 3600, seconds / 60 % 60);
    format!("{hours:02}:{minutes:02}:{:02}", seconds % 60)
}

/// The voice of each word. Turns are in the order of their start.
fn voices(words: &[Word], turns: &[Turn]) -> Vec<String> {
    let mut voices = Vec::new();
    let mut last = None;
    for word in words {
        let middle = f64::midpoint(word.start, word.end);
        let started = turns.partition_point(|turn| turn.start <= middle);
        if let Some(turn) = turns[..started].last()
            && middle < turn.end
        {
            last = Some(&turn.speaker);
        }
        voices.push(last);
    }
    let mut first = None;
    for voice in &voices {
        if voice.is_some() {
            first = *voice;
            break;
        }
    }
    let mut known = Vec::new();
    for voice in voices {
        known.push(voice.or(first).cloned().unwrap_or_default());
    }
    known
}

/// Moves each change of voice to a clear pause near it. The model finds the change with an
/// error of a few tenths of a second, which puts the first or last word on the wrong side.
fn move_changes(words: &[Word], voices: &mut [String]) {
    let pause = |index: usize| words[index].start - words[index - 1].end;
    let mut run = 0;
    let mut change = 1;
    while change < words.len() {
        if voices[change] == voices[change - 1] {
            change += 1;
            continue;
        }
        let mut end = change + 1;
        while end < words.len() && voices[end] == voices[change] {
            end += 1;
        }
        let near = words[change].start;
        let (mut best, mut widest) = (change, pause(change));
        for index in run + 1..end {
            let middle = f64::midpoint(words[index - 1].end, words[index].start);
            let wide = pause(index);
            if (middle - near).abs() <= PAUSE_DISTANCE && wide >= LEAST_PAUSE && wide > widest {
                (best, widest) = (index, wide);
            }
        }
        if best < change {
            let after = voices[change].clone();
            voices[best..change].fill(after);
        } else {
            let before = voices[change - 1].clone();
            voices[change..best].fill(before);
        }
        run = best;
        change = best.max(change) + 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::testing::{location, pulse};

    fn words(words: &[(&str, f64, f64)]) -> Vec<Word> {
        let mut list = Vec::new();
        for (text, start, end) in words {
            list.push(Word {
                text: (*text).to_string(),
                start: *start,
                end: *end,
            });
        }
        list
    }

    fn turns(turns: &[(&str, f64, f64)]) -> Vec<Turn> {
        let mut list = Vec::new();
        for (speaker, start, end) in turns {
            list.push(Turn {
                speaker: (*speaker).to_string(),
                start: *start,
                end: *end,
            });
        }
        list
    }

    fn summary(utterances: &[Utterance]) -> String {
        let mut parts = Vec::new();
        for utterance in utterances {
            let speaker = utterance.speaker.unwrap_or_default();
            parts.push(format!("{speaker}: {}", utterance.text));
        }
        parts.join(" | ")
    }

    #[test]
    fn a_word_gets_the_voice_of_its_turn() {
        type Turns<'a> = &'a [(&'a str, f64, f64)];
        let said = [
            ("a", 1.0, 2.0),
            ("b", 2.0, 3.0),
            ("c", 3.0, 4.0),
            ("d", 4.0, 5.0),
        ];
        let cases: [(&str, Turns<'_>, &str); 7] = [
            ("no turns", &[], "1: a b c d"),
            (
                "two voices, numbered as they speak",
                &[("9", 0.0, 3.0), ("2", 3.0, 5.0)],
                "1: a b | 2: c d",
            ),
            (
                "turns in any order",
                &[("2", 3.0, 5.0), ("9", 0.0, 3.0)],
                "1: a b | 2: c d",
            ),
            (
                "words outside all turns",
                &[("9", 2.0, 3.0), ("2", 4.0, 5.0)],
                "1: a b c | 2: d",
            ),
            (
                "the turn with the latest start",
                &[("9", 0.0, 5.0), ("2", 2.0, 3.0)],
                "1: a | 2: b c d",
            ),
            ("turns without words", &[("9", 7.0, 8.0)], "1: a b c d"),
            (
                "the middle decides",
                &[("9", 0.0, 2.6), ("2", 2.6, 5.0)],
                "1: a b | 2: c d",
            ),
        ];
        for (name, list, expected) in cases {
            let found = by_voice(words(&said), turns(list));
            assert_eq!(summary(&found), expected, "{name}");
        }
    }

    #[test]
    fn a_change_moves_to_the_widest_pause_near_it() {
        type Words<'a> = &'a [(&'a str, f64, f64)];
        let cases: [(&str, Words<'_>, &str); 6] = [
            (
                "a pause before the change",
                &[("a", 0.0, 1.0), ("b", 1.3, 1.5), ("c", 1.5, 2.5)],
                "1: a | 2: b c",
            ),
            (
                "a pause after the change",
                &[("a", 0.0, 1.45), ("b", 1.5, 1.7), ("c", 1.9, 2.5)],
                "1: a b | 2: c",
            ),
            (
                "a pause that is too narrow",
                &[("a", 0.0, 1.0), ("b", 1.09, 1.5), ("c", 1.5, 2.5)],
                "1: a b | 2: c",
            ),
            (
                "a pause that is too far",
                &[("a", 0.0, 0.5), ("b", 0.9, 1.5), ("c", 1.5, 2.5)],
                "1: a b | 2: c",
            ),
            (
                "the first of two equal pauses",
                &[
                    ("a", 0.0, 1.0),
                    ("b", 1.25, 1.5),
                    ("c", 1.5, 1.75),
                    ("d", 2.0, 2.5),
                ],
                "1: a | 2: b c d",
            ),
            (
                "a wide pause at the change",
                &[("a", 0.0, 1.0), ("b", 1.1, 1.3), ("c", 1.6, 2.5)],
                "1: a b | 2: c",
            ),
        ];
        for (name, said, expected) in cases {
            let list = turns(&[("x", 0.0, 1.5), ("y", 1.5, 3.0)]);
            let found = by_voice(words(said), list);
            assert_eq!(summary(&found), expected, "{name}");
        }
    }

    #[test]
    fn a_moved_change_keeps_a_word_for_each_voice() {
        let said = [
            ("a", 0.0, 0.4),
            ("b", 0.6, 0.8),
            ("c", 0.8, 1.0),
            ("d", 1.3, 2.0),
        ];
        let list = turns(&[("x", 0.0, 0.5), ("y", 0.5, 0.8), ("z", 0.8, 2.0)]);
        let found = by_voice(words(&said), list);
        assert_eq!(summary(&found), "1: a | 2: b c | 3: d");
    }

    #[test]
    fn tracks_are_divided_by_pauses_and_ordered_by_time() {
        let left = words(&[("a", 0.0, 1.0), ("b", 2.5, 3.0), ("c", 4.6, 5.0)]);
        let right = words(&[("x", 2.0, 4.0), ("y", 4.1, 6.0)]);
        let found = merge(vec![by_pause(left), by_pause(right)]);
        assert_eq!(summary(&found), "0: a b | 0: x y | 0: c");
        assert_eq!(by_pause(Vec::new()), []);
    }

    #[test]
    fn a_line_has_whole_seconds_and_a_speaker_when_there_is_one() {
        let said = words(&[("Привет,", 5.9, 6.2), ("мир.", 3661.0, 3725.99)]);
        let mut utterances = by_pause(said);
        for utterance in &mut utterances {
            utterance.speaker = Some(2);
        }
        assert_eq!(
            render(&utterances),
            "[00:00:05 - 00:00:06] Speaker 2: Привет,\n[01:01:01 - 01:02:05] Speaker 2: мир.\n"
        );
        utterances.truncate(1);
        utterances[0].speaker = None;
        assert_eq!(render(&utterances), "[00:00:05 - 00:00:06] Привет,\n");
    }

    fn write(source: &Location, text: &str) -> Result<(), FileError> {
        let (pulse, _beats) = pulse();
        super::write(source, text, &pulse)
    }

    #[test]
    fn a_write_that_was_given_up_does_not_replace_the_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let source = location(None, &dir.path().join("talk.m4a"));
        write(&source, "new").unwrap();
        let (pulse, beats) = pulse();
        drop(beats);
        super::write(&source, "late", &pulse).unwrap_err();
        let found = std::fs::read_to_string(dir.path().join("talk.txt")).unwrap();
        assert_eq!(found, "new");
        assert_eq!(names(dir.path()), ["talk.txt"]);

        let transcript = path(&source);
        let unfinished = unfinished(&transcript);
        replace(&source, ("late", &transcript, &unfinished), &pulse).unwrap_err();
        let found = std::fs::read_to_string(&transcript).unwrap();
        assert_eq!(found, "new");
    }

    #[test]
    fn two_attempts_do_not_share_a_file() {
        let path = Path::new("/media/talk.txt");
        assert_ne!(unfinished(path), unfinished(path));
    }

    #[test]
    fn a_long_name_gets_its_transcript_or_fails_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let named = |letters, kind: &str| {
            let name = format!("{}.{kind}", "n".repeat(letters));
            location(None, &dir.path().join(name))
        };
        write(&named(251, "m4a"), "text").unwrap();
        match write(&named(252, "ts"), "text").unwrap_err() {
            FileError::Failed(_) => {}
            FileError::Unavailable(problem) => panic!("{problem}"),
        }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            names.push(entry.unwrap().file_name().into_string().unwrap());
        }
        names.sort();
        names
    }

    #[test]
    fn the_transcript_is_replaced_whole() {
        let dir = tempfile::tempdir().unwrap();
        let source = location(Some(dir.path()), &dir.path().join("talk.v2.m4a"));
        std::fs::write(source.path(), "").unwrap();
        for text in ["a long first text", "second"] {
            write(&source, text).unwrap();
            let found = std::fs::read_to_string(dir.path().join("talk.v2.txt")).unwrap();
            assert_eq!(found, text);
        }
        assert_eq!(names(dir.path()), ["talk.v2.m4a", "talk.v2.txt"]);
    }

    #[test]
    fn a_failed_write_keeps_the_old_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let source = location(None, &dir.path().join("talk.m4a"));
        write(&source, "old").unwrap();
        let mode = |mode| std::os::unix::fs::PermissionsExt::from_mode(mode);
        std::fs::set_permissions(dir.path(), mode(0o555)).unwrap();
        write(&source, "new").unwrap_err();
        std::fs::set_permissions(dir.path(), mode(0o755)).unwrap();
        let found = std::fs::read_to_string(dir.path().join("talk.txt")).unwrap();
        assert_eq!(found, "old");
    }

    #[test]
    fn a_storage_that_went_away_is_not_available() {
        let dir = tempfile::tempdir().unwrap();
        let source = location(Some(dir.path()), &dir.path().join("talk.m4a"));
        match write(&source, "text").unwrap_err() {
            FileError::Unavailable(_) => {}
            FileError::Failed(problem) => panic!("{problem}"),
        }
        assert_eq!(names(dir.path()), [""; 0]);
    }
}

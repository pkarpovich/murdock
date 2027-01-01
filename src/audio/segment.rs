use std::ops::Range;
use std::path::Path;
use std::time::Duration;

use hound::WavReader;

use super::RATE;
use crate::models::SegmentLimits;

const BLOCK: u64 = RATE / 200;
const STEP: u64 = 3 * BLOCK;
const FRAME: u64 = 6 * BLOCK;
const LEAST_TAIL: u64 = RATE;
const LEAST_SOUND: u64 = RATE * 3 / 10;
const DETECTION: SegmentLimits = SegmentLimits {
    shortest: Duration::from_secs(15),
    longest: Duration::from_secs(22),
};

/// The energy of a track in blocks of 5 ms. Every cut is at the start of a block.
#[derive(Debug, Default)]
pub struct Levels {
    blocks: Vec<u64>,
    samples: u64,
}

impl Levels {
    /// # Errors
    /// When the track cannot be read.
    pub fn read(track: &Path) -> hound::Result<Self> {
        let mut levels = Self::default();
        for sample in WavReader::open(track)?.samples::<i16>() {
            levels.push(sample?);
        }
        Ok(levels)
    }

    #[must_use]
    pub fn samples(&self) -> u64 {
        self.samples
    }

    /// A share of the whole segment: a language needs a good part of it.
    #[must_use]
    pub fn can_detect(&self, range: &Range<u64>) -> bool {
        self.sound(range) * 10 >= range.end - range.start
    }

    /// Not a share, which would lose a short phrase in a long segment.
    #[must_use]
    pub fn can_recognize(&self, range: &Range<u64>) -> bool {
        self.sound(range) >= LEAST_SOUND
    }

    /// Cuts a part of the track at its silences.
    #[must_use]
    pub fn segments(&self, range: Range<u64>, limits: SegmentLimits) -> Vec<Range<u64>> {
        let SegmentLimits { shortest, longest } = limits;
        let (shortest, longest) = (shortest.as_secs() * RATE, longest.as_secs() * RATE);
        let Range { mut start, end } = range;
        let mut segments = Vec::new();
        while start < end {
            let mut cut = end;
            if end - start > longest {
                cut = self.quiet_point(start + shortest..start + longest);
                if end - cut < LEAST_TAIL {
                    cut = end;
                }
            }
            segments.push(start..cut);
            start = cut;
        }
        segments
    }

    /// The start of the first silence in the range. Without one it is the last point of a silence
    /// that began before the range, and then the end of the range.
    fn quiet_point(&self, range: Range<u64>) -> u64 {
        let mut last = None;
        let mut after_sound = match range.start.checked_sub(STEP) {
            Some(before) => !self.is_silent(before),
            None => false,
        };
        let mut position = range.start;
        while position < range.end {
            let silent = self.is_silent(position);
            if silent && after_sound {
                return position;
            }
            if silent {
                last = Some(position);
            }
            after_sound = !silent;
            position += STEP;
        }
        if self.is_silent(range.end) {
            return range.end;
        }
        last.unwrap_or(range.end)
    }

    fn push(&mut self, sample: i16) {
        if self.samples.is_multiple_of(BLOCK) {
            self.blocks.push(0);
        }
        let amplitude = u64::from(sample.unsigned_abs());
        if let Some(block) = self.blocks.last_mut() {
            *block += amplitude * amplitude;
        }
        self.samples += 1;
    }

    fn sound(&self, range: &Range<u64>) -> u64 {
        let mut sound = 0;
        let mut start = range.start;
        while start < range.end {
            if !self.is_silent(start) {
                sound += FRAME.min(range.end - start);
            }
            start += FRAME;
        }
        sound
    }

    /// The mean power of the frame is under -40 dBFS, which is 1/10000 of the full scale.
    fn is_silent(&self, start: u64) -> bool {
        let end = (start + FRAME).min(self.samples);
        let mut energy = 0;
        for block in start / BLOCK..end.div_ceil(BLOCK) {
            let block = usize::try_from(block).expect("the blocks are in memory");
            energy += self.blocks[block];
        }
        energy * 10_000 < (end - start) << 30
    }
}

/// A detector can take long segments, but one of them must not hold two languages.
#[must_use]
pub fn detection_limits(detector: SegmentLimits) -> SegmentLimits {
    if detector.longest <= DETECTION.longest {
        detector
    } else {
        DETECTION
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::testing::{LOUD, write_wav};

    fn levels(parts: &[(i16, f64)]) -> Levels {
        let mut levels = Levels::default();
        for (amplitude, seconds) in parts {
            let count = Duration::from_secs_f64(*seconds).as_micros() * 16 / 1000;
            for _ in 0..count {
                levels.push(*amplitude);
            }
        }
        levels
    }

    fn limits(shortest: u64, longest: u64) -> SegmentLimits {
        SegmentLimits {
            shortest: Duration::from_secs(shortest),
            longest: Duration::from_secs(longest),
        }
    }

    #[test]
    fn a_track_is_cut_at_its_silences() {
        type Case<'a> = (&'a str, &'a [(i16, f64)], &'a [u64]);
        let cases: [Case<'_>; 10] = [
            ("empty", &[], &[]),
            ("short", &[(LOUD, 5.0)], &[5000]),
            ("exactly the longest", &[(LOUD, 22.0)], &[22_000]),
            ("no silence", &[(LOUD, 50.0)], &[22_000, 44_000, 50_000]),
            (
                "the first silence after the shortest",
                &[(LOUD, 5.0), (0, 1.0), (LOUD, 12.0), (0, 1.0), (LOUD, 9.0)],
                &[18_000, 28_000],
            ),
            (
                "a silence at the shortest",
                &[(LOUD, 14.0), (0, 2.0), (LOUD, 9.0)],
                &[15_960, 25_000],
            ),
            (
                "a silence from the shortest to the longest",
                &[(LOUD, 14.0), (0, 10.0), (LOUD, 9.0)],
                &[22_000, 33_000],
            ),
            (
                "a silence at the shortest and one after it",
                &[(LOUD, 14.0), (0, 2.0), (LOUD, 2.0), (0, 1.0), (LOUD, 9.0)],
                &[18_000, 28_000],
            ),
            ("a short tail", &[(LOUD, 22.9)], &[22_900]),
            ("a tail of a second", &[(LOUD, 23.0)], &[22_000, 23_000]),
        ];
        for (name, parts, expected) in cases {
            let levels = levels(parts);
            let mut ends = Vec::new();
            let mut start = 0;
            for segment in levels.segments(0..levels.samples(), limits(15, 22)) {
                assert_eq!(segment.start, start, "{name}");
                start = segment.end;
                ends.push(segment.end * 1000 / RATE);
            }
            assert_eq!(ends, expected, "{name}");
        }
    }

    #[test]
    fn a_span_inside_the_track_is_cut_from_its_start() {
        let levels = levels(&[(LOUD, 100.0)]);
        let segments = levels.segments(22 * RATE..60 * RATE, limits(15, 22));
        assert_eq!(segments, [22 * RATE..44 * RATE, 44 * RATE..60 * RATE]);
    }

    #[test]
    fn silence_is_under_40_db() {
        for (amplitude, silent) in [(0, true), (327, true), (328, false), (-328, false)] {
            assert_eq!(levels(&[(amplitude, 1.0)]).is_silent(0), silent);
        }
        assert!(!levels(&[(i16::MIN, 0.01)]).is_silent(0));
    }

    #[test]
    fn little_speech_is_recognized_but_not_used_to_detect() {
        let cases = [
            (8.0, 112.0, false, true),
            (12.1, 107.9, true, true),
            (0.27, 20.0, false, false),
            (0.3, 20.0, false, true),
            (0.0, 20.0, false, false),
        ];
        for (sound, silence, detect, recognize) in cases {
            let levels = levels(&[(LOUD, sound), (0, silence)]);
            let all = 0..levels.samples();
            assert_eq!(levels.can_detect(&all), detect, "{sound}");
            assert_eq!(levels.can_recognize(&all), recognize, "{sound}");
        }
    }

    #[test]
    fn a_detector_gets_short_segments() {
        assert_eq!(detection_limits(limits(80, 120)), limits(15, 22));
        assert_eq!(detection_limits(limits(8, 12)), limits(8, 12));
    }

    #[test]
    fn a_file_is_read_as_its_samples() {
        let dir = tempfile::tempdir().unwrap();
        let track = dir.path().join("track.wav");
        write_wav(&track, &[LOUD; 1000], 1);
        let levels = Levels::read(&track).unwrap();
        assert_eq!((levels.samples(), levels.blocks.len()), (1000, 13));
    }
}

pub mod prepare;
pub mod segment;

use std::ops::Range;
use std::path::Path;

use hound::{WavReader, WavWriter};

pub const RATE: u64 = 16_000;

/// Writes a part of a track, in samples. A file that exists is complete.
///
/// # Errors
/// When the track cannot be read or the part cannot be written.
pub fn cut(track: &Path, range: Range<u64>, part: &Path) -> hound::Result<()> {
    let mut reader = WavReader::open(track)?;
    let Ok(start) = u32::try_from(range.start) else {
        return Err(hound::Error::TooWide);
    };
    reader.seek(start)?;
    let unfinished = part.with_extension("part");
    let mut writer = WavWriter::create(&unfinished, reader.spec())?;
    let mut samples = reader.samples::<i16>();
    for _ in range {
        let Some(sample) = samples.next() else { break };
        writer.write_sample(sample?)?;
    }
    writer.finalize()?;
    std::fs::rename(unfinished, part)?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod testing {
    use hound::{SampleFormat, WavSpec, WavWriter};

    use super::{Path, RATE};

    pub const LOUD: i16 = 3000;

    pub fn write_wav(path: &Path, samples: &[i16], channels: u16) {
        let spec = WavSpec {
            channels,
            sample_rate: u32::try_from(RATE).expect("the rate is small"),
            bits_per_sample: 16,
            sample_format: SampleFormat::Int,
        };
        let mut writer = WavWriter::create(path, spec).expect("the test file is writable");
        for sample in samples {
            writer.write_sample(*sample).expect("the sample is written");
        }
        writer.finalize().expect("the test file is complete");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_part_has_the_samples_of_its_range() {
        let dir = tempfile::tempdir().unwrap();
        let track = dir.path().join("track.wav");
        let samples: Vec<i16> = (0..1000).collect();
        testing::write_wav(&track, &samples, 1);
        let part = dir.path().join("part.wav");
        for (range, expected) in [(100..300, 100..300), (900..1200, 900..1000)] {
            cut(&track, range, &part).unwrap();
            let mut found = Vec::new();
            for sample in WavReader::open(&part).unwrap().samples::<i16>() {
                found.push(sample.unwrap());
            }
            assert_eq!(found, samples[expected]);
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }
}

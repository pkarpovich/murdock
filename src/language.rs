use std::collections::BTreeMap;
use std::ops::Range;

use crate::audio::RATE;
use crate::models::{Language, ModelName};
use crate::speech::Span;

const LEAST_LABEL_LETTERS: usize = 8;
const LEAST_SPAN_LETTERS: usize = 80;
const LEAST_SPAN_SAMPLES: u64 = 30 * RATE;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Alphabet {
    Cyrillic,
    Latin,
}

impl Alphabet {
    fn other(self) -> Self {
        match self {
            Self::Cyrillic => Self::Latin,
            Self::Latin => Self::Cyrillic,
        }
    }

    fn of(language: &Language) -> Self {
        if language.as_str() == "ru" {
            Self::Cyrillic
        } else {
            Self::Latin
        }
    }
}

/// What the detector heard in a part of a track. A part without speech has no text.
#[derive(Debug, Clone)]
pub struct Heard {
    pub range: Range<u64>,
    pub text: String,
}

#[derive(Debug, Clone)]
struct Part {
    range: Range<u64>,
    alphabet: Alphabet,
    letters: usize,
}

/// Divides a track by language. A track in which no language was heard has no spans.
#[must_use]
pub fn spans(heard: &[Heard], models: &BTreeMap<Language, ModelName>) -> Vec<Span> {
    let mut parts = label(heard);
    join(&mut parts);
    // Every change joins the part to a neighbour, so the loop ends.
    while let Some(index) = weak(&parts) {
        parts[index].alphabet = parts[index].alphabet.other();
        join(&mut parts);
    }
    let mut spans = Vec::new();
    for Part {
        range,
        alphabet,
        letters: _,
    } in parts
    {
        for (language, model) in models {
            if Alphabet::of(language) == alphabet {
                spans.push(Span {
                    language: language.clone(),
                    model: model.clone(),
                    start: range.start,
                    end: range.end,
                });
                break;
            }
        }
    }
    spans
}

fn label(heard: &[Heard]) -> Vec<Part> {
    let mut parts = Vec::new();
    let mut last = None;
    for Heard { range, text } in heard {
        let (alphabet, letters) = read(text);
        last = alphabet.or(last);
        parts.push((range.clone(), last, letters));
    }
    let mut first = None;
    for (_, alphabet, _) in &parts {
        if alphabet.is_some() {
            first = *alphabet;
            break;
        }
    }
    let mut labelled = Vec::new();
    for (range, alphabet, letters) in parts {
        let Some(alphabet) = alphabet.or(first) else {
            return Vec::new();
        };
        labelled.push(Part {
            range,
            alphabet,
            letters,
        });
    }
    labelled
}

fn read(text: &str) -> (Option<Alphabet>, usize) {
    let (mut cyrillic, mut latin) = (0, 0);
    for letter in text.chars() {
        if ('\u{400}'..='\u{4ff}').contains(&letter) {
            cyrillic += 1;
        } else if letter.is_alphabetic() && letter < '\u{250}' {
            latin += 1;
        }
    }
    let letters = cyrillic + latin;
    if letters < LEAST_LABEL_LETTERS {
        (None, letters)
    } else if cyrillic >= latin {
        (Some(Alphabet::Cyrillic), letters)
    } else {
        (Some(Alphabet::Latin), letters)
    }
}

fn join(parts: &mut Vec<Part>) {
    parts.dedup_by(|next, part| {
        if next.alphabet != part.alphabet {
            return false;
        }
        part.range.end = next.range.end;
        part.letters += next.letters;
        true
    });
}

fn weak(parts: &[Part]) -> Option<usize> {
    let last = parts.len().checked_sub(1)?;
    if last == 0 {
        return None;
    }
    for (index, part) in parts.iter().enumerate().take(last).skip(1) {
        let samples = part.range.end - part.range.start;
        if samples < LEAST_SPAN_SAMPLES || part.letters < LEAST_SPAN_LETTERS {
            return Some(index);
        }
    }
    [0, last]
        .into_iter()
        .find(|index| parts[*index].letters < LEAST_SPAN_LETTERS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::testing::defaults;

    fn divide(heard: &[(u64, char, usize)]) -> String {
        let mut parts = Vec::new();
        let mut start = 0;
        for (seconds, letter, count) in heard {
            let end = start + seconds * RATE;
            parts.push(Heard {
                range: start..end,
                text: letter.to_string().repeat(*count),
            });
            start = end;
        }
        let mut found = Vec::new();
        let mut expected_start = 0;
        let models = defaults(&[("ru", "ru-model"), ("en", "en-model")]).recognition;
        for span in spans(&parts, &models) {
            assert_eq!(span.start, expected_start);
            assert_eq!(span.model.as_str(), format!("{}-model", span.language));
            expected_start = span.end;
            found.push(format!(
                "{} {}",
                span.language,
                (span.end - span.start) / RATE
            ));
        }
        found.join(", ")
    }

    #[test]
    fn weak_spans_take_the_language_beside_them() {
        type Case<'a> = (&'a str, &'a [(u64, char, usize)], &'a str);
        let cases: [Case<'_>; 12] = [
            ("nothing", &[], ""),
            ("silence", &[(20, 'я', 0), (20, 'z', 7)], ""),
            ("one language", &[(20, 'я', 9), (20, 'я', 9)], "ru 40"),
            (
                "two languages",
                &[(40, 'я', 300), (40, 'z', 300)],
                "ru 40, en 40",
            ),
            (
                "unknown after a known one",
                &[(40, 'я', 300), (40, 'z', 7), (40, 'z', 300)],
                "ru 80, en 40",
            ),
            (
                "unknown at the start",
                &[(40, 'я', 0), (40, 'z', 300), (40, 'я', 300)],
                "en 80, ru 40",
            ),
            ("two weak spans", &[(20, 'я', 40), (20, 'z', 40)], "en 40"),
            (
                "short spans in a row",
                &[
                    (20, 'я', 200),
                    (20, 'z', 200),
                    (20, 'я', 200),
                    (20, 'z', 200),
                ],
                "ru 60, en 20",
            ),
            (
                "a short span between two of one language",
                &[(40, 'я', 300), (29, 'z', 300), (40, 'я', 300)],
                "ru 109",
            ),
            (
                "a long span with few letters",
                &[(40, 'я', 300), (60, 'z', 79), (40, 'я', 300)],
                "ru 140",
            ),
            (
                "a strong inner span",
                &[(40, 'я', 300), (30, 'z', 80), (40, 'я', 300)],
                "ru 40, en 30, ru 40",
            ),
            (
                "few letters at the end",
                &[(40, 'я', 300), (40, 'z', 79)],
                "ru 80",
            ),
        ];
        for (name, heard, expected) in cases {
            assert_eq!(divide(heard), expected, "{name}");
        }
    }

    #[test]
    fn the_alphabet_with_more_letters_gives_the_label() {
        let cases = [
            ("Привет, 2027!", None),
            ("привет всем", Some(Alphabet::Cyrillic)),
            ("мы deploy", Some(Alphabet::Latin)),
            ("пять five", Some(Alphabet::Cyrillic)),
            ("où est l’été", Some(Alphabet::Latin)),
        ];
        for (text, expected) in cases {
            assert_eq!(read(text).0, expected, "{text}");
        }
    }
}

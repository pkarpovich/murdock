use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::models::Language;
use crate::speech::{Turn, Word};

pub const VERSION: u32 = 1;

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Task {
    Recognize {
        audio: PathBuf,
        #[serde(skip_serializing_if = "Option::is_none")]
        language: Option<Language>,
    },
    Diarize {
        audio: PathBuf,
    },
}

#[derive(Serialize)]
pub struct Request<'a> {
    pub id: &'a str,
    #[serde(flatten)]
    pub task: &'a Task,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Unavailable,
    Failed,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Answer {
    Ready {
        protocol: u32,
    },
    Words {
        id: String,
        words: Vec<Word>,
    },
    Turns {
        id: String,
        turns: Vec<Turn>,
    },
    Error {
        id: String,
        kind: Kind,
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_is_written_as_in_the_document() {
        let language = Language::try_from("ru".to_string()).unwrap();
        let cases = [
            (
                Task::Recognize {
                    audio: PathBuf::from("/a.wav"),
                    language: Some(language),
                },
                r#"{"id":"1","type":"recognize","audio":"/a.wav","language":"ru"}"#,
            ),
            (
                Task::Recognize {
                    audio: PathBuf::from("/a.wav"),
                    language: None,
                },
                r#"{"id":"1","type":"recognize","audio":"/a.wav"}"#,
            ),
            (
                Task::Diarize {
                    audio: PathBuf::from("/a.wav"),
                },
                r#"{"id":"1","type":"diarize","audio":"/a.wav"}"#,
            ),
        ];
        for (task, expected) in cases {
            let request = Request {
                id: "1",
                task: &task,
            };
            assert_eq!(serde_json::to_string(&request).unwrap(), expected);
        }
    }
}

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// A language code such as `ru`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Language(String);

impl TryFrom<String> for Language {
    type Error = String;

    fn try_from(code: String) -> Result<Self, Self::Error> {
        let letters = code.bytes().all(|byte| byte.is_ascii_lowercase());
        if code.len() == 2 && letters {
            return Ok(Self(code));
        }
        Err(format!("`{code}` is not a two-letter language code"))
    }
}

impl From<Language> for String {
    fn from(language: Language) -> Self {
        language.0
    }
}

impl Language {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Language {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ModelName(String);

impl ModelName {
    #[must_use]
    pub fn new(name: &str) -> Self {
        Self(name.to_string())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ModelName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What a request says about the model of a step.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(from = "String")]
pub enum Choice {
    Default,
    Named(ModelName),
}

const DEFAULT: &str = "default";

impl From<String> for Choice {
    fn from(text: String) -> Self {
        if text == DEFAULT {
            return Self::Default;
        }
        Self::Named(ModelName(text))
    }
}

/// The models that `default` in a request stands for.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Defaults {
    pub speaker_model: Option<ModelName>,
    #[serde(flatten)]
    pub recognition: BTreeMap<Language, ModelName>,
}

/// How to start a worker. The command is relative to the directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    pub dir: PathBuf,
    pub command: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentLimits {
    pub shortest: Duration,
    pub longest: Duration,
}

#[derive(Debug, Clone)]
pub struct Recognizer {
    pub name: ModelName,
    pub languages: Vec<Language>,
    pub limits: SegmentLimits,
    pub program: Program,
}

#[derive(Debug, Clone)]
pub struct Diarizer {
    pub name: ModelName,
    pub program: Program,
}

#[derive(Debug, thiserror::Error)]
pub enum ModelsError {
    #[error("`{path}` could not be read")]
    Unreadable {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("the descriptor `{path}` is not valid")]
    Syntax {
        path: PathBuf,
        source: Box<toml::de::Error>,
    },
    #[error("the descriptor `{path}` is not valid: {problem}")]
    Value {
        path: PathBuf,
        problem: &'static str,
    },
    #[error("two descriptors have the name `{0}`")]
    Duplicate(ModelName),
    #[error("more than one model is a detector: `{0}` and `{1}`")]
    Detectors(ModelName, ModelName),
    #[error("the default model `{model}` for `{language}` does not exist")]
    MissingDefault {
        language: Language,
        model: ModelName,
    },
    #[error("the default speaker model `{0}` does not exist")]
    MissingSpeakerDefault(ModelName),
    #[error("the default model `{model}` does not support `{language}`")]
    WrongDefault {
        language: Language,
        model: ModelName,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Task {
    Recognize,
    Diarize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Descriptor {
    name: ModelName,
    task: Task,
    #[serde(default)]
    languages: Vec<Language>,
    segment_seconds: Option<u32>,
    min_segment_seconds: Option<u32>,
    #[serde(default)]
    detector: bool,
    command: Vec<String>,
}

/// The installed models and the default ones.
#[derive(Debug)]
pub struct Models {
    recognizers: BTreeMap<ModelName, Recognizer>,
    detector: Option<ModelName>,
    diarizers: BTreeMap<ModelName, Diarizer>,
    defaults: Defaults,
}

impl Models {
    /// Reads every `*/models/*.toml` under `dir`.
    ///
    /// # Errors
    /// When a descriptor is not valid or the set of models is contradictory.
    pub fn load(dir: &Path, defaults: &Defaults) -> Result<Self, ModelsError> {
        let mut models = Self {
            recognizers: BTreeMap::new(),
            detector: None,
            diarizers: BTreeMap::new(),
            defaults: defaults.clone(),
        };
        for worker in entries(dir)? {
            let descriptors = worker.join("models");
            if !descriptors.is_dir() {
                continue;
            }
            for path in entries(&descriptors)? {
                if path
                    .extension()
                    .is_some_and(|extension| extension == "toml")
                {
                    models.add(&path, &worker)?;
                }
            }
        }
        models.check_defaults()?;
        Ok(models)
    }

    #[must_use]
    pub fn recognizer(&self, name: &ModelName) -> Option<&Recognizer> {
        self.recognizers.get(name)
    }

    #[must_use]
    pub fn detector(&self) -> Option<&Recognizer> {
        self.recognizers.get(self.detector.as_ref()?)
    }

    #[must_use]
    pub fn diarizer(&self, name: &ModelName) -> Option<&Diarizer> {
        self.diarizers.get(name)
    }

    pub fn recognizers(&self) -> impl Iterator<Item = &Recognizer> {
        self.recognizers.values()
    }

    pub fn diarizers(&self) -> impl Iterator<Item = &Diarizer> {
        self.diarizers.values()
    }

    #[must_use]
    pub fn default_for(&self, language: &Language) -> Option<&ModelName> {
        self.defaults.recognition.get(language)
    }

    #[must_use]
    pub fn default_speaker_model(&self) -> Option<&ModelName> {
        self.defaults.speaker_model.as_ref()
    }

    fn add(&mut self, path: &Path, worker: &Path) -> Result<(), ModelsError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(source) => return Err(unreadable(path, source)),
        };
        let descriptor: Descriptor = match toml::from_str(&text) {
            Ok(descriptor) => descriptor,
            Err(source) => {
                return Err(ModelsError::Syntax {
                    path: path.to_path_buf(),
                    source: Box::new(source),
                });
            }
        };
        let wrong = |problem| ModelsError::Value {
            path: path.to_path_buf(),
            problem,
        };
        let Descriptor {
            name,
            task,
            languages,
            segment_seconds,
            min_segment_seconds,
            detector,
            command,
        } = descriptor;
        if command.is_empty() {
            return Err(wrong("`command` must not be empty"));
        }
        if name.as_str() == DEFAULT {
            return Err(wrong("`name` must not be `default`"));
        }
        if self.recognizers.contains_key(&name) || self.diarizers.contains_key(&name) {
            return Err(ModelsError::Duplicate(name));
        }
        let program = Program {
            dir: worker.to_path_buf(),
            command,
        };
        match task {
            Task::Recognize => {
                if languages.is_empty() {
                    return Err(wrong("`languages` must not be empty"));
                }
                let (Some(shortest), Some(longest)) = (min_segment_seconds, segment_seconds) else {
                    return Err(wrong(
                        "`segment_seconds` and `min_segment_seconds` are required",
                    ));
                };
                if shortest == 0 || shortest >= longest {
                    return Err(wrong(
                        "`min_segment_seconds` must be over 0 and under `segment_seconds`",
                    ));
                }
                if detector {
                    if let Some(other) = self.detector.take() {
                        return Err(ModelsError::Detectors(other, name));
                    }
                    self.detector = Some(name.clone());
                }
                let recognizer = Recognizer {
                    name: name.clone(),
                    languages,
                    limits: SegmentLimits {
                        shortest: Duration::from_secs(shortest.into()),
                        longest: Duration::from_secs(longest.into()),
                    },
                    program,
                };
                self.recognizers.insert(name, recognizer);
            }
            Task::Diarize => {
                let diarizer = Diarizer {
                    name: name.clone(),
                    program,
                };
                self.diarizers.insert(name, diarizer);
            }
        }
        Ok(())
    }

    fn check_defaults(&self) -> Result<(), ModelsError> {
        for (language, model) in &self.defaults.recognition {
            let Some(recognizer) = self.recognizers.get(model) else {
                return Err(ModelsError::MissingDefault {
                    language: language.clone(),
                    model: model.clone(),
                });
            };
            if !recognizer.languages.contains(language) {
                return Err(ModelsError::WrongDefault {
                    language: language.clone(),
                    model: model.clone(),
                });
            }
        }
        if let Some(model) = &self.defaults.speaker_model
            && !self.diarizers.contains_key(model)
        {
            return Err(ModelsError::MissingSpeakerDefault(model.clone()));
        }
        Ok(())
    }
}

fn entries(dir: &Path) -> Result<Vec<PathBuf>, ModelsError> {
    let listing = match std::fs::read_dir(dir) {
        Ok(listing) => listing,
        Err(source) => return Err(unreadable(dir, source)),
    };
    let mut paths = Vec::new();
    for entry in listing {
        match entry {
            Ok(entry) => paths.push(entry.path()),
            Err(source) => return Err(unreadable(dir, source)),
        }
    }
    paths.sort();
    Ok(paths)
}

fn unreadable(path: &Path, source: std::io::Error) -> ModelsError {
    ModelsError::Unreadable {
        path: path.to_path_buf(),
        source,
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::{BTreeMap, Defaults, Language, ModelName, Models, Path};

    pub const RUSSIAN: &str = "name = \"ru-model\"\ntask = \"recognize\"\nlanguages = [\"ru\"]\nsegment_seconds = 22\nmin_segment_seconds = 15\ncommand = [\"ru\"]\n";
    pub const BOTH: &str = "name = \"both-model\"\ntask = \"recognize\"\nlanguages = [\"ru\", \"en\", \"de\"]\nsegment_seconds = 120\nmin_segment_seconds = 80\ndetector = true\ncommand = [\"both\"]\n";
    pub const VOICES: &str = "name = \"voices\"\ntask = \"diarize\"\ncommand = [\"voices\"]\n";

    pub fn language(code: &str) -> Language {
        Language::try_from(code.to_string()).expect("a test language is valid")
    }

    pub fn defaults(pairs: &[(&str, &str)]) -> Defaults {
        let mut recognition = BTreeMap::new();
        for (code, model) in pairs {
            recognition.insert(language(code), ModelName::new(model));
        }
        Defaults {
            speaker_model: None,
            recognition,
        }
    }

    pub fn write(dir: &Path, descriptors: &[&str]) {
        for (index, text) in descriptors.iter().enumerate() {
            let models = dir.join(format!("worker-{index}/models"));
            std::fs::create_dir_all(&models).expect("the test directory is writable");
            std::fs::write(models.join("model.toml"), text).expect("the test file is writable");
        }
    }

    pub fn models(descriptors: &[&str]) -> Models {
        let dir = tempfile::tempdir().expect("a test directory");
        write(dir.path(), descriptors);
        let mut defaults = defaults(&[
            ("ru", "ru-model"),
            ("en", "both-model"),
            ("de", "both-model"),
        ]);
        if descriptors.contains(&VOICES) {
            defaults.speaker_model = Some(ModelName::new("voices"));
        }
        Models::load(dir.path(), &defaults).expect("the test models load")
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{BOTH, RUSSIAN, VOICES, defaults, models, write};
    use super::*;

    type Case<'a> = (&'a [&'a str], &'a [(&'a str, &'a str)], &'a str);

    fn error(descriptors: &[&str], pairs: &[(&str, &str)]) -> String {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), descriptors);
        let error = Models::load(dir.path(), &defaults(pairs)).unwrap_err();
        format!("{:#}", anyhow::Error::from(error))
    }

    #[test]
    fn descriptors_of_all_workers_load() {
        let other = VOICES.replace("name = \"voices\"", "name = \"other\"");
        let models = models(&[RUSSIAN, BOTH, VOICES, &other]);
        let russian = models.recognizer(&ModelName::new("ru-model")).unwrap();
        assert_eq!(russian.limits.longest, Duration::from_secs(22));
        assert!(russian.program.dir.ends_with("worker-0"));
        assert_eq!(models.detector().unwrap().name.as_str(), "both-model");
        for (name, dir) in [("voices", "worker-2"), ("other", "worker-3")] {
            let diarizer = models.diarizer(&ModelName::new(name)).unwrap();
            assert!(diarizer.program.dir.ends_with(dir), "{name}");
        }
    }

    #[test]
    fn the_default_speaker_model_must_separate_speakers() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &[RUSSIAN, VOICES]);
        for name in ["none", "ru-model"] {
            let mut defaults = defaults(&[]);
            defaults.speaker_model = Some(ModelName::new(name));
            let error = Models::load(dir.path(), &defaults).unwrap_err().to_string();
            assert!(
                error.contains(&format!("speaker model `{name}`")),
                "{error}"
            );
        }
    }

    #[test]
    fn contradictory_sets_are_refused() {
        let second = BOTH.replace("both-model", "other");
        let cases: [Case<'_>; 6] = [
            (
                &[RUSSIAN, RUSSIAN],
                &[],
                "two descriptors have the name `ru-model`",
            ),
            (&[BOTH, &second], &[], "more than one model is a detector"),
            (
                &[VOICES, VOICES],
                &[],
                "two descriptors have the name `voices`",
            ),
            (
                &[RUSSIAN],
                &[("ru", "none")],
                "`none` for `ru` does not exist",
            ),
            (&[RUSSIAN], &[("en", "ru-model")], "does not support `en`"),
            (
                &[VOICES],
                &[("ru", "voices")],
                "`voices` for `ru` does not exist",
            ),
        ];
        for (descriptors, pairs, expected) in cases {
            let error = error(descriptors, pairs);
            assert!(error.contains(expected), "{expected}: {error}");
        }
    }

    #[test]
    fn wrong_descriptor_names_the_problem() {
        let cases = [
            ("command = [\"ru\"]", "command = []", "`command`"),
            ("[\"ru\"]\nseg", "[]\nseg", "`languages`"),
            ("min_segment_seconds = 15\n", "", "are required"),
            (
                "min_segment_seconds = 15",
                "min_segment_seconds = 22",
                "under",
            ),
            ("task = \"recognize\"", "task = \"sing\"", "sing"),
            ("\"ru-model\"", "\"default\"", "`name`"),
            ("command", "comand", "comand"),
        ];
        for (from, to, expected) in cases {
            assert!(RUSSIAN.contains(from), "{from}");
            let error = error(&[&RUSSIAN.replacen(from, to, 1)], &[]);
            assert!(error.contains(expected), "{expected}: {error}");
            assert!(error.contains("model.toml"), "{error}");
        }
    }
}

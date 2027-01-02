use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::Span;
use uuid::Uuid;

use crate::models::{Choice, Language, ModelName, Models};
use crate::telemetry;

const ID_LENGTH: usize = 128;
pub const METADATA_BYTES: usize = 64 * 1024;
const SEPARABLE: [&str; 2] = ["ru", "en"];

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct JobId(String);

impl JobId {
    /// Gives no id when the text breaks the rules for one.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        if text.is_empty() || text.len() > ID_LENGTH {
            return None;
        }
        for byte in text.bytes() {
            if !byte.is_ascii_alphanumeric() && !b"._-".contains(&byte) {
                return None;
            }
        }
        Some(Self(text.to_string()))
    }

    fn generate() -> Self {
        Self(Uuid::now_v7().to_string())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for JobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<String>,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    Urgent,
    #[default]
    Normal,
}

/// A request as the caller sends it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub id: Option<String>,
    pub source: Source,
    pub languages: Vec<String>,
    pub recognition_model: Option<Choice>,
    pub speaker_model: Option<Choice>,
    #[serde(default)]
    pub priority: Priority,
    #[serde(default)]
    pub metadata: Value,
}

/// A request that passed the checks, with the names of its models.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Order {
    pub id: JobId,
    pub source: Source,
    pub models: BTreeMap<Language, ModelName>,
    pub speaker_model: Option<ModelName>,
    pub priority: Priority,
    pub metadata: Value,
    /// The trace of the call that made the job, as a W3C `traceparent`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace: Option<String>,
}

impl Order {
    /// The one model of the job, or none when the language must be detected first.
    #[must_use]
    pub fn single_model(&self) -> Option<&ModelName> {
        let mut names = BTreeSet::new();
        for name in self.models.values() {
            names.insert(name);
        }
        if names.len() == 1 {
            names.pop_first()
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Http,
    Queue,
}

/// What a request is checked against.
#[derive(Debug, Clone, Copy)]
pub struct Rules<'a> {
    pub models: &'a Models,
    pub storage: &'a BTreeMap<String, PathBuf>,
}

/// Every reason why a request is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{}", reasons.join("; "))]
pub struct Refusal {
    pub reasons: Vec<String>,
}

/// # Errors
/// When the request breaks at least one rule. The refusal has all of them.
pub fn validate(request: Request, origin: Origin, rules: Rules<'_>) -> Result<Order, Refusal> {
    let Request {
        id,
        source,
        languages,
        recognition_model,
        speaker_model,
        priority,
        metadata,
    } = request;
    let mut reasons = Vec::new();

    let id = match (id, origin) {
        (Some(text), Origin::Http | Origin::Queue) => {
            let id = JobId::parse(&text);
            if id.is_none() {
                reasons.push(format!(
                    "`id` must have 1 to {ID_LENGTH} characters of A-Z a-z 0-9 . _ -"
                ));
            }
            id
        }
        (None, Origin::Http) => Some(JobId::generate()),
        (None, Origin::Queue) => {
            reasons.push("`id` is required in a message from the queue".to_string());
            None
        }
    };

    check_source(&source, rules.storage, &mut reasons);
    let named = match &recognition_model {
        Some(Choice::Named(name)) => Some(name),
        Some(Choice::Default) => None,
        None => {
            reasons
                .push("`recognition_model` must be the name of a model or `default`".to_string());
            None
        }
    };
    let models = choose_models(&languages, named, (rules.models, &mut reasons));
    let speaker_model = choose_speaker_model(speaker_model, (rules.models, &mut reasons));
    if metadata.to_string().len() > METADATA_BYTES {
        reasons.push(format!("`metadata` is over {METADATA_BYTES} bytes"));
    }

    let Some(id) = id else {
        return Err(Refusal { reasons });
    };
    let order = Order {
        id,
        source,
        models,
        speaker_model,
        priority,
        metadata,
        trace: telemetry::traceparent(&Span::current()),
    };
    if reasons.is_empty() && order.single_model().is_none() {
        check_detection(&order, rules.models, &mut reasons);
    }
    if reasons.is_empty() {
        return Ok(order);
    }
    Err(Refusal { reasons })
}

fn check_source(source: &Source, storage: &BTreeMap<String, PathBuf>, reasons: &mut Vec<String>) {
    let Source {
        storage: root,
        path,
    } = source;
    if path.as_os_str().is_empty() {
        reasons.push("`source.path` must not be empty".to_string());
        return;
    }
    if path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("txt"))
    {
        reasons.push("`source.path` is a text file, the transcript would replace it".to_string());
    }
    match root {
        Some(root) => {
            if !storage.contains_key(root) {
                reasons.push(format!("the storage `{root}` is not known"));
            }
            if !stays_inside(path) {
                reasons.push("`source.path` must be relative and without `..`".to_string());
            }
        }
        None => {
            if !path.is_absolute() {
                reasons.push("`source.path` without `storage` must be absolute".to_string());
            }
        }
    }
}

fn stays_inside(path: &Path) -> bool {
    for component in path.components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}

fn choose_models(
    codes: &[String],
    named: Option<&ModelName>,
    (models, reasons): (&Models, &mut Vec<String>),
) -> BTreeMap<Language, ModelName> {
    let mut chosen = BTreeMap::new();
    if codes.is_empty() {
        reasons.push("`languages` must not be empty".to_string());
    }
    if let Some(name) = named
        && models.recognizer(name).is_none()
    {
        reasons.push(format!("the recognition model `{name}` does not exist"));
        return chosen;
    }
    for code in codes {
        let language = match Language::try_from(code.clone()) {
            Ok(language) => language,
            Err(reason) => {
                reasons.push(reason);
                continue;
            }
        };
        let Some(name) = named.or_else(|| models.default_for(&language)) else {
            reasons.push(format!("no default model is set for `{language}`"));
            continue;
        };
        if let Some(recognizer) = models.recognizer(name)
            && !recognizer.languages.contains(&language)
        {
            reasons.push(format!("the model `{name}` does not support `{language}`"));
            continue;
        }
        if chosen.insert(language, name.clone()).is_some() {
            reasons.push(format!("`{code}` is in `languages` twice"));
        }
    }
    chosen
}

fn choose_speaker_model(
    choice: Option<Choice>,
    (models, reasons): (&Models, &mut Vec<String>),
) -> Option<ModelName> {
    let name = match choice? {
        Choice::Named(name) => name,
        Choice::Default => {
            let Some(name) = models.default_speaker_model() else {
                reasons.push("no default speaker model is set".to_string());
                return None;
            };
            name.clone()
        }
    };
    if models.diarizer(&name).is_none() {
        reasons.push(format!("the speaker model `{name}` does not exist"));
    }
    Some(name)
}

fn check_detection(order: &Order, models: &Models, reasons: &mut Vec<String>) {
    if models.detector().is_none() {
        reasons.push("no model can detect the language".to_string());
    }
    for language in order.models.keys() {
        if !SEPARABLE.contains(&language.as_str()) {
            reasons.push(format!(
                "`{language}` cannot be told apart from the other languages"
            ));
        }
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::{Order, Value};

    pub fn order(id: &str, priority: &str) -> Order {
        let order: Value = serde_json::json!({
            "id": id,
            "source": {"path": "/recordings/one.mp3"},
            "models": {"ru": "ru-model"},
            "speaker_model": null,
            "priority": priority,
            "metadata": {"title": "One"},
        });
        serde_json::from_value(order).expect("the test order is valid")
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::models::testing::{BOTH, RUSSIAN, VOICES, language, models};

    fn check(change: &Value, origin: Origin, descriptors: &[&str]) -> Result<Order, Refusal> {
        let mut request = json!({
            "id": "one",
            "source": {"storage": "nas", "path": "a/b.mp3"},
            "languages": ["ru"],
            "recognition_model": "default",
        });
        for (key, value) in change.as_object().unwrap() {
            request[key] = value.clone();
        }
        let models = models(descriptors);
        let storage = BTreeMap::from([("nas".to_string(), PathBuf::from("/mnt/nas"))]);
        let rules = Rules {
            models: &models,
            storage: &storage,
        };
        validate(serde_json::from_value(request).unwrap(), origin, rules)
    }

    #[test]
    fn defaults_fill_a_short_request() {
        let order = check(&json!({}), Origin::Queue, &[RUSSIAN, BOTH]).unwrap();
        assert_eq!(order.id.as_str(), "one");
        assert_eq!(order.priority, Priority::Normal);
        assert_eq!(order.speaker_model, None);
        assert_eq!(order.single_model().unwrap().as_str(), "ru-model");
    }

    #[test]
    fn an_id_is_made_only_for_http() {
        let without = json!({"id": null});
        let order = check(&without, Origin::Http, &[RUSSIAN, BOTH]).unwrap();
        assert!(JobId::parse(order.id.as_str()).is_some());
        let refusal = check(&without, Origin::Queue, &[RUSSIAN, BOTH]).unwrap_err();
        assert!(refusal.to_string().contains("`id` is required"));
    }

    #[test]
    fn two_languages_use_detection_only_for_two_models() {
        let both = json!({"languages": ["ru", "en"]});
        let order = check(&both, Origin::Http, &[RUSSIAN, BOTH]).unwrap();
        assert!(order.single_model().is_none());
        assert_eq!(order.models[&language("en")].as_str(), "both-model");

        let named = json!({"languages": ["ru", "de"], "recognition_model": "both-model"});
        let order = check(&named, Origin::Http, &[RUSSIAN, BOTH]).unwrap();
        assert_eq!(order.single_model().unwrap().as_str(), "both-model");
    }

    #[test]
    fn each_rule_has_its_reason() {
        let long = "x".repeat(METADATA_BYTES);
        let cases = [
            (json!({"id": ""}), "`id` must have"),
            (json!({"id": "a/b"}), "`id` must have"),
            (json!({"id": "x".repeat(129)}), "`id` must have"),
            (json!({"source": {"path": ""}}), "must not be empty"),
            (json!({"source": {"path": "b.mp3"}}), "must be absolute"),
            (json!({"source": {"path": "/b.TXT"}}), "is a text file"),
            (
                json!({"source": {"storage": "no", "path": "b"}}),
                "`no` is not known",
            ),
            (
                json!({"source": {"storage": "nas", "path": "../b"}}),
                "without `..`",
            ),
            (
                json!({"source": {"storage": "nas", "path": "/b"}}),
                "must be relative",
            ),
            (json!({"languages": []}), "`languages` must not be empty"),
            (json!({"languages": ["russian"]}), "two-letter"),
            (
                json!({"languages": ["fr"]}),
                "no default model is set for `fr`",
            ),
            (json!({"languages": ["ru", "ru"]}), "twice"),
            (
                json!({"languages": ["ru", "de"]}),
                "`de` cannot be told apart",
            ),
            (json!({"recognition_model": null}), "`recognition_model`"),
            (
                json!({"recognition_model": "none"}),
                "recognition model `none` does not exist",
            ),
            (
                json!({"recognition_model": "voices"}),
                "recognition model `voices` does not exist",
            ),
            (
                json!({"speaker_model": "none"}),
                "speaker model `none` does not exist",
            ),
            (
                json!({"speaker_model": "ru-model"}),
                "speaker model `ru-model` does not exist",
            ),
            (
                json!({"languages": ["en"], "recognition_model": "ru-model"}),
                "does not support `en`",
            ),
            (json!({"metadata": long}), "`metadata` is over"),
        ];
        for (change, expected) in cases {
            let refusal = check(&change, Origin::Queue, &[RUSSIAN, BOTH, VOICES]).unwrap_err();
            let text = refusal.to_string();
            assert!(text.contains(expected), "{expected}: {text}");
        }
    }

    #[test]
    fn the_speaker_model_is_named_or_the_default_or_none() {
        let other = VOICES.replace("name = \"voices\"", "name = \"other\"");
        let cases = [
            (json!("other"), Some("other")),
            (json!("default"), Some("voices")),
            (json!(null), None),
        ];
        for (choice, expected) in cases {
            let change = json!({"speaker_model": choice});
            let order = check(&change, Origin::Http, &[RUSSIAN, BOTH, VOICES, &other]).unwrap();
            let name = order.speaker_model.as_ref().map(ModelName::as_str);
            assert_eq!(name, expected);
        }
        let default = json!({"speaker_model": "default"});
        let refusal = check(&default, Origin::Http, &[RUSSIAN, BOTH]).unwrap_err();
        assert_eq!(refusal.to_string(), "no default speaker model is set");
    }

    #[test]
    fn a_request_without_a_recognition_model_is_refused() {
        let request = json!({"source": {"path": "/a.mp3"}, "languages": ["ru"]});
        let models = models(&[RUSSIAN, BOTH]);
        let rules = Rules {
            models: &models,
            storage: &BTreeMap::new(),
        };
        let request = serde_json::from_value(request).unwrap();
        let refusal = validate(request, Origin::Http, rules).unwrap_err();
        assert!(refusal.to_string().contains("`recognition_model`"));
    }

    #[test]
    fn detection_needs_a_detector() {
        let plain = BOTH.replace("detector = true\n", "");
        let both = json!({"languages": ["ru", "en"]});
        let refusal = check(&both, Origin::Http, &[RUSSIAN, &plain]).unwrap_err();
        assert!(refusal.to_string().contains("detect the language"));
    }

    #[test]
    fn all_reasons_come_together() {
        let change = json!({"id": "a b", "source": {"path": "b"}, "languages": ["fr"]});
        let refusal = check(&change, Origin::Http, &[RUSSIAN, BOTH]).unwrap_err();
        assert_eq!(refusal.reasons.len(), 3);
    }

    #[test]
    fn an_unknown_field_is_an_error() {
        for name in ["langs", "speakers", "model"] {
            let mut request = json!({"source": {"path": "/a"}, "languages": ["ru"]});
            request[name] = json!("voice");
            let error = serde_json::from_value::<Request>(request).unwrap_err();
            assert!(error.to_string().contains(&format!("`{name}`")), "{error}");
        }
    }
}

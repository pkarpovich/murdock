use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use url::Url;

use crate::models::Defaults;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("the configuration `{path}` could not be read")]
    Unreadable {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("the configuration is not valid: {0}")]
    Syntax(#[from] toml::de::Error),
    #[error("`{key}` {problem}")]
    Value { key: String, problem: &'static str },
    #[error("HOME is not set")]
    NoHome,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub listen: SocketAddr,
    pub auth: Auth,
    pub nats: Nats,
    #[serde(default)]
    pub storage: BTreeMap<String, PathBuf>,
    pub defaults: Defaults,
    pub workers_dir: Option<PathBuf>,
    pub telemetry: Option<Telemetry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Auth {
    pub issuer: String,
    pub audience: String,
    pub jwks_url: Url,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Nats {
    pub url: String,
    pub jobs_subject: String,
    pub events_subject: String,
    pub durable: String,
}

/// The addresses are the base ones, without the path of the call.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Telemetry {
    pub otlp: Url,
    pub loki: Url,
}

/// Where murdock keeps its files under a home directory.
#[derive(Debug)]
pub struct Locations {
    pub config: PathBuf,
    pub data: PathBuf,
}

impl Locations {
    /// # Errors
    /// When `HOME` is not set.
    pub fn from_env() -> Result<Self, ConfigError> {
        let Some(home) = std::env::home_dir() else {
            return Err(ConfigError::NoHome);
        };
        Ok(Self::under(&home))
    }

    #[must_use]
    pub fn under(home: &Path) -> Self {
        Self {
            config: home.join(".config/murdock/config.toml"),
            data: home.join("Library/Application Support/murdock"),
        }
    }
}

impl Config {
    /// # Errors
    /// When the file cannot be read or a value in it is not valid.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(source) => {
                return Err(ConfigError::Unreadable {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        Self::parse(&text)
    }

    /// # Errors
    /// When a key is unknown or missing, or a value is not valid.
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let config: Self = toml::from_str(text)?;
        config.check()?;
        Ok(config)
    }

    #[must_use]
    pub fn workers_dir(&self, locations: &Locations) -> PathBuf {
        match &self.workers_dir {
            Some(dir) => dir.clone(),
            None => locations.data.join("workers"),
        }
    }

    fn check(&self) -> Result<(), ConfigError> {
        let required = [
            ("auth.issuer", &self.auth.issuer),
            ("auth.audience", &self.auth.audience),
            ("nats.url", &self.nats.url),
            ("nats.jobs_subject", &self.nats.jobs_subject),
            ("nats.events_subject", &self.nats.events_subject),
            ("nats.durable", &self.nats.durable),
        ];
        for (key, value) in required {
            if value.trim().is_empty() {
                return Err(wrong(key, "must not be empty"));
            }
        }
        if self.nats.jobs_subject == self.nats.events_subject {
            return Err(wrong(
                "nats.events_subject",
                "must differ from jobs_subject",
            ));
        }
        if self.auth.jwks_url.scheme() != "https" {
            return Err(wrong("auth.jwks_url", "must be an https address"));
        }
        for (name, root) in &self.storage {
            if !root.is_absolute() {
                return Err(wrong(
                    &format!("storage.{name}"),
                    "must be an absolute path",
                ));
            }
        }
        if self.defaults.recognition.is_empty() {
            return Err(wrong(
                "defaults",
                "must name a model for at least one language",
            ));
        }
        if let Some(dir) = &self.workers_dir
            && !dir.is_absolute()
        {
            return Err(wrong("workers_dir", "must be an absolute path"));
        }
        if let Some(Telemetry { otlp, loki }) = &self.telemetry {
            for (key, url) in [("telemetry.otlp", otlp), ("telemetry.loki", loki)] {
                if !["http", "https"].contains(&url.scheme()) {
                    return Err(wrong(key, "must be an http or https address"));
                }
            }
        }
        Ok(())
    }
}

fn wrong(key: &str, problem: &'static str) -> ConfigError {
    ConfigError::Value {
        key: key.to_string(),
        problem,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = r#"
listen = "127.0.0.1:8791"
[auth]
issuer = "https://auth.example.com"
audience = "murdock"
jwks_url = "https://auth.example.com/jwks.json"
[nats]
url = "nats://127.0.0.1:4222"
jobs_subject = "murdock.jobs"
events_subject = "murdock.events"
durable = "murdock"
[storage]
nas = "/mnt/nas"
[telemetry]
otlp = "http://127.0.0.1:4318"
loki = "http://127.0.0.1:3100"
[defaults]
ru = "gigaam-v3"
speaker_model = "senko"
"#;

    #[test]
    fn valid_configuration_loads() {
        let config = Config::parse(VALID).unwrap();
        assert_eq!(config.storage["nas"], Path::new("/mnt/nas"));
        assert_eq!(config.defaults.recognition.len(), 1);
        assert_eq!(
            config.defaults.speaker_model.as_ref().unwrap().as_str(),
            "senko"
        );
        let locations = Locations::under(Path::new("/home/me"));
        assert_eq!(
            config.workers_dir(&locations),
            Path::new("/home/me/Library/Application Support/murdock/workers")
        );
    }

    #[test]
    fn telemetry_can_be_left_out() {
        let (before, rest) = VALID.split_once("[telemetry]").unwrap();
        let (_, after) = rest.split_once("[defaults]").unwrap();
        let config = Config::parse(&format!("{before}[defaults]{after}")).unwrap();
        assert!(config.telemetry.is_none());
    }

    #[test]
    fn each_mistake_names_its_key() {
        let cases = [
            ("listen = \"127.0.0.1:8791\"", "listen = 1", "listen"),
            ("durable = \"murdock\"", "durable = \" \"", "nats.durable"),
            ("durable = \"murdock\"", "", "durable"),
            ("durable =", "durabel =", "durabel"),
            ("murdock.events", "murdock.jobs", "nats.events_subject"),
            (
                "https://auth.example.com/jwks",
                "http://a/jwks",
                "auth.jwks_url",
            ),
            ("\"/mnt/nas\"", "\"nas\"", "storage.nas"),
            ("http://127.0.0.1:4318", "127.0.0.1:4318", "otlp"),
            ("http://127.0.0.1:3100", "ftp://a", "telemetry.loki"),
            ("loki = \"http://127.0.0.1:3100\"", "", "loki"),
            ("ru = \"gigaam-v3\"", "", "defaults"),
            ("ru = \"gigaam-v3\"", "russian = \"gigaam-v3\"", "russian"),
            ("speaker_model", "speaker_modle", "speaker_modle"),
            ("listen =", "workers_dir = \"w\"\nlisten =", "workers_dir"),
        ];
        for (from, to, key) in cases {
            assert!(VALID.contains(from), "{from}");
            let error = Config::parse(&VALID.replacen(from, to, 1)).unwrap_err();
            assert!(error.to_string().contains(key), "{key}: {error}");
        }
    }

    #[test]
    fn missing_file_names_its_path() {
        let error = Config::load(Path::new("/nowhere/config.toml")).unwrap_err();
        assert!(error.to_string().contains("/nowhere/config.toml"));
    }
}

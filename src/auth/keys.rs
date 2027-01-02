use std::collections::BTreeMap;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::{PoisonError, RwLock};
use std::time::Duration;

use jsonwebtoken::DecodingKey;
use jsonwebtoken::jwk::{AlgorithmParameters, Jwk, KeyAlgorithm, PublicKeyUse};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tracing::{Instrument, Span};
use url::Url;

use crate::telemetry;

const LARGEST_SET: usize = 64 * 1024;
const FETCH_LIMIT: Duration = Duration::from_secs(10);
const REFRESH: Duration = Duration::from_hours(12);
const RETRY: Duration = Duration::from_secs(30);
const UNKNOWN_KEY_PAUSE: Duration = Duration::from_mins(1);

#[derive(Debug, thiserror::Error)]
pub enum KeysError {
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error("the key set is over 64 KiB")]
    TooLarge,
    #[error("the answer is not a key set: {0}")]
    Syntax(#[from] serde_json::Error),
    #[error("the key set has no RS256 key")]
    Empty,
}

/// The public keys of the authorization server. The last good set is kept in a file, so tokens
/// are checked also when the server is away.
pub struct Keys {
    url: Url,
    client: reqwest::Client,
    file: PathBuf,
    usable: RwLock<BTreeMap<String, DecodingKey>>,
    fetched: Mutex<Option<Instant>>,
}

impl Keys {
    /// # Errors
    /// When the HTTP client cannot be made.
    pub fn new(url: Url, file: PathBuf) -> Result<Self, KeysError> {
        let client = reqwest::Client::builder()
            .timeout(FETCH_LIMIT)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let keys = saved(&file);
        Ok(Self {
            url,
            client,
            file,
            usable: RwLock::new(keys),
            fetched: Mutex::new(None),
        })
    }

    /// Keeps the keys fresh.
    pub async fn refresh(&self) -> Infallible {
        loop {
            let pause = match self.fetch().await {
                Ok(()) => REFRESH,
                Err(error) => {
                    tracing::warn!(%error, "the keys of the authorization server were not fetched");
                    RETRY
                }
            };
            tokio::time::sleep(pause).await;
        }
    }

    pub(super) async fn find(&self, id: &str) -> Option<DecodingKey> {
        let key = self.known(id);
        if key.is_some() {
            return key;
        }
        let mut fetched = self.fetched.lock().await;
        let recent = fetched.is_some_and(|at| at.elapsed() < UNKNOWN_KEY_PAUSE);
        if !recent {
            if let Err(error) = self.fetch().await {
                tracing::warn!(%error, "the keys were not fetched for an unknown key");
            }
            *fetched = Some(Instant::now());
        }
        self.known(id)
    }

    fn known(&self, id: &str) -> Option<DecodingKey> {
        let keys = self.usable.read().unwrap_or_else(PoisonError::into_inner);
        keys.get(id).cloned()
    }

    async fn fetch(&self) -> Result<(), KeysError> {
        let span = tracing::info_span!("HTTP GET", otel.kind = "client");
        telemetry::set(&span, "http.request.method", "GET");
        telemetry::set(&span, "url.full", self.url.to_string());
        let result = self.load().instrument(span.clone()).await;
        if let Err(error) = &result {
            telemetry::fail(&span, &error.to_string());
        }
        result
    }

    async fn load(&self) -> Result<(), KeysError> {
        let response = self.client.get(self.url.clone()).send().await?;
        let status = i64::from(response.status().as_u16());
        telemetry::set(&Span::current(), "http.response.status_code", status);
        let mut response = response.error_for_status()?;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            body.extend_from_slice(&chunk);
            if body.len() > LARGEST_SET {
                return Err(KeysError::TooLarge);
            }
        }
        let keys = parse(&body)?;
        if let Err(error) = save(&self.file, &body) {
            tracing::warn!(%error, "the keys were not saved");
        }
        *self.usable.write().unwrap_or_else(PoisonError::into_inner) = keys;
        Ok(())
    }
}

#[derive(Deserialize)]
struct KeySet {
    keys: Vec<Value>,
}

/// Skips the keys that are not for RS256 signatures, also those of an unknown kind.
fn parse(body: &[u8]) -> Result<BTreeMap<String, DecodingKey>, KeysError> {
    let KeySet { keys } = serde_json::from_slice(body)?;
    let mut usable = BTreeMap::new();
    for key in keys {
        let Ok(Jwk { common, algorithm }) = serde_json::from_value(key) else {
            continue;
        };
        let AlgorithmParameters::RSA(numbers) = algorithm else {
            continue;
        };
        let signs = match common.public_key_use {
            None | Some(PublicKeyUse::Signature) => true,
            Some(PublicKeyUse::Encryption | PublicKeyUse::Other(_)) => false,
        };
        let algorithm = common.key_algorithm.unwrap_or(KeyAlgorithm::RS256);
        if signs
            && algorithm == KeyAlgorithm::RS256
            && let Some(id) = common.key_id
            && let Ok(key) = DecodingKey::from_rsa_components(&numbers.n, &numbers.e)
        {
            usable.insert(id, key);
        }
    }
    if usable.is_empty() {
        return Err(KeysError::Empty);
    }
    Ok(usable)
}

fn saved(file: &Path) -> BTreeMap<String, DecodingKey> {
    let Ok(body) = std::fs::read(file) else {
        return BTreeMap::new();
    };
    match parse(&body) {
        Ok(keys) => keys,
        Err(error) => {
            tracing::warn!(%error, "the saved keys are not used");
            BTreeMap::new()
        }
    }
}

fn save(file: &Path, body: &[u8]) -> std::io::Result<()> {
    let unfinished = file.with_extension("part");
    std::fs::write(&unfinished, body)?;
    std::fs::rename(unfinished, file)
}

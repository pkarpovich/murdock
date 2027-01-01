mod keys;

use std::collections::BTreeSet;

use axum::http::HeaderMap;
use axum::http::header::AUTHORIZATION;
use jsonwebtoken::{Algorithm, Validation};
use serde::Deserialize;

pub use keys::{Keys, KeysError};

/// Why a request has no valid token. It never carries a part of the token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AuthError {
    #[error("no token")]
    Missing,
    #[error("not a bearer token")]
    Malformed,
    #[error("wrong type or algorithm")]
    Kind,
    #[error("unknown key")]
    Key,
    #[error("wrong signature, lifetime, issuer, audience or subject")]
    Invalid,
}

/// Who a valid token belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub client: String,
    pub scopes: BTreeSet<String>,
}

#[derive(Deserialize)]
struct Claims {
    sub: String,
    client_id: Option<String>,
    #[serde(default)]
    scope: String,
    #[serde(default)]
    scp: Vec<String>,
}

/// Checks the access tokens of one authorization server for one audience.
pub struct Authenticator {
    validation: Validation,
    pub keys: Keys,
}

impl Authenticator {
    #[must_use]
    pub fn new(issuer: &str, audience: &str, keys: Keys) -> Self {
        let mut validation = Validation::new(Algorithm::RS256);
        validation.leeway = 60;
        validation.validate_nbf = true;
        validation.set_issuer(&[issuer]);
        validation.set_audience(&[audience]);
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        Self { validation, keys }
    }

    /// # Errors
    /// When the headers have no valid token.
    pub async fn authenticate(&self, headers: &HeaderMap) -> Result<Caller, AuthError> {
        let token = bearer(headers)?;
        let Ok(header) = jsonwebtoken::decode_header(token) else {
            return Err(AuthError::Malformed);
        };
        // The other tokens of the server, such as an ID token, have another type.
        let kind = header.typ.unwrap_or_default().to_ascii_lowercase();
        let access = kind == "at+jwt" || kind == "application/at+jwt";
        if !access || header.alg != Algorithm::RS256 {
            return Err(AuthError::Kind);
        }
        let Some(key) = self.keys.find(&header.kid.unwrap_or_default()).await else {
            return Err(AuthError::Key);
        };
        let Ok(token) = jsonwebtoken::decode::<Claims>(token, &key, &self.validation) else {
            return Err(AuthError::Invalid);
        };
        let Claims {
            sub,
            client_id,
            scope,
            scp,
        } = token.claims;
        if sub.is_empty() {
            return Err(AuthError::Invalid);
        }
        let mut scopes = BTreeSet::from_iter(scp);
        for name in scope.split_ascii_whitespace() {
            scopes.insert(name.to_string());
        }
        Ok(Caller {
            client: client_id.unwrap_or(sub),
            scopes,
        })
    }
}

fn bearer(headers: &HeaderMap) -> Result<&str, AuthError> {
    let mut values = headers.get_all(AUTHORIZATION).iter();
    let Some(value) = values.next() else {
        return Err(AuthError::Missing);
    };
    if let Ok(value) = value.to_str()
        && let Some((scheme, token)) = value.split_once(' ')
        && scheme.eq_ignore_ascii_case("bearer")
        && values.next().is_none()
    {
        return Ok(token.trim());
    }
    Err(AuthError::Malformed)
}

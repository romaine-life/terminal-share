//! The bearer token on a share: an auth.romaine.life machine token for one of Nelson's
//! home PCs, RS256 against auth.romaine.life's published keys.

use std::collections::HashMap;
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rsa::pkcs1v15::{Signature, VerifyingKey};
use rsa::signature::Verifier as _;
use rsa::{BigUint, RsaPublicKey};
use serde::Deserialize;
use sha2::Sha256;

use crate::{Clock, Log};

/// auth.romaine.life's base URL, the issuer and the audience of its machine tokens.
pub const ISSUER: &str = "https://auth.romaine.life";
pub const AUDIENCE: &str = "https://auth.romaine.life";
/// Where auth.romaine.life publishes the RS256 keys it signs with.
pub const JWKS_URL: &str = "https://auth.romaine.life/api/auth/jwks";

/// A token naming a key the cached set lacks fetches the set again, but not more than once
/// in this long: a stream of tokens with made-up key ids can't turn into a stream of
/// fetches from auth.romaine.life.
pub const REFETCH_FLOOR: Duration = Duration::from_secs(10);
const LEEWAY: Duration = Duration::from_secs(30);
const JWKS_LIMIT: u64 = 256 << 10;

/// The machines that may share a window: the device claim of their auth.romaine.life
/// machine tokens.
const HOME_PCS: [&str; 4] = ["nelsonpc", "upstairspc", "treadmill", "nelsonlaptop"];

/// A refusal: its HTTP status and a sentence for the caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub status: u16,
    pub message: String,
}

impl Refusal {
    fn new(status: u16, message: impl Into<String>) -> Refusal {
        Refusal {
            status,
            message: message.into(),
        }
    }

    fn invalid() -> Refusal {
        Refusal::new(401, "The token is not a valid auth.romaine.life token.")
    }
}

/// Turns a bearer token into the home PC it was minted for. It may block on the network,
/// so the server calls it off the async threads.
pub trait Authenticator: Send + Sync {
    fn device(&self, token: &str) -> Result<String, Refusal>;
}

impl<F> Authenticator for F
where
    F: Fn(&str) -> Result<String, Refusal> + Send + Sync,
{
    fn device(&self, token: &str) -> Result<String, Refusal> {
        self(token)
    }
}

/// Why a token's key couldn't be had.
enum KeyError {
    /// The key set couldn't be fetched: the service's fault, not the token's.
    Unavailable,
    Unknown,
}

#[derive(Default)]
struct Keys {
    /// None until a fetch succeeds.
    set: Option<HashMap<String, RsaPublicKey>>,
    fetched: Option<SystemTime>,
}

/// Checks machine tokens against auth.romaine.life's published keys. It fetches the key set
/// the first time it needs it and again only when a token names a key id the set it holds
/// lacks (a rotation), never on a timer.
pub struct Verifier {
    jwks_url: String,
    client: netclient::Client,
    now: Clock,
    keys: Mutex<Keys>,
}

impl Verifier {
    /// A verifier reading keys from `jwks_url` ([`JWKS_URL`] in production) with `client`.
    pub fn new(jwks_url: &str, client: netclient::Client, now: Clock) -> Verifier {
        Verifier {
            jwks_url: jwks_url.to_string(),
            client,
            now,
            keys: Mutex::default(),
        }
    }

    /// The client the service fetches keys with: a token's check waits on it, so it gives
    /// up after 10 s, as the Go service's client did, and its retries are lines in `log`.
    pub fn client(log: Log) -> netclient::Client {
        let ten = Duration::from_secs(10);
        netclient::Client::new(netclient::Options {
            dial: ten,
            headers: ten,
            idle: ten,
            give_up: ten,
            log: Some(retry_log(log)),
            redirects: netclient::Redirects::Never,
            ..Default::default()
        })
    }

    fn key(&self, kid: &str) -> Result<RsaPublicKey, KeyError> {
        let mut keys = self.keys.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(key) = keys.set.as_ref().and_then(|set| set.get(kid)) {
            return Ok(key.clone());
        }
        let now = (self.now)();
        if keys.set.is_some()
            && keys
                .fetched
                .is_some_and(|at| now.duration_since(at).unwrap_or_default() < REFETCH_FLOOR)
        {
            return Err(KeyError::Unknown);
        }
        let set = self.fetch().map_err(|_| KeyError::Unavailable)?;
        let key = set.get(kid).cloned();
        keys.set = Some(set);
        keys.fetched = Some(now);
        key.ok_or(KeyError::Unknown)
    }

    fn fetch(&self) -> Result<HashMap<String, RsaPublicKey>, String> {
        let resp = self.client.get(&self.jwks_url).map_err(|e| e.to_string())?;
        if resp.status() != 200 {
            return Err(format!("JWKS answered HTTP {}", resp.status()));
        }
        let mut body = Vec::new();
        resp.into_body()
            .take(JWKS_LIMIT)
            .read_to_end(&mut body)
            .map_err(|e| e.to_string())?;
        parse_jwks(&body)
    }
}

/// The RSA keys of a JWKS by key id; keys of other types, or that don't parse, are skipped.
fn parse_jwks(body: &[u8]) -> Result<HashMap<String, RsaPublicKey>, String> {
    #[derive(Deserialize)]
    struct Jwk {
        #[serde(default)]
        kid: String,
        #[serde(default)]
        kty: String,
        #[serde(default)]
        n: String,
        #[serde(default)]
        e: String,
    }
    #[derive(Deserialize)]
    struct Set {
        #[serde(default)]
        keys: Vec<Jwk>,
    }
    let set: Set = serde_json::from_slice(body).map_err(|e| format!("JWKS is not JSON: {e}"))?;
    let mut keys = HashMap::new();
    for k in set.keys {
        if k.kty != "RSA" || k.kid.is_empty() {
            continue;
        }
        let (Ok(n), Ok(e)) = (URL_SAFE_NO_PAD.decode(&k.n), URL_SAFE_NO_PAD.decode(&k.e)) else {
            continue;
        };
        if e.is_empty() || e.len() > 4 {
            continue;
        }
        if let Ok(key) = RsaPublicKey::new(BigUint::from_bytes_be(&n), BigUint::from_bytes_be(&e)) {
            keys.insert(k.kid, key);
        }
    }
    Ok(keys)
}

#[derive(Deserialize)]
struct Header {
    #[serde(default)]
    alg: String,
    kid: Option<serde_json::Value>,
}

/// `aud`: one audience or a list of them.
#[derive(Deserialize)]
#[serde(untagged)]
enum Audience {
    One(String),
    Many(Vec<String>),
}

#[derive(Deserialize)]
struct Claims {
    exp: Option<f64>,
    nbf: Option<f64>,
    iss: Option<String>,
    aud: Option<Audience>,
    purpose: Option<String>,
    device: Option<String>,
}

fn decode_json<T: serde::de::DeserializeOwned>(segment: &str) -> Option<T> {
    let bytes = URL_SAFE_NO_PAD.decode(segment).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// A NumericDate as a time, to the second.
fn numeric_date(seconds: f64) -> SystemTime {
    if seconds <= 0.0 {
        UNIX_EPOCH
    } else {
        UNIX_EPOCH + Duration::from_secs(seconds.floor() as u64)
    }
}

impl Authenticator for Verifier {
    /// Checks `token` and returns the home PC it was minted for.
    fn device(&self, token: &str) -> Result<String, Refusal> {
        let parts: Vec<&str> = token.split('.').collect();
        let [header, claims, signature] = parts.as_slice() else {
            return Err(Refusal::invalid());
        };
        let header: Header = decode_json(header).ok_or_else(Refusal::invalid)?;
        let claims: Claims = decode_json(claims).ok_or_else(Refusal::invalid)?;
        if header.alg != "RS256" {
            return Err(Refusal::invalid());
        }
        let kid = match header.kid {
            Some(serde_json::Value::String(kid)) if !kid.is_empty() => kid,
            _ => return Err(Refusal::invalid()),
        };
        let key = match self.key(&kid) {
            Ok(key) => key,
            Err(KeyError::Unavailable) => {
                return Err(Refusal::new(
                    503,
                    "The service could not fetch auth.romaine.life's signing keys; try again shortly.",
                ));
            }
            Err(KeyError::Unknown) => return Err(Refusal::invalid()),
        };
        let signature = URL_SAFE_NO_PAD
            .decode(signature)
            .ok()
            .and_then(|s| Signature::try_from(s.as_slice()).ok())
            .ok_or_else(Refusal::invalid)?;
        let (signed, _) = token.rsplit_once('.').unwrap_or_default();
        VerifyingKey::<Sha256>::new(key)
            .verify(signed.as_bytes(), &signature)
            .map_err(|_| Refusal::invalid())?;

        // Every claim is checked, and an expired token says so whatever else is wrong with it.
        let now = (self.now)();
        let expired = claims
            .exp
            .is_some_and(|exp| now >= numeric_date(exp) + LEEWAY);
        let valid = claims.exp.is_some()
            && claims
                .nbf
                .is_none_or(|nbf| now + LEEWAY >= numeric_date(nbf))
            && claims.iss.as_deref() == Some(ISSUER)
            && match &claims.aud {
                Some(Audience::One(aud)) => aud == AUDIENCE,
                Some(Audience::Many(auds)) => auds.iter().any(|a| a == AUDIENCE),
                None => false,
            };
        if expired {
            return Err(Refusal::new(
                401,
                "The token has expired; mint a new machine token.",
            ));
        }
        if !valid {
            return Err(Refusal::invalid());
        }
        if claims.purpose.as_deref() != Some("machine") {
            return Err(Refusal::new(
                403,
                "Only an auth.romaine.life machine token can share a window.",
            ));
        }
        let device = claims.device.unwrap_or_default();
        if device.is_empty() {
            return Err(Refusal::new(403, "The machine token names no device."));
        }
        if !HOME_PCS.contains(&device.as_str()) {
            return Err(Refusal::new(
                403,
                format!("{device} is not one of the home PCs that can share a window."),
            ));
        }
        Ok(device)
    }
}

/// netclient's retry lines as warnings in the service's log.
pub fn retry_log(log: Log) -> netclient::Log {
    Arc::new(move |line: &str| {
        log(
            logline::Level::Warn,
            "retrying",
            &[("detail", &logline::redact(line))],
        )
    })
}

#[cfg(test)]
pub(crate) mod tests;

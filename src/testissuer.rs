//! A stand-in for auth.romaine.life: it signs machine tokens with its own RSA keys and
//! serves them as a JWKS. The tests and the image's self-test use it; nothing in the running
//! service does.

use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::http::header;
use axum::response::IntoResponse;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rsa::pkcs1v15::SigningKey;
use rsa::signature::{SignatureEncoding, Signer};
use rsa::traits::PublicKeyParts;
use rsa::{RsaPrivateKey, RsaPublicKey};
use serde_json::{Map, Value, json};
use sha2::Sha256;

/// One signing key and the id the JWKS publishes it under.
#[derive(Clone)]
pub struct Key {
    pub kid: String,
    private: RsaPrivateKey,
}

impl Key {
    pub fn new(kid: &str) -> Result<Key, String> {
        let private =
            RsaPrivateKey::new(&mut rand::rngs::OsRng, 2048).map_err(|e| e.to_string())?;
        Ok(Key {
            kid: kid.to_string(),
            private,
        })
    }

    /// `claims` as an RS256 token naming this key.
    pub fn sign(&self, claims: &Map<String, Value>) -> String {
        let header = json!({"alg": "RS256", "kid": self.kid, "typ": "JWT"});
        let input = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(header.to_string()),
            URL_SAFE_NO_PAD.encode(Value::Object(claims.clone()).to_string())
        );
        let signature = SigningKey::<Sha256>::new(self.private.clone()).sign(input.as_bytes());
        format!("{input}.{}", URL_SAFE_NO_PAD.encode(signature.to_bytes()))
    }

    fn public(&self) -> RsaPublicKey {
        self.private.to_public_key()
    }
}

/// The claims of an auth.romaine.life machine token for `device`, as one minted by
/// `romaine-auth token` carries them, issued at `now` and valid for 15 minutes.
pub fn machine(device: &str, now: SystemTime) -> Map<String, Value> {
    let now = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let Value::Object(claims) = json!({
        "sub": "device-sub",
        "email": "machine@service.machine.romaine.life",
        "name": format!("Machine: {device}"),
        "role": "service",
        "apps": {},
        "iat": now,
        "exp": now + 15 * 60,
        "actor_email": "nelson@romaine.life",
        "purpose": "machine",
        "device": device,
        "iss": "https://auth.romaine.life",
        "aud": "https://auth.romaine.life",
    }) else {
        unreachable!()
    };
    claims
}

#[derive(Default)]
struct Published {
    keys: Vec<(String, RsaPublicKey)>,
    fetches: usize,
}

/// Serves the public halves of its keys and counts the fetches.
#[derive(Clone, Default)]
pub struct Jwks {
    inner: Arc<Mutex<Published>>,
}

impl Jwks {
    pub fn new(keys: &[&Key]) -> Jwks {
        let j = Jwks::default();
        j.set_keys(keys);
        j
    }

    /// Replaces the published keys (a rotation).
    pub fn set_keys(&self, keys: &[&Key]) {
        self.inner.lock().unwrap().keys =
            keys.iter().map(|k| (k.kid.clone(), k.public())).collect();
    }

    pub fn fetches(&self) -> usize {
        self.inner.lock().unwrap().fetches
    }

    fn body(&self) -> String {
        let mut p = self.inner.lock().unwrap();
        p.fetches += 1;
        let keys: Vec<Value> = p
            .keys
            .iter()
            .map(|(kid, key)| {
                json!({
                    "alg": "RS256",
                    "kty": "RSA",
                    "n": URL_SAFE_NO_PAD.encode(key.n().to_bytes_be()),
                    "e": URL_SAFE_NO_PAD.encode(key.e().to_bytes_be()),
                    "kid": kid,
                })
            })
            .collect();
        json!({ "keys": keys }).to_string()
    }

    /// Serves the set at `<base>/jwks` (any path) on a loopback port of its own thread, for
    /// the life of the process, and returns `<base>`.
    pub fn serve(&self) -> String {
        let jwks = self.clone();
        let app = Router::new().fallback(move || {
            let body = jwks.body();
            async move { ([(header::CONTENT_TYPE, "application/json")], body).into_response() }
        });
        serve(app)
    }
}

/// Serves `app` on a loopback port from a thread of its own, for the life of the process,
/// and returns its base URL: blocking callers (netclient) reach it whatever runtime they're on.
pub fn serve(app: Router) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback port");
    listener
        .set_nonblocking(true)
        .expect("a non-blocking listener");
    let base = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).expect("a listener");
            let _ = axum::serve(listener, app).await;
        });
    });
    base
}

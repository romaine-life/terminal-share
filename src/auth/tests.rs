use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use axum::Router;
use axum::http::StatusCode;
use serde_json::{Map, Value, json};

use super::*;
use crate::testissuer::{self, Jwks, Key, machine};

pub(crate) fn keys() -> &'static (Key, Key) {
    static KEYS: OnceLock<(Key, Key)> = OnceLock::new();
    KEYS.get_or_init(|| (Key::new("key-a").unwrap(), Key::new("key-b").unwrap()))
}

/// The tests' time: 2026-11-18 10:00 UTC.
pub(crate) fn start() -> SystemTime {
    chrono::DateTime::parse_from_rfc3339("2026-11-18T10:00:00Z")
        .unwrap()
        .into()
}

/// A settable time, so nothing here waits on the real one.
#[derive(Clone)]
pub(crate) struct TestClock(Arc<Mutex<SystemTime>>);

impl TestClock {
    pub(crate) fn new() -> TestClock {
        TestClock(Arc::new(Mutex::new(start())))
    }
    pub(crate) fn now(&self) -> SystemTime {
        *self.0.lock().unwrap()
    }
    pub(crate) fn advance(&self, d: Duration) {
        *self.0.lock().unwrap() += d;
    }
    pub(crate) fn clock(&self) -> Clock {
        let c = self.clone();
        Arc::new(move || c.now())
    }
}

pub(crate) fn no_retry() -> netclient::Client {
    netclient::Client::new(netclient::Options {
        no_retry: true,
        ..Default::default()
    })
}

fn setup(published: &[&Key]) -> (Verifier, Jwks, TestClock) {
    let jwks = Jwks::new(published);
    let base = jwks.serve();
    let clock = TestClock::new();
    (Verifier::new(&base, no_retry(), clock.clock()), jwks, clock)
}

fn refusal(got: Result<String, Refusal>, status: u16) {
    match got {
        Err(r) if r.status == status => {}
        other => panic!("got {other:?}, want a {status} refusal"),
    }
}

#[test]
fn accepts_a_home_pcs_machine_token() {
    let (a, _) = keys();
    let (v, _, c) = setup(&[a]);
    for pc in ["nelsonpc", "upstairspc", "treadmill", "nelsonlaptop"] {
        assert_eq!(v.device(&a.sign(&machine(pc, c.now()))), Ok(pc.to_string()));
    }
}

#[test]
fn refuses_tokens() {
    let (a, b) = keys();
    let (v, _, c) = setup(&[a]);
    let with = |change: &dyn Fn(&mut Map<String, Value>)| {
        let mut claims = machine("nelsonpc", c.now());
        change(&mut claims);
        a.sign(&claims)
    };
    let an_hour_ago = c.now() - Duration::from_secs(3600);
    let cases: Vec<(&str, String, u16)> = vec![
        ("garbage", "not-a-token".to_string(), 401),
        (
            "unpublished key",
            b.sign(&machine("nelsonpc", c.now())),
            401,
        ),
        (
            "wrong issuer",
            with(&|m| {
                m.insert("iss".into(), json!("https://evil.example"));
            }),
            401,
        ),
        (
            "wrong audience",
            with(&|m| {
                m.insert("aud".into(), json!("https://glimmung.romaine.life"));
            }),
            401,
        ),
        (
            "expired",
            with(&|m| {
                let exp = an_hour_ago
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap()
                    .as_secs();
                m.insert("exp".into(), json!(exp));
            }),
            401,
        ),
        (
            "no expiry",
            with(&|m| {
                m.remove("exp");
            }),
            401,
        ),
        (
            "a person's token",
            with(&|m| {
                m.remove("purpose");
                m.remove("device");
            }),
            403,
        ),
        (
            "machine without device",
            with(&|m| {
                m.remove("device");
            }),
            403,
        ),
        (
            "not a home PC",
            with(&|m| {
                m.insert("device".into(), json!("nelson-laptop"));
            }),
            403,
        ),
    ];
    for (name, token, status) in cases {
        match v.device(&token) {
            Err(r) if r.status == status => {}
            other => panic!("{name}: got {other:?}, want a {status} refusal"),
        }
    }
}

#[test]
fn an_expired_token_says_so() {
    let (a, _) = keys();
    let (v, _, c) = setup(&[a]);
    let token = a.sign(&machine("nelsonpc", c.now()));
    // Valid for 15 minutes, and 30 seconds' leeway past that.
    c.advance(Duration::from_secs(15 * 60 + 29));
    assert!(v.device(&token).is_ok());
    c.advance(Duration::from_secs(1));
    assert_eq!(
        v.device(&token).unwrap_err().message,
        "The token has expired; mint a new machine token."
    );
}

#[test]
fn refuses_an_unsigned_token() {
    let (a, _) = keys();
    let (v, _, c) = setup(&[a]);
    use base64::Engine;
    let enc = |v: Value| URL_SAFE_NO_PAD.encode(v.to_string());
    let unsigned = format!(
        "{}.{}.",
        enc(json!({"alg": "none", "kid": a.kid, "typ": "JWT"})),
        enc(Value::Object(machine("nelsonpc", c.now())))
    );
    refusal(v.device(&unsigned), 401);
}

#[test]
fn fetches_keys_only_for_an_unknown_key_id() {
    let (a, b) = keys();
    let (v, jwks, c) = setup(&[a]);
    for _ in 0..3 {
        v.device(&a.sign(&machine("nelsonpc", c.now()))).unwrap();
    }
    assert_eq!(jwks.fetches(), 1, "fetches for one key id");

    // auth.romaine.life rotates to key B. A token naming it fetches the set again, but not
    // twice within the floor.
    jwks.set_keys(&[a, b]);
    c.advance(REFETCH_FLOOR);
    v.device(&b.sign(&machine("nelsonpc", c.now())))
        .expect("rotated key");
    assert_eq!(jwks.fetches(), 2, "fetches after a rotation");
    let forged = Key::new("made-up").unwrap();
    for _ in 0..3 {
        refusal(v.device(&forged.sign(&machine("nelsonpc", c.now()))), 401);
    }
    assert_eq!(
        jwks.fetches(),
        2,
        "fetches after made-up key ids within the floor"
    );
}

#[test]
fn unreachable_keys_are_a_service_error() {
    let (a, _) = keys();
    let base =
        testissuer::serve(Router::new().fallback(|| async { (StatusCode::BAD_GATEWAY, "down") }));
    let clock = TestClock::new();
    let v = Verifier::new(&base, no_retry(), clock.clock());
    refusal(v.device(&a.sign(&machine("nelsonpc", clock.now()))), 503);
}

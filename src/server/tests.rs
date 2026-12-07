use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::http::{HeaderMap, StatusCode};
use serde_json::{Value, json};

use super::*;
use crate::auth::Verifier;
use crate::auth::tests::{TestClock, no_retry};
use crate::store::Memory;
use crate::testissuer::{Jwks, Key, machine};

/// The published key "test", and another key under the same id.
fn keys() -> &'static (Key, Key) {
    static KEYS: OnceLock<(Key, Key)> = OnceLock::new();
    KEYS.get_or_init(|| (Key::new("test").unwrap(), Key::new("test").unwrap()))
}

struct Harness {
    router: Router,
    lines: Arc<Mutex<Vec<String>>>,
    clock: TestClock,
}

fn capture(lines: &Arc<Mutex<Vec<String>>>) -> Log {
    let lines = lines.clone();
    Arc::new(move |level, msg, fields| {
        lines.lock().unwrap().push(logline::format(
            chrono::Local::now().fixed_offset(),
            1,
            level,
            msg,
            fields,
        ))
    })
}

fn files() -> Files {
    HashMap::from([
        ("index.html", b"<h1>terminal-share</h1>".as_slice()),
        ("share.html", b"<h1>share</h1>".as_slice()),
        ("share.js", b"export {};".as_slice()),
    ])
}

fn harness() -> Harness {
    let (key, _) = keys();
    let jwks = Jwks::new(&[key]).serve();
    let clock = TestClock::new();
    let lines = Arc::new(Mutex::new(Vec::new()));
    let router = router(Config {
        store: Arc::new(Memory::new()),
        auth: Arc::new(Verifier::new(&jwks, no_retry(), clock.clock())),
        public_url: "https://share.romaine.life".to_string(),
        files: files(),
        log: capture(&lines),
        now: clock.clock(),
    });
    Harness {
        router,
        lines,
        clock,
    }
}

impl Harness {
    fn token(&self, device: &str) -> String {
        keys().0.sign(&machine(device, self.clock.now()))
    }

    async fn post(&self, body: &Value, token: Option<&str>) -> (StatusCode, HeaderMap, Vec<u8>) {
        send(
            &self.router,
            "POST",
            "/api/snapshots",
            body.to_string().into_bytes(),
            token,
        )
        .await
    }

    async fn get(&self, path: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
        send(&self.router, "GET", path, vec![], None).await
    }

    fn lines(&self) -> Vec<String> {
        self.lines.lock().unwrap().clone()
    }
}

fn valid_body() -> Value {
    json!({
        "cols": 80,
        "rows": 24,
        "vt": "\x1b[H\x1b[2J\x1b[1;32mnelson\x1b[0m:~$ ls\r\n docs",
        "title": "at:1 shell",
        "theme": {
            "foreground": "#CCCCCC", "background": "#1e1e1e", "cursor": "#ffffff",
            "palette": ["#000000", "#cd3131", "#0dbc79", "#e5e510", "#2472c8", "#bc3fbc", "#11a8cd", "#e5e5e5",
                "#666666", "#f14c4c", "#23d18b", "#f5f543", "#3b8eea", "#d670d6", "#29b8db", "#ffffff"],
        },
        "font": {"family": "CaskaydiaMono NF"},
    })
}

/// Checks the answer is `status` with the JSON error shape, and returns its sentence.
fn error_of(res: (StatusCode, HeaderMap, Vec<u8>), status: u16) -> String {
    let (got, headers, body) = res;
    let text = String::from_utf8_lossy(&body);
    assert_eq!(got.as_u16(), status, "{text}");
    assert_eq!(headers.get("content-type").unwrap(), "application/json");
    let body: serde_json::Map<String, Value> =
        serde_json::from_slice(&body).unwrap_or_else(|_| panic!("not JSON: {text}"));
    let sentence = body
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(
        body.len() == 1 && !sentence.is_empty(),
        "not an error body: {text}"
    );
    assert!(
        sentence.ends_with('.'),
        "error isn't a sentence: {sentence:?}"
    );
    sentence.to_string()
}

fn json_of(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap()
}

#[tokio::test]
async fn round_trip() {
    let h = harness();
    let (status, headers, body) = h.post(&valid_body(), Some(&h.token("nelsonpc"))).await;
    assert_eq!(status, 201, "{}", String::from_utf8_lossy(&body));
    let created = json_of(&body);
    let id = created["id"].as_str().unwrap();
    assert!(snapshot::valid_id(id) && id.len() == 26, "id {id:?}");
    let url = format!("https://share.romaine.life/s/{id}");
    assert_eq!(created["url"], url);
    assert_eq!(headers.get("location").unwrap(), url.as_str());
    assert_eq!(
        created["expires_at"], "2026-12-18T10:00:00Z",
        "created + 30 days"
    );

    let (status, _, body) = h.get(&format!("/api/snapshots/{id}")).await;
    assert_eq!(status, 200);
    let record = json_of(&body);
    let want = valid_body();
    for field in ["vt", "title", "cols", "rows", "theme", "font"] {
        assert_eq!(record[field], want[field], "{field}");
    }
    for (field, value) in [
        ("id", id),
        ("created_at", "2026-11-18T10:00:00Z"),
        ("expires_at", "2026-12-18T10:00:00Z"),
        ("device", "nelsonpc"),
    ] {
        assert_eq!(record[field], value, "{field}");
    }
}

#[test]
fn ids_differ() {
    let mut seen = std::collections::HashSet::new();
    for _ in 0..1000 {
        let id = snapshot::new_id();
        assert!(snapshot::valid_id(&id) && seen.insert(id.clone()), "{id:?}");
    }
}

#[tokio::test]
async fn auth_refusals() {
    let h = harness();
    let (key, other) = keys();
    let mut not_machine = machine("nelsonpc", h.clock.now());
    not_machine.insert("purpose".into(), json!("user"));
    let body = valid_body().to_string().into_bytes();
    let cases = [
        ("no header", None, 401),
        ("not bearer", Some("Basic bmVsc29uOnB3".to_string()), 401),
        (
            "forged signature",
            Some(format!(
                "Bearer {}",
                other.sign(&machine("nelsonpc", h.clock.now()))
            )),
            401,
        ),
        (
            "not a machine token",
            Some(format!("Bearer {}", key.sign(&not_machine))),
            403,
        ),
        (
            "not a home PC",
            Some(format!("Bearer {}", h.token("nelson-laptop"))),
            403,
        ),
    ];
    for (name, header, status) in cases {
        let mut req = axum::http::Request::builder()
            .method("POST")
            .uri("/api/snapshots");
        if let Some(header) = header {
            req = req.header("authorization", header);
        }
        let res = {
            use tower::ServiceExt;
            h.router
                .clone()
                .oneshot(req.body(Body::from(body.clone())).unwrap())
                .await
                .unwrap()
        };
        let (parts, b) = res.into_parts();
        let b = axum::body::to_bytes(b, usize::MAX).await.unwrap().to_vec();
        if status == 401 {
            assert_eq!(
                parts.headers.get("www-authenticate").unwrap(),
                "Bearer",
                "{name}"
            );
        }
        error_of((parts.status, parts.headers, b), status);
    }
    for pc in ["nelsonpc", "upstairspc", "treadmill", "nelsonlaptop"] {
        let (status, _, _) = h.post(&valid_body(), Some(&h.token(pc))).await;
        assert_eq!(status, 201, "{pc}");
    }
}

#[tokio::test]
async fn validation() {
    let h = harness();
    let token = h.token("nelsonpc");
    let set = |path: &str, value: Option<Value>| {
        let mut body = valid_body();
        let parts: Vec<&str> = path.split('.').collect();
        let mut target = &mut body;
        for part in &parts[..parts.len() - 1] {
            target = target.get_mut(*part).unwrap();
        }
        let last = parts[parts.len() - 1];
        let map = target.as_object_mut().unwrap();
        match value {
            Some(v) => {
                map.insert(last.to_string(), v);
            }
            None => {
                map.remove(last);
            }
        }
        body
    };
    let palette = |n: usize| Value::from(vec!["#000000"; n]);
    let mut bad_palette = vec!["#000000"; 15];
    bad_palette.push("#gggggg");
    let cases = [
        ("cols missing", set("cols", None), "cols"),
        ("cols zero", set("cols", Some(json!(0))), "cols"),
        ("cols too wide", set("cols", Some(json!(1001))), "cols"),
        ("cols fractional", set("cols", Some(json!(80.5))), "cols"),
        ("cols a string", set("cols", Some(json!("80"))), "cols"),
        ("rows zero", set("rows", Some(json!(0))), "rows"),
        ("rows too tall", set("rows", Some(json!(501))), "rows"),
        ("vt missing", set("vt", None), "vt"),
        ("vt empty", set("vt", Some(json!(""))), "vt"),
        (
            "title too long",
            set("title", Some(json!("x".repeat(257)))),
            "title",
        ),
        ("theme missing", set("theme", None), "theme"),
        (
            "foreground not hex",
            set("theme.foreground", Some(json!("red"))),
            "theme.foreground",
        ),
        (
            "background short hex",
            set("theme.background", Some(json!("#fff"))),
            "theme.background",
        ),
        ("cursor missing", set("theme.cursor", None), "theme.cursor"),
        (
            "palette 15",
            set("theme.palette", Some(palette(15))),
            "theme.palette",
        ),
        (
            "palette 17",
            set("theme.palette", Some(palette(17))),
            "theme.palette",
        ),
        (
            "palette bad color",
            set("theme.palette", Some(json!(bad_palette))),
            "theme.palette[15]",
        ),
        (
            "palette numbers",
            set("theme.palette", Some(json!([1, 2]))),
            "theme.palette",
        ),
        ("font missing", set("font", None), "font.family"),
        (
            "family empty",
            set("font.family", Some(json!(" "))),
            "font.family",
        ),
        (
            "family with quotes",
            set("font.family", Some(json!("Mono\", evil"))),
            "font.family",
        ),
        ("array body", json!([1]), "JSON object"),
    ];
    for (name, body, want) in cases {
        let sentence = error_of(h.post(&body, Some(&token)).await, 400);
        assert!(
            sentence.contains(want),
            "{name}: {sentence:?} doesn't name {want}"
        );
    }
    for (name, raw) in [
        ("not JSON", "{"),
        ("two objects", "{} {}"),
        ("null", "null"),
    ] {
        let res = send(
            &h.router,
            "POST",
            "/api/snapshots",
            raw.as_bytes().to_vec(),
            Some(&token),
        )
        .await;
        let (status, _, _) = &res;
        assert_eq!(*status, 400, "{name}");
        error_of(res, 400);
    }
    // A title may be empty or absent.
    let (status, _, _) = h.post(&set("title", None), Some(&token)).await;
    assert_eq!(status, 201, "no title");
}

#[tokio::test]
async fn size_limit() {
    let h = harness();
    let token = h.token("nelsonpc");
    let mut body = valid_body();
    body["vt"] = json!("x".repeat(MAX_BODY));
    let data = body.to_string().into_bytes();

    // A Content-Length past the limit is refused before reading.
    let req = axum::http::Request::builder()
        .method("POST")
        .uri("/api/snapshots")
        .header("authorization", format!("Bearer {token}"))
        .header("content-length", data.len())
        .body(Body::from(data.clone()))
        .unwrap();
    let res = {
        use tower::ServiceExt;
        h.router.clone().oneshot(req).await.unwrap()
    };
    let (parts, b) = res.into_parts();
    let b = axum::body::to_bytes(b, usize::MAX).await.unwrap().to_vec();
    error_of((parts.status, parts.headers, b), 413);

    // Without a Content-Length the limit holds while reading.
    error_of(h.post(&body, Some(&token)).await, 413);

    // Exactly the limit is accepted.
    body["vt"] = json!("");
    let base = body.to_string().len();
    body["vt"] = json!("x".repeat(MAX_BODY - base));
    let data = body.to_string().into_bytes();
    assert_eq!(data.len(), MAX_BODY);
    let (status, _, _) = send(&h.router, "POST", "/api/snapshots", data, Some(&token)).await;
    assert_eq!(status, 201, "a body of exactly 1 MiB");
}

#[tokio::test]
async fn expired_and_missing() {
    let h = harness();
    let (_, _, body) = h.post(&valid_body(), Some(&h.token("nelsonpc"))).await;
    let id = json_of(&body)["id"].as_str().unwrap().to_string();

    h.clock.advance(LIFETIME - Duration::from_secs(1));
    let (status, _, _) = h.get(&format!("/api/snapshots/{id}")).await;
    assert_eq!(status, 200, "a second before expiry");
    h.clock.advance(Duration::from_secs(1));
    for (name, path) in [
        ("expired", format!("/api/snapshots/{id}")),
        (
            "never was",
            "/api/snapshots/abcdefghijklmnopqrstuvwxyz".to_string(),
        ),
        ("malformed", "/api/snapshots/not-an-id".to_string()),
    ] {
        assert_eq!(error_of(h.get(&path).await, 404), MISSING, "{name}");
    }
}

struct FailingStore;

impl Store for FailingStore {
    fn put(&self, _: &str, _: &[u8]) -> Result<(), StoreError> {
        Err(StoreError::Failed("storage down".to_string()))
    }
    fn get(&self, _: &str) -> Result<Vec<u8>, StoreError> {
        Err(StoreError::Failed("storage down".to_string()))
    }
}

fn fields(line: &str) -> (logline::Level, String, HashMap<String, String>) {
    let e =
        logline::parse(line).unwrap_or_else(|e| panic!("not a standard log line ({e}): {line}"));
    (e.level, e.message, e.fields.into_iter().collect())
}

#[tokio::test]
async fn store_failure_is_a_server_error() {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let r = router(Config {
        store: Arc::new(FailingStore),
        auth: Arc::new(|_: &str| Ok::<String, Refusal>("nelsonpc".to_string())),
        public_url: String::new(),
        files: files(),
        log: capture(&lines),
        now: crate::system_clock(),
    });
    let body = valid_body().to_string().into_bytes();
    error_of(
        send(&r, "POST", "/api/snapshots", body, Some("token")).await,
        500,
    );
    error_of(
        send(
            &r,
            "GET",
            "/api/snapshots/abcdefghijklmnopqrstuvwxyz",
            vec![],
            None,
        )
        .await,
        500,
    );
    let lines = lines.lock().unwrap().clone();
    assert_eq!(lines.len(), 2, "a line for each failed request: {lines:?}");
    for line in &lines {
        let (level, _, f) = fields(line);
        assert!(
            level == logline::Level::Error && f["status"] == "500" && f["error"] == "storage down",
            "a store failure is an error line that says why: {line}"
        );
    }
}

#[tokio::test]
async fn log_lines() {
    let h = harness();
    let token = h.token("nelsonpc");
    let (_, _, body) = h.post(&valid_body(), Some(&token)).await;
    let id = json_of(&body)["id"].as_str().unwrap().to_string();
    h.get(&format!("/s/{id}")).await;
    h.get("/healthz").await;

    let lines = h.lines();
    assert_eq!(
        lines.len(),
        2,
        "a line for the POST and the page, none for the passing health check: {lines:?}"
    );
    let (level, message, post) = fields(&lines[0]);
    assert!(
        level == logline::Level::Info
            && message == "request"
            && post["method"] == "POST"
            && post["path"] == "/api/snapshots"
            && post["status"] == "201"
            && post["device"] == "nelsonpc"
            && !post["ms"].is_empty(),
        "POST line: {}",
        lines[0]
    );
    let (_, _, page) = fields(&lines[1]);
    assert!(
        page["method"] == "GET"
            && page["path"] == format!("/s/{}…", &id[..6])
            && page["status"] == "200",
        "page line: {}",
        lines[1]
    );
    let all = lines.join("\n");
    for secret in [token.as_str(), id.as_str(), "nelson\x1b", "docs"] {
        assert!(!all.contains(secret), "the log holds {secret:?}");
    }
}

#[tokio::test]
async fn pages_and_health() {
    let h = harness();
    for (path, want) in [
        ("/", "terminal-share"),
        ("/s/abcdefghijklmnopqrstuvwxyz", "share"),
        ("/healthz", "ok"),
    ] {
        let (status, _, body) = h.get(path).await;
        assert!(
            status == 200 && String::from_utf8_lossy(&body).contains(want),
            "{path}: HTTP {status}"
        );
    }
    let (_, headers, _) = h.get("/s/abcdefghijklmnopqrstuvwxyz").await;
    let csp = headers
        .get("content-security-policy")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(csp.contains("'wasm-unsafe-eval'"), "share page CSP {csp:?}");
    let (status, headers, _) = h.get("/assets/share.js").await;
    assert_eq!(status, 200);
    assert_eq!(
        headers.get("content-type").unwrap(),
        "text/javascript; charset=utf-8"
    );
    let (status, _, _) = h.get("/assets/").await;
    assert_eq!(status, 404, "asset directory listing");
    error_of(h.get("/api/nothing").await, 404);
    error_of(
        send(&h.router, "PUT", "/api/snapshots", vec![], None).await,
        404,
    );
}

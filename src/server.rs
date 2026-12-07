//! terminal-share's HTTP routes: the snapshot API, the page that draws a snapshot, and the
//! health check.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chrono::{DateTime, SecondsFormat, Utc};
use http_body_util::{BodyExt, LengthLimitError, Limited};

use crate::auth::{Authenticator, Refusal};
use crate::snapshot::{self, Record};
use crate::store::{Store, StoreError};
use crate::{Clock, Log};

/// The largest snapshot a home PC may post.
pub const MAX_BODY: usize = 1 << 20;
/// How long a share's link works.
pub const LIFETIME: Duration = Duration::from_secs(30 * 24 * 60 * 60);

const MISSING: &str = "This share has expired or never existed.";
/// The page draws with WebAssembly, fetched from this origin like everything else.
const PAGE_CSP: &str = "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; font-src 'self'; \
connect-src 'self'; img-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// The page's files by their path under web/static: index.html, share.html and what they load.
pub type Files = HashMap<&'static str, &'static [u8]>;

pub struct Config {
    pub store: Arc<dyn Store>,
    pub auth: Arc<dyn Authenticator>,
    /// The origin share links name, such as https://share.romaine.life.
    pub public_url: String,
    pub files: Files,
    /// One line per request.
    pub log: Log,
    pub now: Clock,
}

type Shared = State<Arc<Config>>;

/// Every route, each request logged.
pub fn router(c: Config) -> Router {
    let c = Arc::new(c);
    Router::new()
        .route(
            "/api/snapshots",
            post(create_snapshot).fallback(no_api_route),
        )
        .route(
            "/api/snapshots/{id}",
            get(get_snapshot).fallback(no_api_route),
        )
        .route("/healthz", get(health))
        .route("/", get(index_page))
        .route("/s/{id}", get(share_page))
        .route("/assets/{*path}", get(asset))
        .fallback(fallback)
        .layer(middleware::from_fn_with_state(c.clone(), logged))
        .with_state(c)
}

/// What a handler adds to its request's log line, carried out on the response.
#[derive(Clone, Default)]
struct RequestInfo {
    device: Option<String>,
    error: Option<String>,
}

fn with_info(mut res: Response, device: Option<&str>, error: Option<String>) -> Response {
    res.extensions_mut().insert(RequestInfo {
        device: device.map(str::to_string),
        error,
    });
    res
}

/// Writes one line per request: method, path, status, duration, and the device for a share.
/// A share's id is the key to it, so the line keeps only its first characters; tokens and
/// snapshot content never reach the log. A passing health check isn't logged: the kubelet's
/// probes would be most of the lines.
async fn logged(State(c): Shared, req: Request, next: Next) -> Response {
    let start = Instant::now();
    let method = req.method().to_string();
    let path = req.uri().path().to_string();
    let res = next.run(req).await;
    let status = res.status().as_u16();
    if path == "/healthz" && status == 200 {
        return res;
    }
    let info = res
        .extensions()
        .get::<RequestInfo>()
        .cloned()
        .unwrap_or_default();
    let level = if status >= 500 {
        logline::Level::Error
    } else {
        logline::Level::Info
    };
    let path = redact_path(&path);
    let ms = start.elapsed().as_millis();
    let mut fields: Vec<(&str, &dyn std::fmt::Display)> = vec![
        ("method", &method),
        ("path", &path),
        ("status", &status),
        ("ms", &ms),
    ];
    if let Some(device) = &info.device {
        fields.push(("device", device));
    }
    // A store's or the token check's error text is from outside the program.
    let error = info.error.as_deref().map(logline::redact);
    if let Some(error) = &error {
        fields.push(("error", error));
    }
    (c.log)(level, "request", &fields);
    res
}

fn redact_path(path: &str) -> String {
    for prefix in ["/s/", "/api/snapshots/"] {
        if let Some(rest) = path.strip_prefix(prefix)
            && rest.len() > 6
            && rest.is_char_boundary(6)
        {
            return format!("{prefix}{}…", &rest[..6]);
        }
    }
    path.to_string()
}

fn json_response(status: StatusCode, value: &serde_json::Value) -> Response {
    let mut res = (status, format!("{value}\n")).into_response();
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    res
}

fn error_response(status: StatusCode, sentence: &str) -> Response {
    json_response(status, &serde_json::json!({ "error": sentence }))
}

async fn no_api_route() -> Response {
    error_response(StatusCode::NOT_FOUND, "There is no such API route.")
}

async fn fallback(req: Request) -> Response {
    if req.uri().path().starts_with("/api/") {
        return no_api_route().await;
    }
    not_found()
}

fn not_found() -> Response {
    let mut res = (StatusCode::NOT_FOUND, "404 page not found\n").into_response();
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    res
}

async fn health() -> Response {
    (
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        "ok\n",
    )
        .into_response()
}

fn bearer(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("Bearer") && !token.is_empty()).then(|| token.to_string())
}

fn unauthorized(mut res: Response) -> Response {
    res.headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    res
}

fn rfc3339(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn now_utc(c: &Config) -> DateTime<Utc> {
    DateTime::<Utc>::from((c.now)())
}

async fn create_snapshot(State(c): Shared, req: Request) -> Response {
    let Some(token) = bearer(req.headers()) else {
        return unauthorized(error_response(
            StatusCode::UNAUTHORIZED,
            "Sharing needs an auth.romaine.life machine token as Authorization: Bearer <token>.",
        ));
    };
    let auth = c.auth.clone();
    let checked = tokio::task::spawn_blocking(move || auth.device(&token))
        .await
        .unwrap_or_else(|_| {
            Err(Refusal {
                status: 401,
                message: "The token is not a valid auth.romaine.life token.".to_string(),
            })
        });
    let device = match checked {
        Ok(device) => device,
        Err(refusal) => {
            let status = StatusCode::from_u16(refusal.status).unwrap_or(StatusCode::UNAUTHORIZED);
            let mut res = error_response(status, &refusal.message);
            if status == StatusCode::UNAUTHORIZED {
                res = unauthorized(res);
            }
            return with_info(res, None, Some(refusal.message));
        }
    };
    let done = |res: Response, error: Option<String>| with_info(res, Some(&device), error);

    let too_large = format!("The snapshot is larger than {} MiB.", MAX_BODY >> 20);
    let length = req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if length.is_some_and(|n| n > MAX_BODY as u64) {
        return done(
            error_response(StatusCode::PAYLOAD_TOO_LARGE, &too_large),
            None,
        );
    }
    let body = match Limited::new(req.into_body(), MAX_BODY).collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(e) if e.downcast_ref::<LengthLimitError>().is_some() => {
            return done(
                error_response(StatusCode::PAYLOAD_TOO_LARGE, &too_large),
                None,
            );
        }
        Err(_) => {
            return done(
                error_response(StatusCode::BAD_REQUEST, "The body could not be read."),
                None,
            );
        }
    };
    let snapshot = match snapshot::parse(&body) {
        Ok(s) => s,
        Err(sentence) => return done(error_response(StatusCode::BAD_REQUEST, &sentence), None),
    };

    let created = DateTime::<Utc>::from_timestamp(now_utc(&c).timestamp(), 0).unwrap_or_default();
    let record = Record {
        id: snapshot::new_id(),
        created_at: rfc3339(created),
        expires_at: rfc3339(created + LIFETIME),
        device: device.clone(),
        snapshot,
    };
    let data = serde_json::to_vec(&record).expect("a record is JSON");
    let store = c.store.clone();
    let id = record.id.clone();
    let stored = tokio::task::spawn_blocking(move || store.put(&id, &data))
        .await
        .unwrap_or_else(|e| Err(StoreError::Failed(e.to_string())));
    if let Err(e) = stored {
        return done(
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The snapshot could not be stored; try again.",
            ),
            Some(e.to_string()),
        );
    }
    let url = format!("{}/s/{}", c.public_url.trim_end_matches('/'), record.id);
    let mut res = json_response(
        StatusCode::CREATED,
        &serde_json::json!({ "expires_at": record.expires_at, "id": record.id, "url": url }),
    );
    if let Ok(location) = HeaderValue::from_str(&url) {
        res.headers_mut().insert(header::LOCATION, location);
    }
    done(res, None)
}

async fn get_snapshot(State(c): Shared, Path(id): Path<String>) -> Response {
    if !snapshot::valid_id(&id) {
        return error_response(StatusCode::NOT_FOUND, MISSING);
    }
    let store = c.store.clone();
    let read = tokio::task::spawn_blocking(move || store.get(&id))
        .await
        .unwrap_or_else(|e| Err(StoreError::Failed(e.to_string())));
    let failed = |why: String| {
        with_info(
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The share could not be read; try again.",
            ),
            None,
            Some(why),
        )
    };
    let data = match read {
        Ok(data) => data,
        Err(StoreError::NotFound) => return error_response(StatusCode::NOT_FOUND, MISSING),
        Err(StoreError::Failed(why)) => return failed(why),
    };
    let record: Record = match serde_json::from_slice(&data) {
        Ok(r) => r,
        Err(e) => return failed(format!("stored record: {e}")),
    };
    // The blob's lifecycle rule deletes it some time after it expires; until then the server
    // is what refuses it.
    let live =
        DateTime::parse_from_rfc3339(&record.expires_at).is_ok_and(|expires| now_utc(&c) < expires);
    if !live {
        return error_response(StatusCode::NOT_FOUND, MISSING);
    }
    let mut res = json_response(
        StatusCode::OK,
        &serde_json::to_value(&record).expect("a record is JSON"),
    );
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=300"),
    );
    res
}

async fn index_page(State(c): Shared) -> Response {
    page(&c, "index.html", false)
}

async fn share_page(State(c): Shared) -> Response {
    page(&c, "share.html", true)
}

/// One of the static pages. A share's page fetches its snapshot itself, so it is the same
/// file for every id, and it says so when the id is unknown.
fn page(c: &Config, name: &str, share: bool) -> Response {
    let Some(data) = c.files.get(name) else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "page missing\n").into_response();
    };
    let mut res = Body::from(*data).into_response();
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(PAGE_CSP),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    if share {
        h.insert("x-robots-tag", HeaderValue::from_static("noindex"));
    }
    res
}

/// Content types set here rather than from a system table: WebAssembly must be
/// application/wasm to compile while it streams.
fn content_type(name: &str) -> &'static str {
    match name.rsplit_once('.').map_or("", |(_, ext)| ext) {
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "html" => "text/html; charset=utf-8",
        "wasm" => "application/wasm",
        "woff2" => "font/woff2",
        "txt" => "text/plain; charset=utf-8",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        _ => "application/octet-stream",
    }
}

/// The page's files under /assets/; no directory listings.
async fn asset(State(c): Shared, Path(path): Path<String>) -> Response {
    let Some(data) = c.files.get(path.as_str()) else {
        return not_found();
    };
    let mut res = Body::from(*data).into_response();
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(content_type(&path)),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=3600"),
    );
    res
}

/// One request through the router, without a network: its status, headers and body.
pub async fn send(
    r: &Router,
    method: &str,
    path: &str,
    body: Vec<u8>,
    token: Option<&str>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    use tower::ServiceExt;
    let mut req = axum::http::Request::builder().method(method).uri(path);
    if let Some(token) = token {
        req = req.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let res = r
        .clone()
        .oneshot(req.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let (parts, body) = res.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX)
        .await
        .unwrap_or_default();
    (parts.status, parts.headers, bytes.to_vec())
}

#[cfg(test)]
mod tests;

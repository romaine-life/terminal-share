//! The blob store against a stand-in for Entra's token endpoint and blob storage, checking
//! what the REST calls carry.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Form, Path};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{post, put};

use super::*;
use crate::auth::tests::{TestClock, no_retry};
use crate::azure::WorkloadIdentity;

#[derive(Default)]
struct Fake {
    blobs: HashMap<String, Vec<u8>>,
    exchanges: Vec<HashMap<String, String>>,
    bad_auth: usize,
}

fn fake() -> (String, Arc<Mutex<Fake>>) {
    let state = Arc::new(Mutex::new(Fake::default()));
    let (t, p, g) = (state.clone(), state.clone(), state.clone());
    let authorized = |s: &Arc<Mutex<Fake>>, h: &HeaderMap| {
        let ok = h
            .get("authorization")
            .is_some_and(|v| v == "Bearer access-1")
            && h.get("x-ms-version").is_some_and(|v| v == "2023-11-03")
            && h.get("x-ms-date")
                .is_some_and(|v| v.to_str().unwrap().ends_with(" GMT"));
        if !ok {
            s.lock().unwrap().bad_auth += 1;
        }
        ok
    };
    let app = Router::new()
        .route(
            "/tenant-1/oauth2/v2.0/token",
            post(move |Form(form): Form<HashMap<String, String>>| async move {
                t.lock().unwrap().exchanges.push(form);
                axum::Json(serde_json::json!({"token_type": "Bearer", "access_token": "access-1", "expires_in": 3600}))
            }),
        )
        .route(
            "/snapshots/{name}",
            put(move |Path(name): Path<String>, h: HeaderMap, body: Bytes| async move {
                if !authorized(&p, &h) {
                    return StatusCode::FORBIDDEN.into_response();
                }
                assert_eq!(h.get("x-ms-blob-type").unwrap(), "BlockBlob");
                assert_eq!(h.get("x-ms-blob-content-type").unwrap(), "application/json");
                assert_eq!(h.get("if-none-match").unwrap(), "*");
                let mut s = p.lock().unwrap();
                if s.blobs.contains_key(&name) {
                    return (StatusCode::CONFLICT, [("x-ms-error-code", "BlobAlreadyExists")]).into_response();
                }
                s.blobs.insert(name, body.to_vec());
                StatusCode::CREATED.into_response()
            })
            .get(move |Path(name): Path<String>, h: HeaderMap| async move {
                if !authorized(&g, &h) {
                    return StatusCode::FORBIDDEN.into_response();
                }
                match g.lock().unwrap().blobs.get(&name) {
                    Some(b) => b.clone().into_response(),
                    None => (StatusCode::NOT_FOUND, [("x-ms-error-code", "BlobNotFound")]).into_response(),
                }
            }),
        )
        .route(
            "/gone/{name}",
            axum::routing::get(|| async {
                (StatusCode::NOT_FOUND, [("x-ms-error-code", "ContainerNotFound")])
            }),
        );
    (crate::testissuer::serve(app), state)
}

fn blob(base: &str, container: &str, clock: &TestClock) -> Blob {
    let file = std::env::temp_dir().join(format!("terminal-share-token-{}", std::process::id()));
    std::fs::write(&file, "projected-token\n").unwrap();
    let identity = WorkloadIdentity::new(
        base,
        "tenant-1",
        "client-1",
        file.to_str().unwrap(),
        no_retry(),
        clock.clock(),
    );
    Blob::new(
        &format!("{base}/"),
        container,
        Arc::new(identity),
        no_retry(),
    )
}

#[test]
fn puts_and_gets_blobs_with_the_workload_identity() {
    let (base, state) = fake();
    let clock = TestClock::new();
    let b = blob(&base, "snapshots", &clock);

    b.put("abc", br#"{"id":"abc"}"#).unwrap();
    assert_eq!(b.get("abc").unwrap(), br#"{"id":"abc"}"#);
    assert_eq!(b.get("nothing"), Err(StoreError::NotFound));
    // A blob that exists is never replaced.
    assert!(
        matches!(b.put("abc", b"{}"), Err(StoreError::Failed(why)) if why.contains("409") && why.contains("BlobAlreadyExists"))
    );

    let s = state.lock().unwrap();
    assert_eq!(s.bad_auth, 0);
    assert!(s.blobs.contains_key("abc.json"));
    // One exchange, kept for the calls after it.
    assert_eq!(s.exchanges.len(), 1);
    let form = &s.exchanges[0];
    assert_eq!(form["grant_type"], "client_credentials");
    assert_eq!(form["client_id"], "client-1");
    assert_eq!(form["scope"], "https://storage.azure.com/.default");
    assert_eq!(
        form["client_assertion_type"],
        "urn:ietf:params:oauth:client-assertion-type:jwt-bearer"
    );
    assert_eq!(form["client_assertion"], "projected-token");
}

#[test]
fn exchanges_again_before_the_token_expires() {
    let (base, state) = fake();
    let clock = TestClock::new();
    let b = blob(&base, "snapshots", &clock);
    b.put("one", b"{}").unwrap();
    clock.advance(std::time::Duration::from_secs(54 * 60));
    b.get("one").unwrap();
    assert_eq!(
        state.lock().unwrap().exchanges.len(),
        1,
        "still 6 minutes left"
    );
    clock.advance(std::time::Duration::from_secs(60));
    b.get("one").unwrap();
    assert_eq!(state.lock().unwrap().exchanges.len(), 2, "5 minutes left");
}

#[test]
fn a_missing_container_is_a_failure_not_a_missing_share() {
    let (base, _) = fake();
    let b = blob(&base, "gone", &TestClock::new());
    assert!(
        matches!(b.get("abc"), Err(StoreError::Failed(why)) if why.contains("ContainerNotFound"))
    );
}

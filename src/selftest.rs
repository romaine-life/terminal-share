//! `--self-test`: the built image's routes against stand-ins (an in-memory store and a
//! stand-in for auth.romaine.life on loopback), each checked. The image's check runs it
//! read-only with no network beyond the host.

use std::sync::Arc;
use std::time::SystemTime;

use crate::auth::Verifier;
use crate::server::{self, Config};
use crate::store::Memory;
use crate::testissuer::{self, Jwks, Key};

/// What the image must serve for the page to draw: the page's own files and the engine the
/// build stage put in static/vendor/, each with the type a browser needs.
const ASSETS: [(&str, &str); 8] = [
    ("/assets/share.js", "text/javascript"),
    ("/assets/share-lib.js", "text/javascript"),
    ("/assets/share.css", "text/css"),
    (
        "/assets/fonts/CaskaydiaMonoNerdFont-Regular.woff2",
        "font/woff2",
    ),
    (
        "/assets/fonts/CaskaydiaMonoNerdFont-Bold.woff2",
        "font/woff2",
    ),
    ("/assets/vendor/rioterm/dist/index.js", "text/javascript"),
    (
        "/assets/vendor/rioterm/wasm/librio_wasm.js",
        "text/javascript",
    ),
    (
        "/assets/vendor/rioterm/wasm/librio_wasm_bg.wasm",
        "application/wasm",
    ),
];

pub async fn run() -> Result<(), String> {
    let key = Key::new("self-test")?;
    let jwks = Jwks::new(&[&key]).serve();
    let client = netclient::Client::new(netclient::Options {
        no_retry: true,
        ..Default::default()
    });
    let files = crate::web::files();
    if !files.contains_key("vendor/rioterm/package.json") {
        return Err("the engine isn't embedded".to_string());
    }
    let r = server::router(Config {
        store: Arc::new(Memory::new()),
        auth: Arc::new(Verifier::new(
            &format!("{jwks}/jwks"),
            client,
            crate::system_clock(),
        )),
        public_url: "https://share.romaine.life".to_string(),
        files,
        log: crate::no_log(),
        now: crate::system_clock(),
    });

    let expect = async |method: &str,
                        path: &str,
                        body: Vec<u8>,
                        token: Option<&str>,
                        status: u16,
                        ctype: &str| {
        let (got, headers, data) = server::send(&r, method, path, body, token).await;
        let got_type = headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if got.as_u16() != status || !got_type.starts_with(ctype) || data.is_empty() {
            return Err(format!(
                "{method} {path}: HTTP {}, {got_type:?}, {} bytes; want HTTP {status}, {ctype}",
                got.as_u16(),
                data.len()
            ));
        }
        Ok(data)
    };

    expect("GET", "/healthz", vec![], None, 200, "text/plain").await?;
    for page in ["/", "/s/abcdefghijklmnopqrstuvwxyz"] {
        expect("GET", page, vec![], None, 200, "text/html").await?;
    }
    for (path, ctype) in ASSETS {
        expect("GET", path, vec![], None, 200, ctype).await?;
    }

    let palette: Vec<&str> = "#000000 #800000 #008000 #808000 #000080 #800080 #008080 #c0c0c0 #808080 #ff0000 #00ff00 #ffff00 #0000ff #ff00ff #00ffff #ffffff"
        .split(' ')
        .collect();
    let vt = "\x1b[32mself-test\x1b[0m\r\n$ ";
    let body = serde_json::json!({
        "cols": 20, "rows": 2, "vt": vt, "title": "self-test",
        "theme": {"foreground": "#cccccc", "background": "#000000", "cursor": "#ffffff", "palette": palette},
        "font": {"family": "CaskaydiaMono NF"},
    })
    .to_string()
    .into_bytes();
    expect(
        "POST",
        "/api/snapshots",
        body.clone(),
        None,
        401,
        "application/json",
    )
    .await?;
    let token = key.sign(&testissuer::machine("nelsonpc", SystemTime::now()));
    let created = expect(
        "POST",
        "/api/snapshots",
        body,
        Some(&token),
        201,
        "application/json",
    )
    .await?;
    let answer: serde_json::Value = serde_json::from_slice(&created).map_err(|_| {
        format!(
            "POST /api/snapshots answered {}",
            String::from_utf8_lossy(&created)
        )
    })?;
    let id = answer["id"].as_str().unwrap_or_default();
    if id.is_empty() {
        return Err(format!(
            "POST /api/snapshots answered {}",
            String::from_utf8_lossy(&created)
        ));
    }
    let read = expect(
        "GET",
        &format!("/api/snapshots/{id}"),
        vec![],
        None,
        200,
        "application/json",
    )
    .await?;
    let record: serde_json::Value = serde_json::from_slice(&read).unwrap_or_default();
    if record["vt"] != vt || record["device"] != "nelsonpc" {
        return Err(format!(
            "GET /api/snapshots/<id>: {}",
            String::from_utf8_lossy(&read)
        ));
    }
    expect(
        "GET",
        "/api/snapshots/abcdefghijklmnopqrstuvwxyz",
        vec![],
        None,
        404,
        "application/json",
    )
    .await?;
    Ok(())
}

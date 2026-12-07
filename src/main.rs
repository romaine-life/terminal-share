//! terminal-share stores snapshots of home PCs' terminal windows and serves each at a
//! public link that draws it.
//!
//! Environment:
//!
//! - `PORT`: listen port (8080)
//! - `PUBLIC_URL`: origin share links name (https://share.romaine.life)
//! - `STORAGE_ACCOUNT_URL`: blob endpoint, https://<account>.blob.core.windows.net/
//! - `STORAGE_CONTAINER`: blob container (snapshots)
//! - in the cluster, the workload identity webhook's `AZURE_CLIENT_ID`, `AZURE_TENANT_ID`,
//!   `AZURE_FEDERATED_TOKEN_FILE` and `AZURE_AUTHORITY_HOST`
//!
//! Flags: `--memory` keeps snapshots in memory instead of Azure Blob (running locally);
//! `--self-test` checks the built image and exits (the web-app suite's image check).

use std::sync::Arc;
use std::time::Duration;

use terminal_share::auth::{self, Verifier};
use terminal_share::azure::WorkloadIdentity;
use terminal_share::store::{Blob, Memory, Store};
use terminal_share::{Log, selftest, server, stdout_log, system_clock, web};

fn env(name: &str, fallback: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| fallback.to_string())
}

#[tokio::main]
async fn main() {
    let (mut self_test, mut memory) = (false, false);
    for arg in std::env::args().skip(1) {
        match arg.trim_start_matches('-') {
            "self-test" if arg.starts_with('-') => self_test = true,
            "memory" if arg.starts_with('-') => memory = true,
            _ => {
                eprintln!("usage: terminal-share [--memory] [--self-test]");
                std::process::exit(2);
            }
        }
    }
    if self_test {
        if let Err(e) = selftest::run().await {
            eprintln!("terminal-share self-test failed: {e}");
            std::process::exit(1);
        }
        println!("terminal-share self-test passed");
        return;
    }
    let log = stdout_log();
    if let Err(e) = run(memory, log.clone()).await {
        log(
            logline::Level::Error,
            "terminal-share stopped",
            &[("error", &logline::redact(&e))],
        );
        std::process::exit(1);
    }
}

async fn run(memory: bool, log: Log) -> Result<(), String> {
    let store: Arc<dyn Store> = if memory {
        Arc::new(Memory::new())
    } else {
        let account_url = std::env::var("STORAGE_ACCOUNT_URL").unwrap_or_default();
        if account_url.is_empty() {
            return Err("STORAGE_ACCOUNT_URL is not set (or run with --memory)".to_string());
        }
        // A share waits on these calls, so they give up well inside a request's time.
        let client = netclient::Client::new(netclient::Options {
            dial: Duration::from_secs(10),
            headers: Duration::from_secs(20),
            idle: Duration::from_secs(20),
            give_up: Duration::from_secs(30),
            log: Some(auth::retry_log(log.clone())),
            redirects: netclient::Redirects::Never,
            ..Default::default()
        });
        let identity = WorkloadIdentity::from_env(client.clone(), system_clock())?;
        Arc::new(Blob::new(
            &account_url,
            &env("STORAGE_CONTAINER", "snapshots"),
            Arc::new(identity),
            client,
        ))
    };

    let router = server::router(server::Config {
        store,
        auth: Arc::new(Verifier::new(
            auth::JWKS_URL,
            Verifier::client(log.clone()),
            system_clock(),
        )),
        public_url: env("PUBLIC_URL", "https://share.romaine.life"),
        files: web::files(),
        log: log.clone(),
        now: system_clock(),
    });
    let addr = format!(":{}", env("PORT", "8080"));
    let listener = tokio::net::TcpListener::bind(format!("0.0.0.0{addr}"))
        .await
        .map_err(|e| format!("listen tcp {addr}: {e}"))?;
    log(
        logline::Level::Info,
        "terminal-share listening",
        &[("addr", &addr)],
    );
    // A rollout's SIGTERM: finish what's in flight, then exit.
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown())
        .await
        .map_err(|e| e.to_string())
}

async fn shutdown() {
    let interrupt = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("a SIGTERM handler");
        tokio::select! {
            _ = interrupt => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = interrupt.await;
}

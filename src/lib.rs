//! terminal-share stores snapshots of home PCs' terminal windows and serves each at a
//! public link that draws it (README.md has the contract).

pub mod auth;
pub mod azure;
pub mod selftest;
pub mod server;
pub mod snapshot;
pub mod store;
pub mod testissuer;
pub mod web;

use std::sync::Arc;
use std::time::SystemTime;

/// The clock; tests set it.
pub type Clock = Arc<dyn Fn() -> SystemTime + Send + Sync>;

/// The real time.
pub fn system_clock() -> Clock {
    Arc::new(SystemTime::now)
}

/// Where the service's lines go.
pub type Log = Arc<dyn Fn(logline::Level, &str, &[(&str, &dyn std::fmt::Display)]) + Send + Sync>;

/// A log on stdout, one line each, in the house's format, which the cluster ships.
pub fn stdout_log() -> Log {
    Arc::new(|level, msg, fields| {
        use std::io::Write;
        let line = logline::format(
            chrono::Local::now().fixed_offset(),
            std::process::id(),
            level,
            msg,
            fields,
        ) + "\n";
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(line.as_bytes());
        let _ = out.flush();
    })
}

/// A log that keeps nothing.
pub fn no_log() -> Log {
    Arc::new(|_, _, _| {})
}

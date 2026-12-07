//! The pages terminal-share serves, web/static, built into the binary (build.rs lists them).
//! static/vendor/ is the npm build's output (build.mjs), put there by the image's build
//! stage; a checkout without it still builds, and serves the pages without the engine they
//! load.

use crate::server::Files;

include!(concat!(env!("OUT_DIR"), "/static_files.rs"));

/// The page's files by their path under web/static.
pub fn files() -> Files {
    STATIC_FILES.iter().copied().collect()
}

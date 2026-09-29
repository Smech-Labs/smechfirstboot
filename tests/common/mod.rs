//! Helpers shared by the integration tests.
//!
//! `tests/` cannot import from the crate: it is a `[[bin]]` with no library
//! target. So this is a second, smaller copy of `src/testutil.rs` rather than
//! a use of it -- but one copy for both suites, not one per suite.

use std::path::{Path, PathBuf};
use std::process::Command;

/// A scratch directory that removes itself. No `tempfile`: the crate
/// deliberately does not depend on it, and the suite should not either.
pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new(tag: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!(
            "instance-setup-it-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("scratch");
        Scratch(dir)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Whether `tool` is installed, so a suite can skip rather than fail on a
/// machine that lacks it.
pub fn have(tool: &str) -> bool {
    Command::new(tool)
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Report a skipped test, or fail it when INSTANCE_SETUP_NO_SKIP is set: a
/// root or VM job sets it so a skip cannot pass as coverage.
pub fn skip(why: &str) {
    assert!(
        std::env::var_os("INSTANCE_SETUP_NO_SKIP").is_none(),
        "INSTANCE_SETUP_NO_SKIP is set, but: {why}"
    );
    eprintln!("skip: {why}");
}

/// The binary under test. The test binary sits in `target/<profile>/deps/`,
/// so it is two levels up.
pub fn instance_setup_bin() -> PathBuf {
    let mut p = std::env::current_exe().expect("current_exe");
    p.pop();
    p.pop();
    p.join("instance-setup")
}

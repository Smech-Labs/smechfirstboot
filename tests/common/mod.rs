//! Helpers shared by the integration tests.
//!
//! `tests/` cannot import from the crate: it is a `[[bin]]` with no library
//! target. So this is a second, smaller copy of `src/testutil.rs` rather than
//! a use of it -- but one copy for both suites, not one per suite.

use std::path::{Path, PathBuf};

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

/// Where `tool` is installed, so a suite can skip rather than fail on a
/// machine that lacks it. Looked up rather than run: mkfs.fat has no
/// `--version`, and a user's PATH need not carry the sbin directories.
pub fn tool(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;

    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(["/usr/sbin", "/sbin"].map(PathBuf::from))
        .map(|dir| dir.join(name))
        .find(|p| {
            std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

pub fn have(name: &str) -> bool {
    tool(name).is_some()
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

/// Cargo builds the binary before any integration test and names it here.
pub const BIN: &str = env!("CARGO_BIN_EXE_instance-setup");

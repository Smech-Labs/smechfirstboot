//! Test-only helpers shared by the unit tests in every module.
//!
//! `Scratch` was written out once per module, and the copies had already
//! drifted: different name recipes, and only one of them used
//! [`crate::atomic::uniq`], whose counter is what keeps two directories
//! created in the same nanosecond apart.

use std::path::{Path, PathBuf};

/// A scratch directory that removes itself. No `tempfile`: the crate
/// deliberately does not depend on it, and the suite should not either.
pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new(tag: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!(
            "instance-setup-test-{tag}-{}",
            crate::atomic::uniq()
        ));
        std::fs::create_dir_all(&dir).expect("create scratch");
        Scratch(dir)
    }

    pub fn dir(&self) -> &Path {
        &self.0
    }

    /// A path inside the scratch directory. Nothing is created.
    pub fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    /// Write `body` to `rel`, creating leading directories.
    pub fn write(&self, rel: &str, body: &[u8]) {
        let p = self.0.join(rel);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, body).expect("write");
    }

    pub fn passwd(&self, body: &str) {
        self.write("etc/passwd", body.as_bytes());
    }

    pub fn group(&self, body: &str) {
        self.write("etc/group", body.as_bytes());
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

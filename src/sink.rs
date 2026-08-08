//! The sink: the only stage that touches the system.
//!
//! Everything upstream of here is a pure transformation from seed bytes to a
//! set of named credentials. This module writes them, and it takes its root as
//! a parameter so the mapping layer is testable unprivileged against a temp
//! tree and so M6 offline mode is the same code path pointed somewhere else --
//! not a second implementation that can drift.
//!
//! `/run/credstore/` is the interface (PLAN.md 5.1). Stock systemd units
//! already carry matching `ImportCredential=` lines, so nothing in the image
//! needs patching to consume what is written here. If a mapping ever seems to
//! require patching a systemd unit, the mapping is wrong.

use std::io;
use std::path::{Path, PathBuf};

use crate::atomic;

/// Credential store for unencrypted credentials, relative to the sink root.
///
/// `/run` rather than `/etc`: the store is volatile on purpose. `instance-setup`
/// re-derives everything every boot (PLAN.md 5.3), so there is no stale-stamp
/// failure mode to manage.
const CREDSTORE: &str = "run/credstore";

/// systemd requires the credential store to be inaccessible to anyone but
/// root, and refuses to load from a directory that is not.
const CREDSTORE_DIR_MODE: u32 = 0o700;

/// Credentials are secrets often enough that systemd's own tooling writes them
/// read-only to root and nothing else.
const CREDENTIAL_MODE: u32 = 0o400;

pub struct Sink {
    credstore: PathBuf,
}

impl Sink {
    /// A sink rooted at `root`. `/` in production; a temp tree under test and
    /// a staging directory in offline mode.
    pub fn new(root: &Path) -> Sink {
        Sink {
            credstore: root.join(CREDSTORE),
        }
    }

    /// Where a credential named `name` lands. Exposed so tests can assert the
    /// path without reaching into the module's constants.
    pub fn credential_path(&self, name: &str) -> PathBuf {
        self.credstore.join(name)
    }

    /// Write one credential, atomically.
    ///
    /// Atomicity is load-bearing rather than tidy: the reader is a different
    /// process, ordered to start immediately after this one, and a torn user
    /// record deserializes to a silently partial identity rather than an
    /// error. See atomic.rs.
    pub fn write_credential(&self, name: &str, value: &[u8]) -> io::Result<PathBuf> {
        if !is_valid_credential_name(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("not a usable credential name: {name:?}"),
            ));
        }

        ensure_dir(&self.credstore, CREDSTORE_DIR_MODE)?;
        let path = self.credential_path(name);
        atomic::write(&path, value)?;
        set_mode(&path, CREDENTIAL_MODE)?;
        Ok(path)
    }
}

/// systemd credential names are filenames in a flat directory, and this one is
/// built partly from seed-supplied text (a user name becomes
/// `userdb.user.<name>`). A name that escapes the directory or is empty must be
/// rejected here rather than trusted upstream: the seed is unauthenticated
/// (PLAN.md 9), so this is the boundary that has to hold.
fn is_valid_credential_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\0')
        // systemd itself requires printable ASCII without whitespace.
        && name.chars().all(|c| c.is_ascii_graphic())
}

/// `mkdir -p` with an explicit mode on the final component. std's
/// `create_dir_all` applies the umask, which would leave the credential store
/// group- and world-readable on a default umask -- and systemd refuses to load
/// from it.
fn ensure_dir(dir: &Path, mode: u32) -> io::Result<()> {
    if !dir.is_dir() {
        std::fs::create_dir_all(dir)?;
    }
    set_mode(dir, mode)
}

fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Scratch {
            let dir = std::env::temp_dir().join(format!(
                "instance-setup-sink-{tag}-{}-{:?}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            std::fs::create_dir_all(&dir).expect("scratch");
            Scratch(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn mode_of(p: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).expect("stat").permissions().mode() & 0o7777
    }

    #[test]
    fn writes_under_the_root_it_was_given() {
        let s = Scratch::new("root");
        let sink = Sink::new(&s.0);
        let p = sink.write_credential("tmpfiles.extra", b"x").expect("write");
        assert_eq!(p, s.0.join("run/credstore/tmpfiles.extra"));
        assert_eq!(std::fs::read(&p).expect("read"), b"x");
    }

    /// systemd refuses to load credentials from a store anyone but root can
    /// read, so the umask must not get a say in either mode.
    #[test]
    fn store_and_credential_modes_are_explicit() {
        let s = Scratch::new("modes");
        let sink = Sink::new(&s.0);
        let p = sink.write_credential("userdb.user.alice", b"{}").expect("write");
        assert_eq!(mode_of(&p), CREDENTIAL_MODE);
        assert_eq!(mode_of(&s.0.join("run/credstore")), CREDSTORE_DIR_MODE);
    }

    #[test]
    fn rewriting_a_credential_replaces_it() {
        let s = Scratch::new("rewrite");
        let sink = Sink::new(&s.0);
        sink.write_credential("system.hostname", b"old").expect("first");
        let p = sink.write_credential("system.hostname", b"new").expect("second");
        assert_eq!(std::fs::read(&p).expect("read"), b"new");
        assert_eq!(mode_of(&p), CREDENTIAL_MODE);
    }

    /// The seed is unauthenticated and a user name reaches this function as
    /// part of `userdb.user.<name>`. A name that escapes the store is the one
    /// bug in this module that would matter.
    #[test]
    fn a_name_that_escapes_the_store_is_rejected() {
        let s = Scratch::new("escape");
        let sink = Sink::new(&s.0);
        for bad in [
            "../../etc/passwd",
            "userdb.user./../../x",
            "with/slash",
            "",
            ".",
            "..",
            "has space",
            "tab\there",
        ] {
            assert!(
                sink.write_credential(bad, b"x").is_err(),
                "should have rejected {bad:?}"
            );
        }
        // and nothing was created on the way to rejecting them
        assert!(!s.0.join("etc/passwd").exists());
    }

    #[test]
    fn a_name_with_a_nul_is_rejected() {
        let s = Scratch::new("nul");
        let sink = Sink::new(&s.0);
        assert!(sink.write_credential("userdb.user.a\0b", b"x").is_err());
    }

    #[test]
    fn the_store_is_created_on_demand() {
        let s = Scratch::new("mkdir");
        assert!(!s.0.join("run/credstore").exists());
        Sink::new(&s.0).write_credential("x.y", b"1").expect("write");
        assert!(s.0.join("run/credstore").is_dir());
    }
}

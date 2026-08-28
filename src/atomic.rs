//! Atomic file writes: stage into a same-directory temp, fsync it, rename over
//! the target, then fsync the parent. A reader sees either the old file or the
//! whole new one, never a torn one.
//!
//! Here the reader is another process, which is what makes this load-bearing
//! rather than merely tidy. `instance-setup` writes into `/run/credstore/`
//! while `systemd-userdb-load-credentials`, `systemd-firstboot` and
//! `systemd-tmpfiles` are ordered to run immediately after. A plain write lets
//! one of them observe a half-written user record: the failure mode is a
//! silently partial identity, not an error, which PLAN.md section 9 forbids
//! ("a parse error must never leave a half-applied user record").
//!
//! Taken from flagger's src/atomic.rs, which took it from boot-manager's.
//! `tempfile` gives none of these guarantees for free (`persist` does not
//! fsync), so this uses rustix directly. Keep the three in sync by hand.
//!
//! Transient names are process-unique (pid + nanos + counter), no RNG: the
//! target path -- not the temp name -- is the system of record, so the temp only
//! has to avoid colliding with concurrent runs and crash leftovers.

use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use rustix::fs::{Mode, OFlags};

/// Write `contents` to `path` atomically. `path`'s parent directory must already
/// exist (callers `mkdir -p` it first, as they did for the plain write).
pub fn write(path: &Path, contents: &[u8]) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "path has no parent directory")
    })?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;

    let tmp = parent.join(format!(".{}.tmp-{}", name.to_string_lossy(), uniq()));

    // Clear any stale temp a crashed prior run may have left under this name.
    let _ = std::fs::remove_file(&tmp);

    let staged = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(contents)?;
        f.sync_all()?; // durable bytes before the rename publishes them
        Ok(())
    })();

    let result = staged.and_then(|()| {
        std::fs::rename(&tmp, path)?;
        fsync_dir(parent) // persist the rename itself
    });

    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// fsync a directory so a rename into it survives a crash. std has no portable
/// dir-fsync, so open the dir read-only and fsync the fd via rustix.
fn fsync_dir(dir: &Path) -> io::Result<()> {
    let fd = rustix::fs::open(dir, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty())?;
    rustix::fs::fsync(&fd)?;
    Ok(())
}

/// Process-unique suffix for the staging name. No RNG (that is what pulled in
/// fastrand/getrandom via tempfile); the target path is content-keyed, so this
/// only guards against concurrent runs and crash leftovers.
pub(crate) fn uniq() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{}-{}", std::process::id(), nanos, n)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch directory that removes itself. The suite must not depend on
    /// `tempfile` when the crate deliberately does not.
    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Scratch {
            let dir = std::env::temp_dir().join(format!("instance-setup-test-{tag}-{}", uniq()));
            std::fs::create_dir_all(&dir).expect("create scratch");
            Scratch(dir)
        }
        fn path(&self, name: &str) -> std::path::PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn writes_contents() {
        let s = Scratch::new("write");
        let p = s.path("userdb.user.alice");
        write(&p, b"{}").expect("write");
        assert_eq!(std::fs::read(&p).expect("read"), b"{}");
    }

    #[test]
    fn overwrites_in_place() {
        let s = Scratch::new("overwrite");
        let p = s.path("cred");
        write(&p, b"old").expect("first");
        write(&p, b"new").expect("second");
        assert_eq!(std::fs::read(&p).expect("read"), b"new");
    }

    /// The staging file must not survive a successful write; a leftover dotfile
    /// in /run/credstore would be offered to consumers as a credential named
    /// `.userdb.user.alice.tmp-...`.
    #[test]
    fn leaves_no_temp_behind() {
        let s = Scratch::new("notemp");
        write(&s.path("cred"), b"x").expect("write");
        let names: Vec<_> = std::fs::read_dir(&s.0)
            .expect("readdir")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("cred")]);
    }

    #[test]
    fn missing_parent_directory_is_an_error() {
        let s = Scratch::new("noparent");
        assert!(write(&s.path("nope/cred"), b"x").is_err());
    }

    #[test]
    fn a_path_with_no_file_name_is_an_error() {
        assert!(write(Path::new("/"), b"x").is_err());
    }

    #[test]
    fn uniq_does_not_repeat() {
        assert_ne!(uniq(), uniq());
    }
}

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
//! fsync), so this uses rustix directly. Unlike those copies, this one takes
//! the file's mode, because it writes password hashes.
//!
//! Transient names are process-unique (pid + nanos + counter), no RNG: the
//! target path -- not the temp name -- is the system of record, so the temp only
//! has to avoid colliding with concurrent runs and crash leftovers.

use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use rustix::fs::{Mode, OFlags};

/// Write `contents` to `path` atomically, at exactly `mode`. `path`'s parent
/// directory must already exist (callers `mkdir -p` it first).
///
/// The mode is set on the staging fd before the first byte, so a password
/// hash is never readable at the umask's mode, not even for the window a
/// chmod after the rename would leave.
pub fn write(path: &Path, contents: &[u8], mode: u32) -> io::Result<()> {
    write_inner(path, contents, mode).map_err(at(path))
}

fn write_inner(path: &Path, contents: &[u8], mode: u32) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "path has no parent directory")
    })?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;

    let tmp = parent.join(format!(".{}.tmp-{}", name.to_string_lossy(), uniq()));

    // create_new is O_EXCL, which also refuses a planted symlink.
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&tmp)?;
    let staged = (|| {
        f.set_permissions(std::fs::Permissions::from_mode(mode))?;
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

pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).map_err(at(path))
}

/// Prefix an error with the path it happened on. One run writes several
/// files, and on a locked-root instance the console line is all there is.
pub fn at(path: &Path) -> impl FnOnce(io::Error) -> io::Error + use<> {
    let path = path.display().to_string();
    move |e| io::Error::new(e.kind(), format!("{path}: {e}"))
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
    use crate::testutil::Scratch;

    #[test]
    fn writes_contents() {
        let s = Scratch::new("write");
        let p = s.path("userdb.user.alice");
        write(&p, b"{}", 0o644).expect("write");
        assert_eq!(std::fs::read(&p).expect("read"), b"{}");
    }

    #[test]
    fn overwrites_in_place() {
        let s = Scratch::new("overwrite");
        let p = s.path("cred");
        write(&p, b"old", 0o644).expect("first");
        write(&p, b"new", 0o644).expect("second");
        assert_eq!(std::fs::read(&p).expect("read"), b"new");
    }

    /// The staging file must not survive a successful write; a leftover dotfile
    /// in /run/credstore would be offered to consumers as a credential named
    /// `.userdb.user.alice.tmp-...`.
    #[test]
    fn leaves_no_temp_behind() {
        let s = Scratch::new("notemp");
        write(&s.path("cred"), b"x", 0o644).expect("write");
        let names: Vec<_> = std::fs::read_dir(&s.0)
            .expect("readdir")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("cred")]);
    }

    #[test]
    fn missing_parent_directory_is_an_error_naming_the_path() {
        let s = Scratch::new("noparent");
        let p = s.path("nope/cred");
        let e = write(&p, b"x", 0o644).expect_err("no parent");
        assert!(
            e.to_string().starts_with(&format!("{}: ", p.display())),
            "{e}"
        );
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_path_with_no_file_name_is_an_error() {
        assert!(write(Path::new("/"), b"x", 0o644).is_err());
    }

    fn mode_of(p: &Path) -> u32 {
        std::fs::metadata(p).expect("stat").permissions().mode() & 0o7777
    }

    /// umask 0 would leave a File::create at 0666; 077 would narrow 0644.
    #[test]
    fn the_mode_is_exact_whatever_the_umask() {
        let s = Scratch::new("mode");
        for (umask, mode) in [(0o000, 0o600), (0o077, 0o644), (0o022, 0o400)] {
            let old = rustix::process::umask(rustix::fs::Mode::from_raw_mode(umask));
            let p = s.path(&format!("f{umask:o}"));
            let r = write(&p, b"x", mode);
            rustix::process::umask(old);
            r.expect("write");
            assert_eq!(mode_of(&p), mode, "umask {umask:o}");
        }
    }

    #[test]
    fn uniq_does_not_repeat() {
        assert_ne!(uniq(), uniq());
    }
}

//! Mounting the seed, and unmounting it on every path out.
//!
//! This is the only module that needs privilege, which is why it is this thin:
//! everything interesting about the datasource layer is a function of a
//! directory tree, and lives in `datasource.rs` where it can be tested without
//! root.
//!
//! The seed is attacker-supplied by definition -- anything that can attach a
//! block device controls it (PLAN.md 9) -- so it is mounted with every
//! restriction that applies: `nodev,nosuid,noexec,ro`.
//!
//! `ucd` mounted with `MS_NODEV|MS_NOEXEC|MS_RDONLY` (`src/lib.c:409`) and no
//! `MS_NOSUID`. That looks like an oversight rather than a decision, and it is
//! not carried over: a setuid binary on a hostile vfat image is exactly the
//! thing `nosuid` exists to stop.

use std::io;
use std::path::{Path, PathBuf};

use rustix::mount::{MountFlags, UnmountFlags, mount, unmount};

/// Filesystems a seed may be formatted with.
///
/// Rather than linking libblkid as `ucd` did, ask the kernel: attempt each type
/// and take the first that mounts. The kernel's own detection is authoritative
/// and this needs no dependency to reach it.
const FILESYSTEMS: [&str; 2] = ["iso9660", "vfat"];

/// ISO 9660 stamps `CD001` into the primary volume descriptor, which lives at
/// the start of logical sector 16 of a 2048-byte-sector medium.
const ISO9660_MAGIC: &[u8; 5] = b"CD001";
const ISO9660_MAGIC_OFFSET: u64 = 16 * 2048 + 1;

/// Order the mount attempts so the likely type comes first.
///
/// Every attempt is still made, so a wrong guess costs nothing but an extra
/// syscall -- this is not detection, it is ordering. It exists because a failed
/// iso9660 mount makes the kernel log "ISOFS: Unable to identify CD-ROM
/// format" at every boot with a vfat seed, and the unit puts that on the
/// console, which on a locked-root instance is the operator's only window. A
/// spurious error there costs more than this function does.
fn attempt_order(device: &Path) -> [&'static str; 2] {
    let [iso, fat] = FILESYSTEMS;
    if looks_like_iso9660(device) {
        [iso, fat]
    } else {
        [fat, iso]
    }
}

fn looks_like_iso9660(device: &Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(device) else {
        return false;
    };
    if f.seek(SeekFrom::Start(ISO9660_MAGIC_OFFSET)).is_err() {
        return false;
    }
    let mut buf = [0u8; 5];
    f.read_exact(&mut buf).is_ok() && &buf == ISO9660_MAGIC
}

/// A mounted seed that unmounts itself.
///
/// Held by value for as long as the documents are being read. `Drop` is what
/// makes "unmount on every error path" true without every caller remembering.
/// With panic = "abort" in release, a panic does not unwind and does not
/// unmount.
#[derive(Debug)]
pub struct Mounted {
    target: PathBuf,
    /// Cleared by `unmount()` so `Drop` does not try twice.
    mounted: bool,
}

impl Mounted {
    /// Mount `device` read-only at `target`, trying each supported filesystem.
    ///
    /// `target` is created if absent. On failure every attempt's error is
    /// reported: "not a seed" and "the iso9660 driver is missing from the
    /// kernel" are very different problems, and PLAN.md 5.2 warns the second
    /// one otherwise presents as a silent no-seed boot.
    pub fn new(device: &Path, target: &Path) -> io::Result<Mounted> {
        std::fs::create_dir_all(target).map_err(crate::atomic::at(target))?;

        let flags =
            MountFlags::RDONLY | MountFlags::NODEV | MountFlags::NOSUID | MountFlags::NOEXEC;

        let mut failures = Vec::new();
        for fs in attempt_order(device) {
            match mount(device, target, fs, flags, None) {
                Ok(()) => {
                    return Ok(Mounted {
                        target: target.to_path_buf(),
                        mounted: true,
                    });
                }
                Err(e) => failures.push(format!("{fs}: {e}")),
            }
        }

        Err(io::Error::other(format!(
            "cannot mount {} as a seed ({})",
            device.display(),
            failures.join("; ")
        )))
    }

    pub fn path(&self) -> &Path {
        &self.target
    }

    /// Unmount now and report failure, rather than swallowing it in `Drop`.
    pub fn unmount(mut self) -> io::Result<()> {
        self.unmount_inner()
    }

    fn unmount_inner(&mut self) -> io::Result<()> {
        if !self.mounted {
            return Ok(());
        }
        self.mounted = false;
        unmount(&self.target, UnmountFlags::empty())?;
        Ok(())
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        if let Err(e) = self.unmount_inner() {
            // Nothing useful to do here, but leaving a seed mounted after the
            // run is a real leak: PLAN.md 9 requires that a seed found by label
            // is never left available once boot completes.
            eprintln!(
                "<4>instance-setup: failed to unmount {}: {e}",
                self.target.display()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mounting needs privilege; the useful assertions that do not are that a
    /// nonexistent device fails, and that it fails after having tried every
    /// filesystem rather than giving up on the first.
    #[test]
    fn a_missing_device_reports_every_filesystem_tried() {
        let target = std::env::temp_dir().join(format!("is-mount-test-{}", std::process::id()));
        let err = Mounted::new(Path::new("/nonexistent/seed.img"), &target)
            .expect_err("should not mount");
        let msg = err.to_string();
        for fs in FILESYSTEMS {
            assert!(msg.contains(fs), "{msg:?} should name {fs}");
        }
        let _ = std::fs::remove_dir_all(&target);
    }

    /// The ordering hint is only a hint, but it should be right on a real
    /// image. Built here by hand rather than with a tool, since only the
    /// magic's position matters.
    #[test]
    fn iso9660_magic_orders_the_attempts() {
        let dir = std::env::temp_dir().join(format!("is-order-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");

        let iso = dir.join("looks-like.iso");
        let mut bytes = vec![0u8; ISO9660_MAGIC_OFFSET as usize + 5];
        bytes[ISO9660_MAGIC_OFFSET as usize..].copy_from_slice(ISO9660_MAGIC);
        std::fs::write(&iso, &bytes).expect("write");
        assert!(looks_like_iso9660(&iso));
        assert_eq!(attempt_order(&iso), ["iso9660", "vfat"]);

        let other = dir.join("not-an-iso.img");
        std::fs::write(&other, vec![0u8; ISO9660_MAGIC_OFFSET as usize + 5]).expect("write");
        assert!(!looks_like_iso9660(&other));
        assert_eq!(attempt_order(&other), ["vfat", "iso9660"]);

        // Too short to hold the magic, and unreadable, must not panic.
        let tiny = dir.join("tiny.img");
        std::fs::write(&tiny, b"x").expect("write");
        assert!(!looks_like_iso9660(&tiny));
        assert!(!looks_like_iso9660(Path::new("/nonexistent")));

        // Whichever order, both filesystems are always attempted.
        for p in [&iso, &other] {
            let mut got = attempt_order(p).to_vec();
            got.sort_unstable();
            let mut want = FILESYSTEMS.to_vec();
            want.sort_unstable();
            assert_eq!(got, want);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_mount_point_is_created() {
        let target = std::env::temp_dir().join(format!("is-mount-mk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&target);
        let _ = Mounted::new(Path::new("/nonexistent/seed.img"), &target);
        assert!(target.is_dir());
        let _ = std::fs::remove_dir_all(&target);
    }
}

//! Finding the seed and locating the documents on it.
//!
//! Two datasources, distinguished by filesystem label, per PLAN.md 4.1:
//!
//! - `config-2` -- OpenStack. `openstack/latest/meta_data.json`, `user_data`.
//! - `cidata`   -- NoCloud. `meta-data`, `user-data`, `network-config`.
//!
//! Everything here is a function of a directory tree. Mounting is `mount.rs`'s
//! job and is the only part that needs root, so all of this is testable
//! unprivileged against a plain directory -- and `--openstack-config-drive`
//! pointing at an already-unpacked tree works for free, which is what makes the
//! image-build path in M6 the same code rather than a second one.

use std::io;
use std::path::{Path, PathBuf};

/// Where udev publishes filesystem labels. `ucd` linked libblkid to answer the
/// same question; the symlink tree needs no dependency and is what udev has
/// maintained since long before that code was archived.
const BY_LABEL: &str = "/dev/disk/by-label";

/// Present while udevd has events it has not finished processing; what
/// `udevadm settle` waits on.
const UDEV_QUEUE: &str = "/run/udev/queue";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// OpenStack config drive, label `config-2`.
    OpenStack,
    /// NoCloud, label `cidata`. What local libvirt tooling emits.
    NoCloud,
}

impl Layout {
    /// Every layout, in the order a search should try them.
    pub const ALL: [Layout; 2] = [Layout::OpenStack, Layout::NoCloud];

    pub const fn label(self) -> &'static str {
        match self {
            Layout::OpenStack => "config-2",
            Layout::NoCloud => "cidata",
        }
    }

    /// The document paths, relative to the root of the seed.
    const fn paths(self) -> DocumentPaths {
        match self {
            Layout::OpenStack => DocumentPaths {
                meta_data: "openstack/latest/meta_data.json",
                user_data: "openstack/latest/user_data",
                network_config: "openstack/latest/network_data.json",
            },
            Layout::NoCloud => DocumentPaths {
                meta_data: "meta-data",
                user_data: "user-data",
                network_config: "network-config",
            },
        }
    }
}

struct DocumentPaths {
    meta_data: &'static str,
    user_data: &'static str,
    network_config: &'static str,
}

/// The documents found on a seed. Every one is optional: a config drive
/// carrying only `user_data` is legitimate and common.
#[derive(Debug, PartialEq, Eq)]
pub struct Seed {
    pub layout: Layout,
    pub meta_data: Option<Vec<u8>>,
    pub user_data: Option<Vec<u8>>,
    pub network_config: Option<Vec<u8>>,
}

impl Seed {
    /// Read whichever documents `layout` defines and `root` actually has.
    ///
    /// Returns `Ok(None)` when the tree has none of them -- a labelled volume
    /// that turns out not to be a seed is not an error, it is a different
    /// disk.
    pub fn read(root: &Path, layout: Layout) -> io::Result<Option<Seed>> {
        let p = layout.paths();
        let seed = Seed {
            layout,
            meta_data: read_optional(&root.join(p.meta_data))?,
            user_data: read_optional(&root.join(p.user_data))?,
            network_config: read_optional(&root.join(p.network_config))?,
        };
        Ok(if seed.is_empty() { None } else { Some(seed) })
    }

    /// Try every layout against `root` and take the first that yields
    /// documents. Lets `--openstack-config-drive` accept either layout without
    /// the operator having to say which, and lets a seed be identified by its
    /// contents when it has no label to go on.
    pub fn detect(root: &Path) -> io::Result<Option<Seed>> {
        for layout in Layout::ALL {
            if let Some(seed) = Seed::read(root, layout)? {
                return Ok(Some(seed));
            }
        }
        Ok(None)
    }

    pub fn is_empty(&self) -> bool {
        self.meta_data.is_none() && self.user_data.is_none() && self.network_config.is_none()
    }

    /// One line per document, for `--dump` and for logging. Sizes only.
    ///
    /// Never the contents: hashed passwords and ssh keys pass through here and
    /// PLAN.md 9 says log key names, never values.
    pub fn summary(&self) -> String {
        let mut s = format!("layout: {}\n", self.layout.label());
        for (name, doc) in [
            ("meta-data", &self.meta_data),
            ("user-data", &self.user_data),
            ("network-config", &self.network_config),
        ] {
            match doc {
                Some(d) => s.push_str(&format!("{name}: {} bytes\n", d.len())),
                None => s.push_str(&format!("{name}: absent\n")),
            }
        }
        s
    }
}

/// The most any one seed document may be, so the medium does not choose how
/// much memory is allocated in sysinit. Real cloud-config is single-digit KB.
const DOCUMENT_MAX: u64 = 4 * 1024 * 1024;

/// Read a file that may legitimately not exist.
///
/// Only `NotFound` is absence. A permission error or an I/O error on a file
/// that *is* there must surface: silently treating it as absent would turn a
/// broken seed into a boot that looks clean and provisions nothing.
fn read_optional(path: &Path) -> io::Result<Option<Vec<u8>>> {
    use std::io::Read;

    use rustix::fs::{Mode, OFlags};

    // The seed controls the filesystem: a symlink would read a host file and
    // a FIFO would block the boot until the unit times out.
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let f = match rustix::fs::open(path, flags, Mode::empty()) {
        Ok(fd) => std::fs::File::from(fd),
        Err(e) if e == rustix::io::Errno::NOENT => return Ok(None),
        Err(e) => return Err(crate::fsutil::at(path)(e.into())),
    };
    let meta = f.metadata().map_err(crate::fsutil::at(path))?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: not a regular file", path.display()),
        ));
    }
    let size = meta.len();
    if size > DOCUMENT_MAX {
        return Err(io::Error::other(format!(
            "{}: {size} bytes exceeds the {DOCUMENT_MAX}-byte seed document limit",
            path.display()
        )));
    }
    // Read one byte past the cap rather than trusting the size just stat'd:
    // the file is on a filesystem the seed controls, and it can grow between
    // the two calls.
    let mut buf = Vec::with_capacity(size as usize);
    f.take(DOCUMENT_MAX + 1)
        .read_to_end(&mut buf)
        .map_err(crate::fsutil::at(path))?;
    if buf.len() as u64 > DOCUMENT_MAX {
        return Err(io::Error::other(format!(
            "{}: exceeds the {DOCUMENT_MAX}-byte seed document limit",
            path.display()
        )));
    }
    Ok(Some(buf))
}

/// The devices carrying `labels`, in the same order, from one scan.
/// Case-insensitive: mkisofs uppercases iso9660 volume ids, so an exact match
/// on `cidata` is a no-seed boot.
pub fn devices_for_labels(labels: &[&str]) -> Vec<Option<PathBuf>> {
    devices_for_labels_in(Path::new(BY_LABEL), labels)
}

/// Whether udev still has events to process, so that a label not linked yet
/// may still be. A device's link is only made once udev has probed it, and
/// on a slow boot medium every helper that probe runs is read from it.
pub fn udev_busy() -> bool {
    Path::new(UDEV_QUEUE).exists()
}

fn devices_for_labels_in(dir: &Path, labels: &[&str]) -> Vec<Option<PathBuf>> {
    let mut found = vec![None; labels.len()];
    let Ok(entries) = std::fs::read_dir(dir) else {
        return found;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        for (i, label) in labels.iter().enumerate() {
            if found[i].is_none() && name.eq_ignore_ascii_case(label) {
                found[i] = Some(entry.path());
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device_for_label_in(dir: &Path, label: &str) -> Option<PathBuf> {
        devices_for_labels_in(dir, &[label])
            .into_iter()
            .next()
            .flatten()
    }
    use crate::testutil::Scratch;

    /// The cap is on the seed's own documents, so the boundary is the part
    /// that matters: exactly the limit is a legitimate seed, one byte more is
    /// refused rather than allocated.
    #[test]
    fn a_document_at_the_cap_is_read_and_one_past_it_is_refused() {
        let s = Scratch::new("cap");
        s.write("meta-data", vec![b'x'; DOCUMENT_MAX as usize]);
        let read = read_optional(&s.0.join("meta-data")).expect("at the cap");
        assert_eq!(read.map(|v| v.len()), Some(DOCUMENT_MAX as usize));
        assert_eq!(DOCUMENT_MAX, 4 << 20);

        s.write("user-data", vec![b'x'; DOCUMENT_MAX as usize + 1]);
        let err = read_optional(&s.0.join("user-data")).expect_err("over the cap");
        assert!(err.to_string().contains("seed document limit"), "{err}");
    }

    /// Absence is not an error: a config drive carrying only user-data is
    /// legitimate and common.
    #[test]
    fn a_missing_document_is_absence_not_an_error() {
        let s = Scratch::new("absent");
        assert!(read_optional(&s.0.join("nothing")).expect("ok").is_none());
    }

    /// One scan answers both labels, and the caller's order is preserved
    /// rather than readdir's.
    #[test]
    fn labels_are_answered_positionally_from_one_scan() {
        let s = Scratch::new("labels");
        s.write("cidata", b"");
        let found = devices_for_labels_in(&s.0, &["config-2", "cidata"]);
        assert_eq!(found.len(), 2);
        assert!(found[0].is_none(), "config-2 is not present");
        assert_eq!(found[1].as_deref(), Some(s.0.join("cidata").as_path()));
    }

    #[test]
    fn labels_are_the_documented_ones() {
        assert_eq!(Layout::OpenStack.label(), "config-2");
        assert_eq!(Layout::NoCloud.label(), "cidata");
    }

    #[test]
    fn reads_an_openstack_layout() {
        let s = Scratch::new("os");
        s.write("openstack/latest/meta_data.json", br#"{"uuid":"abc"}"#);
        s.write("openstack/latest/user_data", b"#cloud-config\n");
        let seed = Seed::detect(&s.0).expect("read").expect("some");
        assert_eq!(seed.layout, Layout::OpenStack);
        assert_eq!(seed.meta_data.as_deref(), Some(&br#"{"uuid":"abc"}"#[..]));
        assert_eq!(seed.user_data.as_deref(), Some(&b"#cloud-config\n"[..]));
        assert!(seed.network_config.is_none());
    }

    #[test]
    fn reads_a_nocloud_layout() {
        let s = Scratch::new("nc");
        s.write("meta-data", b"instance-id: i-1\n");
        s.write("user-data", b"#cloud-config\n");
        s.write("network-config", b"version: 2\n");
        let seed = Seed::detect(&s.0).expect("read").expect("some");
        assert_eq!(seed.layout, Layout::NoCloud);
        assert_eq!(seed.meta_data.as_deref(), Some(&b"instance-id: i-1\n"[..]));
        assert_eq!(seed.network_config.as_deref(), Some(&b"version: 2\n"[..]));
    }

    /// A config drive carrying only user-data is legitimate and common.
    #[test]
    fn user_data_alone_is_a_seed() {
        let s = Scratch::new("udonly");
        s.write("user-data", b"#!/bin/sh\necho hi\n");
        let seed = Seed::detect(&s.0).expect("read").expect("some");
        assert_eq!(seed.layout, Layout::NoCloud);
        assert!(seed.meta_data.is_none());
    }

    #[test]
    fn a_tree_with_no_documents_is_not_a_seed() {
        let s = Scratch::new("empty");
        s.write("unrelated.txt", b"x");
        assert_eq!(Seed::detect(&s.0).expect("read"), None);
    }

    #[test]
    fn a_missing_root_is_not_a_seed() {
        assert_eq!(
            Seed::detect(Path::new("/nonexistent/seed")).expect("read"),
            None
        );
    }

    /// Asking for one layout must not pick up the other's documents.
    #[test]
    fn read_does_not_cross_layouts() {
        let s = Scratch::new("cross");
        s.write("meta-data", b"instance-id: i-1\n");
        assert_eq!(Seed::read(&s.0, Layout::OpenStack).expect("read"), None);
        assert!(Seed::read(&s.0, Layout::NoCloud).expect("read").is_some());
    }

    /// A file that exists but cannot be read is a broken seed, not an absent
    /// one -- treating it as absent would turn it into a clean-looking boot
    /// that provisioned nothing.
    ///
    /// Skipped when mode 0000 does not actually deny us, which is the case
    /// under root and under some CI filesystems. Asking the filesystem is more
    /// honest than asking for the uid.
    #[test]
    fn an_unreadable_document_is_an_error_not_an_absence() {
        use std::os::unix::fs::PermissionsExt;
        let s = Scratch::new("perm");
        s.write("user-data", b"secret");
        let doc = s.0.join("user-data");
        std::fs::set_permissions(&doc, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        if std::fs::read(&doc).is_ok() {
            eprintln!("skip: mode 0000 is not enforced here");
            return;
        }
        assert!(Seed::detect(&s.0).is_err());
    }

    #[test]
    fn a_symlinked_or_fifo_document_is_refused_promptly() {
        let s = Scratch::new("special");
        s.write("host-secret", b"root:x:0:0\n");
        std::os::unix::fs::symlink(s.path("host-secret"), s.path("user-data")).expect("symlink");
        let e = Seed::detect(&s.0).expect_err("symlink");
        assert!(e.to_string().contains("user-data"), "{e}");

        let f = Scratch::new("fifo");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            f.path("user-data"),
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .expect("mkfifo");
        let start = std::time::Instant::now();
        let e = Seed::detect(&f.0).expect_err("fifo");
        assert!(e.to_string().contains("not a regular file"), "{e}");
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn summary_reports_sizes_and_never_contents() {
        let s = Scratch::new("summary");
        s.write("user-data", b"hunter2-should-not-appear");
        let seed = Seed::detect(&s.0).expect("read").expect("some");
        let out = seed.summary();
        assert!(out.contains("user-data: 25 bytes"), "{out}");
        assert!(out.contains("meta-data: absent"), "{out}");
        assert!(!out.contains("hunter2"), "summary leaked contents: {out}");
    }

    #[test]
    fn label_lookup_is_case_insensitive() {
        let s = Scratch::new("label");
        std::fs::write(s.0.join("CONFIG-2"), b"").expect("write");
        assert_eq!(
            device_for_label_in(&s.0, "config-2"),
            Some(s.0.join("CONFIG-2"))
        );
        assert_eq!(device_for_label_in(&s.0, "cidata"), None);
    }

    #[test]
    fn label_lookup_without_the_directory_is_none() {
        assert_eq!(
            device_for_label_in(Path::new("/nonexistent"), "config-2"),
            None
        );
    }
}

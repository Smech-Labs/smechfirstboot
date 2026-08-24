//! uid and gid allocation.
//!
//! `userdbctl load-credentials` refuses a record with no `uid` (and a group
//! record with no `gid`) -- "JSON user record missing uid field", and the whole
//! run fails, taking every other record with it. systemd does not allocate for
//! static records, so this does. See docs/DESIGN.md 8.2.
//!
//! cloud-config has no required `uid`, so most seeds will not carry one. The
//! policy is the least surprising one available:
//!
//! - an explicit `uid`/`gid` in the seed always wins;
//! - otherwise allocate upward from 1000, in the order users appear in the
//!   seed, skipping anything `/etc/passwd` or `/etc/group` already uses.
//!
//! That is what `useradd` does, and it makes the assignment a function of the
//! seed plus the image -- so the same seed on the same image produces the same
//! uid on every boot, which matters because `/home` outlives `/run` and file
//! ownership is by number.

use std::collections::BTreeSet;
use std::path::Path;

/// Where allocation starts. Below this is the system range, which belongs to
/// the image's own accounts.
const FIRST_UID: u32 = 1000;

/// Where it stops. systemd treats 65535 and 4294967295 as invalid, and the
/// range above 60000 is conventionally reserved for dynamic and mapped users.
const LAST_UID: u32 = 60000;

pub struct Allocator {
    taken: BTreeSet<u32>,
    next: u32,
}

impl Allocator {
    /// Read the ids already in use under `root`.
    ///
    /// A missing or unreadable `/etc/passwd` yields an empty set rather than an
    /// error: it means an image with no accounts of its own, which is exactly
    /// the locked-root posture this exists to serve, and refusing to provision
    /// over it would be backwards.
    pub fn new(root: &Path) -> Allocator {
        let mut taken = BTreeSet::new();
        for (file, field) in [("etc/passwd", 2), ("etc/group", 2)] {
            let Ok(text) = std::fs::read_to_string(root.join(file)) else {
                continue;
            };
            for line in text.lines() {
                if let Some(id) = line.split(':').nth(field).and_then(|s| s.parse().ok()) {
                    taken.insert(id);
                }
            }
        }
        Allocator {
            taken,
            next: FIRST_UID,
        }
    }

    /// Reserve `id` so nothing else is handed it. Used for seed-supplied ids.
    pub fn reserve(&mut self, id: u32) {
        self.taken.insert(id);
    }

    /// Whether `id` is already spoken for, by the image or by an earlier
    /// reservation. A seed naming one is honoured and warned about rather than
    /// refused; see `map.rs`.
    pub fn is_taken(&self, id: u32) -> bool {
        self.taken.contains(&id)
    }

    /// The next free id, or `None` if the range is exhausted.
    pub fn allocate(&mut self) -> Option<u32> {
        while self.next <= LAST_UID {
            let id = self.next;
            self.next += 1;
            if self.taken.insert(id) {
                return Some(id);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Scratch {
            let dir = std::env::temp_dir().join(format!(
                "instance-setup-ids-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            std::fs::create_dir_all(dir.join("etc")).expect("scratch");
            Scratch(dir)
        }
        fn passwd(&self, body: &str) {
            std::fs::write(self.0.join("etc/passwd"), body).expect("write");
        }
        fn group(&self, body: &str) {
            std::fs::write(self.0.join("etc/group"), body).expect("write");
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn allocation_starts_at_1000_on_an_image_with_no_accounts() {
        let s = Scratch::new("empty");
        let mut a = Allocator::new(&s.0);
        assert_eq!(a.allocate(), Some(1000));
        assert_eq!(a.allocate(), Some(1001));
    }

    #[test]
    fn ids_already_in_use_are_skipped() {
        let s = Scratch::new("taken");
        s.passwd("root:x:0:0::/root:/bin/sh\nbuild:x:1000:1000::/home/build:/bin/sh\n");
        s.group("wheel:x:998:\nbuild:x:1001:\n");
        let mut a = Allocator::new(&s.0);
        // 1000 is taken by the passwd entry, 1001 by the group entry.
        assert_eq!(a.allocate(), Some(1002));
    }

    #[test]
    fn a_reserved_id_is_never_handed_out() {
        let s = Scratch::new("reserve");
        let mut a = Allocator::new(&s.0);
        a.reserve(1000);
        a.reserve(1002);
        assert_eq!(a.allocate(), Some(1001));
        assert_eq!(a.allocate(), Some(1003));
    }

    /// The same seed on the same image must produce the same ids on every
    /// boot: /home outlives /run and ownership is by number.
    #[test]
    fn allocation_is_deterministic() {
        let s = Scratch::new("determ");
        s.passwd("build:x:1000:1000::/home/build:/bin/sh\n");
        let run = || {
            let mut a = Allocator::new(&s.0);
            (a.allocate(), a.allocate(), a.allocate())
        };
        assert_eq!(run(), run());
    }

    #[test]
    fn a_missing_passwd_file_is_not_an_error() {
        let s = Scratch::new("nopasswd");
        assert_eq!(Allocator::new(&s.0).allocate(), Some(1000));
    }

    /// A malformed line must not poison the set or panic.
    #[test]
    fn malformed_passwd_lines_are_ignored() {
        let s = Scratch::new("malformed");
        s.passwd("garbage\n::\nx:y:notanumber:z\nok:x:1000:1000::/:/bin/sh\n\n");
        let mut a = Allocator::new(&s.0);
        assert_eq!(a.allocate(), Some(1001));
    }

    #[test]
    fn exhausting_the_range_returns_none_rather_than_wrapping() {
        let s = Scratch::new("exhaust");
        let mut a = Allocator::new(&s.0);
        a.next = LAST_UID;
        assert_eq!(a.allocate(), Some(LAST_UID));
        assert_eq!(a.allocate(), None);
    }
}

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
//! - otherwise an account the target already defines keeps its own id, so a
//!   second run over the same seed produces the records the first one did;
//! - otherwise allocate upward from 1000, in the order users appear in the
//!   seed, skipping anything `/etc/passwd`, `/etc/group` or an `/etc/userdb`
//!   drop-in already uses.
//!
//! That is what `useradd` does, and it makes the assignment a function of the
//! seed plus the image -- so the same seed on the same image produces the same
//! uid on every boot, which matters because `/home` outlives `/run` and file
//! ownership is by number.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Where allocation starts. Below this is the system range, which belongs to
/// the image's own accounts.
const FIRST_UID: u32 = 1000;

/// Where it stops. systemd treats 65535 and 4294967295 as invalid, and the
/// range above 60000 is conventionally reserved for dynamic and mapped users.
const LAST_UID: u32 = 60000;

pub struct Allocator {
    taken: BTreeSet<u32>,
    users: BTreeMap<String, u32>,
    groups: BTreeMap<String, u32>,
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
        let mut a = Allocator {
            taken: BTreeSet::new(),
            users: BTreeMap::new(),
            groups: BTreeMap::new(),
            next: FIRST_UID,
        };
        for (file, users) in [("etc/passwd", true), ("etc/group", false)] {
            for (name, id) in colon_db(&root.join(file)).unwrap_or_default() {
                a.record(users, &name, id);
            }
        }
        a.read_userdb(&root.join("etc/userdb"));
        a
    }

    /// Records `userdbctl load-credentials` persisted on an earlier boot, or
    /// that offline mode baked. Missing them would hand their uid to someone
    /// else, and load-credentials refuses a record whose uid is taken.
    fn read_userdb(&mut self, dir: &Path) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let (users, name_key, id_key) = match path.extension().and_then(|e| e.to_str()) {
                Some("user") => (true, "userName", "uid"),
                Some("group") => (false, "groupName", "gid"),
                _ => continue,
            };
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
                continue;
            };
            let id = |key: &str| v[key].as_u64().and_then(|n| u32::try_from(n).ok());
            if let (Some(name), Some(n)) = (v[name_key].as_str(), id(id_key)) {
                self.record(users, name, n);
            }
            if let Some(gid) = id("gid").filter(|_| users) {
                self.taken.insert(gid);
            }
        }
    }

    fn record(&mut self, user: bool, name: &str, id: u32) {
        self.taken.insert(id);
        if !name.is_empty() {
            let map = if user {
                &mut self.users
            } else {
                &mut self.groups
            };
            map.entry(name.to_string()).or_insert(id);
        }
    }

    /// The uid the target already gives an account of this name.
    pub fn existing_user(&self, name: &str) -> Option<u32> {
        self.users.get(name).copied()
    }

    /// The gid the target already gives a group of this name.
    pub fn existing_group(&self, name: &str) -> Option<u32> {
        self.groups.get(name).copied()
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

/// Name and id from each line of a passwd- or group-shaped file. A missing
/// file or a malformed line contributes nothing. Decoded per line, so one
/// Latin-1 GECOS byte does not make every account on the image invisible.
pub fn colon_db(path: &Path) -> std::io::Result<Vec<(String, u32)>> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    Ok(bytes
        .split(|&b| b == b'\n')
        .filter_map(|line| {
            let line = String::from_utf8_lossy(line);
            let mut fields = line.split(':');
            let name = fields.next()?;
            let id = fields.nth(1)?.parse().ok()?;
            Some((name.to_string(), id))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Scratch;

    #[test]
    fn a_non_utf8_line_does_not_hide_the_rest_of_the_file() {
        let s = Scratch::new("latin1");
        s.write(
            "etc/passwd",
            b"root:x:0:0::/root:/bin/sh\nop:x:1000:1000:Ren\xe9:/home/op:/bin/sh\n",
        );
        let got = colon_db(&s.path("etc/passwd")).expect("read");
        assert_eq!(got, [("root".into(), 0), ("op".into(), 1000)]);
        assert_eq!(Allocator::new(&s.0).existing_user("op"), Some(1000));
        assert!(colon_db(&s.path("etc/nope")).expect("missing").is_empty());
        assert!(colon_db(&s.path("etc")).is_err());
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
        s.write("etc/passwd", "root:x:0:0::/root:/bin/sh\nbuild:x:1000:1000::/home/build:/bin/sh\n");
        s.write("etc/group", "wheel:x:998:\nbuild:x:1001:\n");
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
        s.write("etc/passwd", "build:x:1000:1000::/home/build:/bin/sh\n");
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
        s.write("etc/passwd", "garbage\n::\nx:y:notanumber:z\nok:x:1000:1000::/:/bin/sh\n\n");
        let mut a = Allocator::new(&s.0);
        assert_eq!(a.allocate(), Some(1001));
    }

    /// An earlier boot's load-credentials, or an offline bake, left records in
    /// /etc/userdb. Their ids are taken, and their names keep them.
    #[test]
    fn userdb_drop_ins_are_counted_and_keep_their_ids() {
        let s = Scratch::new("userdb");
        s.write(
            "etc/userdb/sofar.user",
            br#"{"userName":"sofar","uid":1000,"gid":1000}"#,
        );
        s.write(
            "etc/userdb/devs.group",
            br#"{"groupName":"devs","gid":1001}"#,
        );
        s.write("etc/userdb/sofar:wheel.membership", b"{}\n");
        s.write("etc/userdb/broken.user", b"not json");
        let mut a = Allocator::new(&s.0);
        assert_eq!(a.existing_user("sofar"), Some(1000));
        assert_eq!(a.existing_group("devs"), Some(1001));
        assert_eq!(a.existing_user("devs"), None);
        assert_eq!(a.allocate(), Some(1002));
    }

    #[test]
    fn passwd_and_group_names_are_recorded() {
        let s = Scratch::new("names");
        s.write("etc/passwd", "build:x:1000:1000::/home/build:/bin/sh\n");
        s.write("etc/group", "wheel:x:10:\n");
        let a = Allocator::new(&s.0);
        assert_eq!(a.existing_user("build"), Some(1000));
        assert_eq!(a.existing_group("wheel"), Some(10));
        assert_eq!(a.existing_group("build"), None);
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

//! The offline sink: bake a seed into a target root that is not booted.
//!
//! The live sink writes credentials into `/run/credstore`, which is a tmpfs on
//! the installed system and gone by its first boot. So offline mode writes the
//! persistent end state instead -- the files `userdbctl load-credentials`,
//! `systemd-tmpfiles` and the hostname oneshot would have left behind after a
//! first boot with the seed attached. See docs/DESIGN.md section 11.
//!
//! Everything is planned and checked before the first byte is written, so a
//! refused seed leaves the root as it found it.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Value};

use crate::atomic;
use crate::fsutil;
use crate::ids;
use crate::map::Output;

/// Where `userdbctl load-credentials` persists what it loads.
const USERDB: &str = "etc/userdb";

/// Written last, once everything else landed. The live unit reads it to skip
/// waiting for a seed device that a baked root is not expected to carry.
pub const BAKED_MARKER: &str = "etc/instance-setup/baked";

/// The first release whose bake marks every file it writes as its own.
const MARKS_ITS_FILES: (u32, u32, u32) = (0, 4, 9);

/// Whether `file`, under `root`, was written by the bake rather than a later
/// boot. Bakes before 0.4.9 wrote the live header; the marker is written
/// last, so their files are no newer than it, and anything a boot wrote is.
/// A later bake marks its own files, so a live-marked one is a boot's
/// whatever its mtime: a boot clock behind the build host's would otherwise
/// pass every file it wrote off as baked, and never revoke it.
pub fn predates_bake(root: &Path, file: &Path) -> bool {
    let marker = root.join(BAKED_MARKER);
    if baked_by(&marker).is_some_and(|v| v >= MARKS_ITS_FILES) {
        return false;
    }
    let mtime = |p: &Path| std::fs::symlink_metadata(p).and_then(|m| m.modified()).ok();
    match (mtime(&marker), mtime(file)) {
        (Some(baked), Some(written)) => written <= baked,
        _ => false,
    }
}

/// The release a bake marker names (`instance-setup X.Y.Z`), if it names one.
fn baked_by(marker: &Path) -> Option<(u32, u32, u32)> {
    use std::io::Read;
    let mut body = Vec::new();
    std::fs::File::open(marker).ok()?.take(256).read_to_end(&mut body).ok()?;
    let line = std::str::from_utf8(&body).ok()?.lines().next()?;
    let mut parts = line.strip_prefix("instance-setup ")?.trim().split('.').map(|p| p.parse().ok());
    Some((parts.next()??, parts.next()??, parts.next()??))
}

type Chown<'a> = &'a dyn Fn(&Path, u32, u32) -> io::Result<()>;

fn lchown(path: &Path, uid: u32, gid: u32) -> io::Result<()> {
    std::os::unix::fs::lchown(path, Some(uid), Some(gid))
}

pub struct Baker<'a> {
    root: PathBuf,
    chown: Chown<'a>,
    real_chown: bool,
}

struct Record {
    name: String,
    id: u32,
    user: bool,
    public: Value,
    privileged: Option<Value>,
    member_of: Vec<String>,
    members: Vec<String>,
    home: Option<(PathBuf, u32, u32, PathBuf)>,
}

enum Step {
    Record(Record),
    File {
        path: PathBuf,
        mode: u32,
        uid: u32,
        gid: u32,
        content: String,
    },
}

impl Baker<'static> {
    pub fn new(root: &Path) -> Baker<'static> {
        Baker {
            root: root.to_path_buf(),
            chown: &lchown,
            real_chown: true,
        }
    }
}

impl<'a> Baker<'a> {
    #[cfg(test)]
    fn with_chown(root: &Path, chown: Chown<'a>) -> Baker<'a> {
        Baker {
            root: root.to_path_buf(),
            chown,
            real_chown: false,
        }
    }

    /// Bake every output, or nothing. Returns the paths written, for logging.
    pub fn apply(&self, outputs: &[Output]) -> io::Result<Vec<PathBuf>> {
        let steps = self.plan(outputs)?;
        if self.real_chown {
            can_own(&steps)?;
        }
        let mut written = Vec::new();
        for step in &steps {
            match step {
                Step::Record(r) => self.write_record(r, &mut written)?,
                Step::File {
                    path,
                    mode,
                    uid,
                    gid,
                    content,
                } => {
                    self.write_file(path, *mode, content.as_bytes())?;
                    self.own(path, *uid, *gid)?;
                    written.push(path.clone());
                }
            }
        }
        let marker = self.root.join(BAKED_MARKER);
        let body = format!("instance-setup {}\n", env!("CARGO_PKG_VERSION"));
        self.write_file(&marker, 0o644, body.as_bytes())?;
        written.push(marker);
        Ok(written)
    }

    fn plan(&self, outputs: &[Output]) -> io::Result<Vec<Step>> {
        let passwd: BTreeMap<String, u32> = ids::colon_db(&self.root.join("etc/passwd"))?
            .into_iter()
            .collect();
        let group: BTreeMap<String, u32> = ids::colon_db(&self.root.join("etc/group"))?
            .into_iter()
            .collect();
        let existing = ids::Allocator::new(&self.root);
        // Written without under_root below; a dummy leaf so the directories
        // themselves are checked.
        self.check_under_root(&self.root.join(USERDB).join("x"))?;
        self.check_under_root(&self.root.join(BAKED_MARKER))?;

        let mut records = Vec::new();
        for out in outputs {
            match out {
                Output::Credential { name, value } => records.push(self.record(name, value)?),
                Output::File { .. } => {}
                Output::Tmpfiles(_) => return Err(refuse("a tmpfiles.extra line")),
                Output::Command(argv) => {
                    return Err(refuse(&format!(
                        "a command for the first boot ({})",
                        argv.first().map(String::as_str).unwrap_or("?")
                    )));
                }
            }
        }

        let mut users: BTreeMap<String, u32> = BTreeMap::new();
        let mut groups: BTreeMap<String, u32> = BTreeMap::new();
        let mut steps = Vec::new();
        for r in &records {
            if r.user {
                if passwd.contains_key(&r.name) {
                    return Err(invalid(format!(
                        "user {}: already defined in etc/passwd, so its record would not be used",
                        r.name
                    )));
                }
                users.insert(r.name.clone(), r.id);
            } else {
                if let Some(&gid) = group.get(&r.name).filter(|&&gid| gid != r.id) {
                    return Err(invalid(format!(
                        "group {}: etc/group already gives it gid {gid}, not {}",
                        r.name, r.id
                    )));
                }
                groups.insert(r.name.clone(), r.id);
            }
        }

        let sysusers = sysusers_groups(&self.root);
        for r in &records {
            for g in &r.member_of {
                let known = groups.contains_key(g)
                    || existing.existing_group(g).is_some()
                    || sysusers.contains(g);
                if !known {
                    return Err(invalid(format!(
                        "user {}: group {g} is not defined on the target",
                        r.name
                    )));
                }
            }
        }

        for r in records {
            if !r.user && group.contains_key(&r.name) {
                continue;
            }
            steps.push(Step::Record(r));
        }

        for out in outputs {
            let Output::File {
                path,
                mode,
                user,
                group: grp,
                content,
            } = out
            else {
                continue;
            };
            let target = self.under_root(path)?;
            let uid = match user.as_str() {
                "root" => Some(0),
                u => users.get(u).copied().or_else(|| existing.existing_user(u)),
            }
            .ok_or_else(|| invalid(format!("{path}: owner {user} is not defined on the target")))?;
            let gid = match grp.as_str() {
                "root" => Some(0),
                g => groups
                    .get(g)
                    .copied()
                    .or_else(|| existing.existing_group(g)),
            }
            .ok_or_else(|| invalid(format!("{path}: group {grp} is not defined on the target")))?;
            steps.push(Step::File {
                path: target,
                mode: *mode,
                uid,
                gid,
                content: content.clone(),
            });
        }
        Ok(steps)
    }

    /// Split a credential the way `userdbctl load-credentials` does: the
    /// record minus its `privileged` section, and that section on its own.
    fn record(&self, credential: &str, value: &str) -> io::Result<Record> {
        let (user, name) = if let Some(n) = credential.strip_prefix("userdb.user.") {
            (true, n)
        } else if let Some(n) = credential.strip_prefix("userdb.group.") {
            (false, n)
        } else {
            return Err(refuse(&format!("credential {credential}")));
        };
        if name.is_empty() || name.contains('/') || name.starts_with('.') {
            return Err(invalid(format!("{credential}: not a usable name")));
        }

        let mut public: Map<String, Value> =
            serde_json::from_str(value).map_err(|e| invalid(format!("{credential}: {e}")))?;
        let (name_key, id_key) = if user {
            ("userName", "uid")
        } else {
            ("groupName", "gid")
        };
        if public.get(name_key).and_then(Value::as_str) != Some(name) {
            return Err(invalid(format!("{credential}: {name_key} does not match")));
        }
        let id = |k: &str| {
            public
                .get(k)
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
        };
        let Some(id_val) = id(id_key) else {
            return Err(invalid(format!("{credential}: no {id_key}")));
        };
        let gid = if user { id("gid") } else { Some(id_val) };
        let Some(gid) = gid else {
            return Err(invalid(format!("{credential}: no gid")));
        };

        let list = |k: &str| -> Vec<String> {
            public
                .get(k)
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default()
        };
        let member_of = if user { list("memberOf") } else { Vec::new() };
        let members = if user { Vec::new() } else { list("members") };

        // load-credentials creates the home of a regular user only, at
        // homeDirectory or /home/<name>, from skeletonDirectory or /etc/skel.
        let regular = public.get("disposition").and_then(Value::as_str) == Some("regular");
        let home = (user && regular).then(|| {
            let dir = public
                .get("homeDirectory")
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or_else(|| format!("/home/{name}"));
            let skel = public
                .get("skeletonDirectory")
                .and_then(Value::as_str)
                .unwrap_or("/etc/skel")
                .to_string();
            (dir, skel)
        });
        let home = match home {
            Some((dir, skel)) => {
                let skel = self.under_root(&skel)?;
                // copy_skel's read_dir follows a symlinked skel itself.
                self.refuse_symlink(&skel)?;
                Some((self.under_root(&dir)?, id_val, gid, skel))
            }
            None => None,
        };

        let privileged = public
            .remove("privileged")
            .filter(|v| v.as_object().is_some_and(|o| !o.is_empty()))
            .map(|v| {
                let mut m = Map::new();
                m.insert("privileged".into(), v);
                Value::Object(m)
            });

        Ok(Record {
            name: name.to_string(),
            id: id_val,
            user,
            public: Value::Object(public),
            privileged,
            member_of,
            members,
            home,
        })
    }

    fn write_record(&self, r: &Record, written: &mut Vec<PathBuf>) -> io::Result<()> {
        let dir = self.root.join(USERDB);
        mkdir_p(&dir)?;
        let kind = if r.user { "user" } else { "group" };

        let file = format!("{}.{kind}", r.name);
        self.write_file(&dir.join(&file), 0o644, compact(&r.public).as_bytes())?;
        replace_symlink(&file, &dir.join(format!("{}.{kind}", r.id)))?;
        written.push(dir.join(&file));

        if let Some(p) = &r.privileged {
            let file = format!("{}.{kind}-privileged", r.name);
            self.write_file(&dir.join(&file), 0o600, compact(p).as_bytes())?;
            replace_symlink(&file, &dir.join(format!("{}.{kind}-privileged", r.id)))?;
            written.push(dir.join(&file));
        }

        let pairs: Vec<(&str, &str)> = if r.user {
            r.member_of
                .iter()
                .map(|g| (r.name.as_str(), g.as_str()))
                .collect()
        } else {
            r.members
                .iter()
                .map(|u| (u.as_str(), r.name.as_str()))
                .collect()
        };
        for (u, g) in pairs {
            let path = dir.join(format!("{u}:{g}.membership"));
            self.write_file(&path, 0o644, b"{}\n")?;
            written.push(path);
        }

        if let Some((home, uid, gid, skel)) = &r.home {
            if std::fs::symlink_metadata(home).is_err() {
                if let Some(parent) = home.parent() {
                    mkdir_p(parent)?;
                }
                std::fs::create_dir(home).map_err(fsutil::at(home))?;
                fsutil::set_mode(home, 0o700)?;
                self.own(home, *uid, *gid)?;
                self.copy_skel(skel, home, *uid, *gid)?;
                written.push(home.clone());
            }
        }
        Ok(())
    }

    /// `copy_tree(skel, home, uid, gid, COPY_MERGE)`, as load-credentials
    /// does it: modes kept, everything owned by the new account.
    fn copy_skel(&self, from: &Path, to: &Path, uid: u32, gid: u32) -> io::Result<()> {
        let entries = match std::fs::read_dir(from) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(fsutil::at(from)(e)),
        };
        for entry in entries {
            let entry = entry.map_err(fsutil::at(from))?;
            let src = entry.path();
            let dst = to.join(entry.file_name());
            let meta = std::fs::symlink_metadata(&src).map_err(fsutil::at(&src))?;
            let ft = meta.file_type();
            if ft.is_symlink() {
                let target = std::fs::read_link(&src).map_err(fsutil::at(&src))?;
                std::os::unix::fs::symlink(target, &dst).map_err(fsutil::at(&dst))?;
            } else if ft.is_dir() {
                std::fs::create_dir(&dst).map_err(fsutil::at(&dst))?;
                self.copy_skel(&src, &dst, uid, gid)?;
                std::fs::set_permissions(&dst, meta.permissions()).map_err(fsutil::at(&dst))?;
            } else if ft.is_file() {
                std::fs::copy(&src, &dst).map_err(fsutil::at(&dst))?;
            } else {
                continue;
            }
            self.own(&dst, uid, gid)?;
        }
        Ok(())
    }

    fn own(&self, path: &Path, uid: u32, gid: u32) -> io::Result<()> {
        (self.chown)(path, uid, gid)
            .map_err(|e| io::Error::new(e.kind(), format!("chown {}: {e}", path.display())))
    }

    fn write_file(&self, path: &Path, mode: u32, body: &[u8]) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            mkdir_p(parent)?;
        }
        atomic::write(path, body, mode)
    }

    /// `path` as seen from inside the root. Absolute, no `..`, and no
    /// existing component a symlink: an absolute link in the target resolves
    /// against the host, which is exactly what offline mode must never touch.
    fn under_root(&self, path: &str) -> io::Result<PathBuf> {
        let p = Path::new(path);
        let normal = p.is_absolute()
            && p.components()
                .all(|c| matches!(c, Component::RootDir | Component::Normal(_)));
        if !normal {
            return Err(invalid(format!("{path}: not a plain absolute path")));
        }
        let full = self.root.join(p.strip_prefix("/").unwrap_or(p));
        self.check_under_root(&full)?;
        Ok(full)
    }

    fn check_under_root(&self, full: &Path) -> io::Result<()> {
        let mut at = full.parent();
        while let Some(dir) = at {
            if dir == self.root || !dir.starts_with(&self.root) {
                break;
            }
            self.refuse_symlink(dir)?;
            at = dir.parent();
        }
        Ok(())
    }

    fn refuse_symlink(&self, path: &Path) -> io::Result<()> {
        if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(invalid(format!(
                "{}: is a symlink in the target, refusing to follow it",
                path.display()
            )));
        }
        Ok(())
    }
}

/// Refuse before writing anything when an owner cannot be set, rather than
/// half-way through: the usual cause is running without root.
fn can_own(steps: &[Step]) -> io::Result<()> {
    let euid = rustix::process::geteuid().as_raw();
    if euid == 0 {
        return Ok(());
    }
    let me = (euid, rustix::process::getegid().as_raw());
    let foreign = steps.iter().find_map(|s| {
        let (path, ids) = match s {
            Step::Record(r) => r.home.as_ref().map(|h| (&h.0, (h.1, h.2)))?,
            Step::File { path, uid, gid, .. } => (path, (*uid, *gid)),
        };
        (ids != me).then_some(path)
    });
    match foreign {
        Some(path) => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{}: setting its owner needs root", path.display()),
        )),
        None => Ok(()),
    }
}

/// Groups `systemd-sysusers` will create on the target's first boot. A
/// membership naming one takes effect once it exists, so it is not an error
/// that `/etc/group` does not carry it yet.
fn sysusers_groups(root: &Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for dir in ["usr/lib/sysusers.d", "etc/sysusers.d"] {
        let Ok(entries) = std::fs::read_dir(root.join(dir)) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(text) = std::fs::read_to_string(entry.path()) else {
                continue;
            };
            for line in text.lines() {
                let mut f = line.split_whitespace();
                if let (Some("g" | "u" | "u!"), Some(name)) = (f.next(), f.next()) {
                    out.insert(name.to_string());
                }
            }
        }
    }
    out
}

/// As `sd_json_variant_format(.., SD_JSON_FORMAT_NEWLINE)`: one line, then a
/// newline. Byte for byte what load-credentials writes, key order aside.
fn compact(v: &Value) -> String {
    let mut s = v.to_string();
    s.push('\n');
    s
}

fn replace_symlink(target: &str, link: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(link) {
        Ok(_) => std::fs::remove_file(link).map_err(fsutil::at(link))?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(fsutil::at(link)(e)),
    }
    std::os::unix::fs::symlink(target, link).map_err(fsutil::at(link))
}

/// `mkdir -p`, new directories 0755 whatever the umask, existing ones left
/// as the target has them.
fn mkdir_p(dir: &Path) -> io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    if let Some(parent) = dir.parent() {
        mkdir_p(parent)?;
    }
    match std::fs::create_dir(dir) {
        Ok(()) => fsutil::set_mode(dir, 0o755),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => Ok(()),
        Err(e) => Err(fsutil::at(dir)(e)),
    }
}

fn invalid(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

fn refuse(what: &str) -> io::Error {
    invalid(format!("{what} has no persistent form, cannot bake it"))
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::interpret::cloud_config::CloudConfig;
    use crate::map::{self, Target};
    use crate::testutil::Scratch;

    const LIVE_INSTALL_SEED: &str = "#cloud-config
hostname: box
users:
  - name: sofar
    shell: /bin/bash
    passwd: '$y$j9T$salt$hash'
    lock_passwd: false
    sudo: ALL=(ALL) ALL
    groups:
      - wheel
      - video
      - audio
      - input
";

    /// A composed root as compose-disk leaves it: system groups in
    /// /etc/group, a skeleton, and no accounts of its own.
    fn target() -> Scratch {
        let s = Scratch::new("offline");
        s.write("etc/passwd", "root:x:0:0::/root:/bin/bash\n");
        s.write("etc/group", "root:x:0:\nwheel:x:10:\nvideo:x:39:\naudio:x:63:\ninput:x:104:\n");
        s.write("etc/skel/.bashrc", b"# skel\n");
        s.write("etc/skel/.config/app.conf", b"x\n");
        std::fs::create_dir_all(s.path("home")).expect("home");
        s
    }

    fn mapped(seed: &str, root: &Path) -> map::Mapped {
        map::map(
            &CloudConfig::parse(seed).expect("parse"),
            root,
            Target::Offline,
        )
    }

    type Owners = RefCell<Vec<(PathBuf, u32, u32)>>;

    fn bake(root: &Path, outputs: &[Output], owners: &Owners) -> io::Result<Vec<PathBuf>> {
        let record = |p: &Path, u: u32, g: u32| {
            owners.borrow_mut().push((p.to_path_buf(), u, g));
            Ok(())
        };
        Baker::with_chown(root, &record).apply(outputs)
    }

    fn read(p: PathBuf) -> String {
        std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
    }

    fn json(p: PathBuf) -> Value {
        serde_json::from_str(&read(p)).expect("json")
    }

    fn mode(p: PathBuf) -> u32 {
        std::fs::symlink_metadata(p)
            .expect("stat")
            .permissions()
            .mode()
            & 0o7777
    }

    fn link(p: PathBuf) -> String {
        std::fs::read_link(p)
            .expect("symlink")
            .display()
            .to_string()
    }

    /// The seed live-install writes, baked in full: the files are what
    /// load-credentials, tmpfiles and the hostname oneshot leave behind
    /// after a first boot with that seed attached.
    #[test]
    fn the_live_install_seed_bakes_fully() {
        let s = target();
        let m = mapped(LIVE_INSTALL_SEED, s.dir());
        assert!(m.warnings.is_empty(), "{:?}", m.warnings);
        let owners = Owners::default();
        bake(s.dir(), &m.outputs, &owners).expect("bake");

        let db = |f: &str| s.path(&format!("etc/userdb/{f}"));
        let user = json(db("sofar.user"));
        assert_eq!(user["userName"], "sofar");
        assert_eq!(user["uid"], 1000);
        assert_eq!(user["gid"], 1000);
        assert_eq!(user["shell"], "/bin/bash");
        assert_eq!(user["disposition"], "regular");
        assert_eq!(
            user["memberOf"],
            serde_json::json!(["wheel", "video", "audio", "input"])
        );
        assert!(user.get("privileged").is_none(), "{user}");
        assert!(!read(db("sofar.user")).contains("$y$"));
        assert_eq!(mode(db("sofar.user")), 0o644);
        assert_eq!(link(db("1000.user")), "sofar.user");

        let privileged = json(db("sofar.user-privileged"));
        assert_eq!(
            privileged["privileged"]["hashedPassword"],
            serde_json::json!(["$y$j9T$salt$hash"])
        );
        assert_eq!(mode(db("sofar.user-privileged")), 0o600);
        assert_eq!(link(db("1000.user-privileged")), "sofar.user-privileged");

        let group = json(db("sofar.group"));
        assert_eq!(group["groupName"], "sofar");
        assert_eq!(group["gid"], 1000);
        assert_eq!(link(db("1000.group")), "sofar.group");

        for g in ["wheel", "video", "audio", "input"] {
            let p = db(&format!("sofar:{g}.membership"));
            assert_eq!(read(p.clone()), "{}\n");
            assert_eq!(mode(p), 0o644);
        }

        assert_eq!(read(s.path("etc/hostname")), "box\n");
        assert_eq!(mode(s.path("etc/hostname")), 0o644);
        let sudoers = s.path("etc/sudoers.d/50-instance-setup-sofar");
        assert!(read(sudoers.clone()).contains("sofar ALL=(ALL) ALL\n"));
        assert_eq!(mode(sudoers.clone()), 0o440);

        let home = s.path("home/sofar");
        assert_eq!(mode(home.clone()), 0o700);
        assert_eq!(read(home.join(".bashrc")), "# skel\n");
        assert_eq!(read(home.join(".config/app.conf")), "x\n");

        let owners = owners.into_inner();
        let owner = |p: &Path| owners.iter().find(|o| o.0 == p).map(|o| (o.1, o.2));
        assert_eq!(owner(&home), Some((1000, 1000)));
        assert_eq!(owner(&home.join(".bashrc")), Some((1000, 1000)));
        assert_eq!(owner(&home.join(".config")), Some((1000, 1000)));
        assert_eq!(owner(&home.join(".config/app.conf")), Some((1000, 1000)));
        assert_eq!(owner(&sudoers), Some((0, 0)));

        assert!(s.path(BAKED_MARKER).is_file());
        assert!(!s.path("run").exists(), "nothing belongs in /run offline");
    }

    /// A second bake over the same root is not an error and changes nothing:
    /// the account keeps its ids and the symlinks are replaced, not doubled.
    #[test]
    fn baking_twice_is_idempotent() {
        let s = target();
        let owners = Owners::default();
        bake(
            s.dir(),
            &mapped(LIVE_INSTALL_SEED, s.dir()).outputs,
            &owners,
        )
        .expect("first");
        s.write("home/sofar/.bashrc", b"# mine\n");
        let m = mapped(LIVE_INSTALL_SEED, s.dir());
        assert!(m.warnings.is_empty(), "{:?}", m.warnings);
        bake(s.dir(), &m.outputs, &owners).expect("second");
        assert_eq!(json(s.path("etc/userdb/sofar.user"))["uid"], 1000);
        assert_eq!(link(s.path("etc/userdb/1000.user")), "sofar.user");
        assert_eq!(read(s.path("home/sofar/.bashrc")), "# mine\n");
    }

    /// Anything with no persistent form is a warning from the mapping layer,
    /// and offline mode treats every warning as a refusal.
    #[test]
    fn what_cannot_be_baked_is_reported() {
        let s = target();
        for seed in [
            "runcmd:\n  - [ls]\n",
            "packages: [vim]\n",
            "users:\n  - name: op\n    no_create_home: true\n",
            "users:\n  - default\n",
            "apt_sources: []\n",
        ] {
            assert!(!mapped(seed, s.dir()).warnings.is_empty(), "{seed}");
        }
    }

    #[test]
    fn a_group_the_target_does_not_define_is_refused_and_nothing_is_written() {
        let s = target();
        let m = mapped(
            "users:\n  - name: op\n    groups: [wheel, nosuch]\n",
            s.dir(),
        );
        let err = bake(s.dir(), &m.outputs, &Owners::default()).expect_err("refused");
        assert!(err.to_string().contains("nosuch"), "{err}");
        assert!(!s.path("etc/userdb").exists());
        assert!(!s.path(BAKED_MARKER).exists());
    }

    /// systemd-sysusers creates these on the first boot, before any login,
    /// so a membership naming one resolves by the time it is needed.
    #[test]
    fn a_group_sysusers_will_create_is_accepted() {
        let s = target();
        s.write("usr/lib/sysusers.d/x.conf", b"g render - -\nu svc - -\n");
        let m = mapped("users:\n  - name: op\n    groups: [render, svc]\n", s.dir());
        bake(s.dir(), &m.outputs, &Owners::default()).expect("bake");
        assert!(s.path("etc/userdb/op:render.membership").is_file());
    }

    /// nss-files answers first, so a userdb record for an account the image
    /// already has would never be read -- and its password with it.
    #[test]
    fn an_account_already_in_etc_passwd_is_refused() {
        let s = target();
        s.write("etc/passwd", "root:x:0:0::/root:/bin/sh\nop:x:1000:1000::/home/op:/bin/sh\n");
        let m = mapped("users:\n  - name: op\n", s.dir());
        assert!(bake(s.dir(), &m.outputs, &Owners::default()).is_err());
    }

    #[test]
    fn a_group_etc_group_numbers_differently_is_refused() {
        let s = target();
        let m = mapped("users:\n  - name: op\n", s.dir());
        s.write("etc/group", "op:x:1500:\n");
        assert!(bake(s.dir(), &m.outputs, &Owners::default()).is_err());
    }

    /// An absolute symlink in the target resolves against the host.
    #[test]
    fn a_symlinked_directory_in_the_target_is_not_followed() {
        let s = target();
        let host = Scratch::new("host");
        std::os::unix::fs::symlink(host.dir(), s.path("etc/sudoers.d")).expect("symlink");
        let m = mapped("users:\n  - name: op\n    sudo: ALL=(ALL) ALL\n", s.dir());
        assert!(bake(s.dir(), &m.outputs, &Owners::default()).is_err());
        assert!(
            std::fs::read_dir(host.dir())
                .expect("read")
                .next()
                .is_none()
        );
    }

    /// glibc NSS takes the first entry of a name; so does the owner lookup.
    #[test]
    fn a_duplicate_passwd_name_resolves_to_its_first_entry() {
        let s = target();
        s.write("etc/passwd", 
            "root:x:0:0::/root:/bin/bash\nsvc:x:900:900::/:/bin/sh\nsvc:x:901:901::/:/bin/sh\n",
        );
        s.write("etc/group", "root:x:0:\nsvc:x:900:\nsvc:x:901:\n");
        let m = mapped(
            "write_files:\n  - path: /etc/svc.conf\n    content: x\n    owner: svc:svc\n",
            s.dir(),
        );
        let owners = Owners::default();
        bake(s.dir(), &m.outputs, &owners).expect("bake");
        assert!(
            owners
                .borrow()
                .contains(&(s.path("etc/svc.conf"), 900, 900))
        );
    }

    /// With the whole file discarded, the "already defined in etc/passwd"
    /// refusal was skipped.
    #[test]
    fn an_account_in_a_non_utf8_passwd_is_still_refused() {
        let s = target();
        s.write(
            "etc/passwd",
            b"root:x:0:0::/root:/bin/bash\nop:x:1000:1000:Ren\xe9:/home/op:/bin/sh\n",
        );
        let m = mapped("users:\n  - name: op\n", s.dir());
        let err = bake(s.dir(), &m.outputs, &Owners::default()).expect_err("refused");
        assert!(err.to_string().contains("already defined"), "{err}");
    }

    fn assert_empty(dir: &Path) {
        let left: Vec<_> = std::fs::read_dir(dir).expect("read").collect();
        assert!(left.is_empty(), "{left:?}");
    }

    /// read_dir follows a symlinked skel on the HOST, and every file behind
    /// it was copied into the new home, owned by the new account.
    #[test]
    fn a_symlinked_skel_is_not_copied_from_the_host() {
        let s = target();
        let host = Scratch::new("host-skel");
        host.write("id_ed25519", b"secret\n");
        std::fs::remove_dir_all(s.path("etc/skel")).expect("rm skel");
        std::os::unix::fs::symlink(host.dir(), s.path("etc/skel")).expect("symlink");
        let m = mapped("users:\n  - name: op\n", s.dir());
        let err = bake(s.dir(), &m.outputs, &Owners::default()).expect_err("refused");
        assert!(err.to_string().contains("etc/skel"), "{err}");
        assert!(!s.path("home/op").exists());
        assert!(!s.path("etc/userdb").exists());
    }

    /// etc/userdb and etc/instance-setup went straight to mkdir_p and the
    /// atomic write, which follow a link onto the host's /etc/userdb.
    #[test]
    fn a_symlinked_userdb_or_marker_dir_is_not_followed() {
        for dir in ["etc/userdb", "etc/instance-setup"] {
            let s = target();
            let host = Scratch::new("host-userdb");
            std::os::unix::fs::symlink(host.dir(), s.path(dir)).expect("symlink");
            let m = mapped("users:\n  - name: op\n    groups: [wheel]\n", s.dir());
            assert!(
                bake(s.dir(), &m.outputs, &Owners::default()).is_err(),
                "{dir}"
            );
            assert_empty(host.dir());
            assert!(!s.path("home/op").exists(), "{dir}");
        }
    }

    #[test]
    fn a_home_outside_the_root_is_refused() {
        let s = target();
        let m = mapped(
            "users:\n  - name: op\n    homedir: /home/../../x\n",
            s.dir(),
        );
        assert!(bake(s.dir(), &m.outputs, &Owners::default()).is_err());
    }

    /// load-credentials makes a home for a regular account only.
    #[test]
    fn a_system_account_gets_no_home() {
        let s = target();
        let m = mapped("users:\n  - name: svc\n    system: true\n", s.dir());
        bake(s.dir(), &m.outputs, &Owners::default()).expect("bake");
        assert!(s.path("etc/userdb/svc.user").is_file());
        assert!(!s.path("home/svc").exists());
    }

    /// A seed group gets its records and its members' memberships.
    #[test]
    fn seed_groups_and_their_members_are_baked() {
        let s = target();
        let m = mapped(
            "groups:\n  - devs: [op]\nusers:\n  - name: op\n    groups: [devs]\n",
            s.dir(),
        );
        bake(s.dir(), &m.outputs, &Owners::default()).expect("bake");
        let gid = json(s.path("etc/userdb/devs.group"))["gid"].clone();
        assert_eq!(
            link(s.path(&format!("etc/userdb/{gid}.group"))),
            "devs.group"
        );
        assert!(s.path("etc/userdb/op:devs.membership").is_file());
    }

    /// write_files owners resolve against the target and the accounts baked
    /// in the same run, never the host.
    #[test]
    fn write_files_owners_resolve_against_the_target() {
        let s = target();
        let m = mapped(
            "users:\n  - name: op\nwrite_files:\n  - path: /etc/op.conf\n    content: hi\n    owner: op:wheel\n    permissions: '0600'\n",
            s.dir(),
        );
        let owners = Owners::default();
        bake(s.dir(), &m.outputs, &owners).expect("bake");
        let conf = s.path("etc/op.conf");
        assert_eq!(read(conf.clone()), "hi");
        assert_eq!(mode(conf.clone()), 0o600);
        assert!(
            owners
                .borrow()
                .iter()
                .any(|o| o.0 == conf && o.1 == 1000 && o.2 == 10)
        );

        let m = mapped(
            "write_files:\n  - path: /etc/x\n    content: hi\n    owner: ghost\n",
            s.dir(),
        );
        assert!(bake(s.dir(), &m.outputs, &Owners::default()).is_err());
    }

    #[test]
    fn live_only_outputs_are_refused() {
        let s = target();
        for out in [
            Output::Command(vec!["/bin/true".into()]),
            Output::Tmpfiles("f /x - - - - x\n".into()),
            Output::Credential {
                name: "system.hostname".into(),
                value: "x".into(),
            },
        ] {
            assert!(bake(s.dir(), &[out], &Owners::default()).is_err());
        }
        assert!(!s.path(BAKED_MARKER).exists());
    }

    /// An etc/group entry stands in for the seed's group record only; the
    /// user of that name still gets its own.
    #[test]
    fn a_group_already_in_etc_group_still_bakes_its_user() {
        let s = target();
        let m = mapped("users:\n  - name: op\n", s.dir());
        let gid = json_credential(&m, "userdb.group.op")["gid"].clone();
        s.write("etc/group", format!("root:x:0:\nop:x:{gid}:\n"));
        bake(s.dir(), &m.outputs, &Owners::default()).expect("bake");
        assert!(s.path("etc/userdb/op.user").is_file());
        assert!(!s.path("etc/userdb/op.group").exists());
    }

    fn json_credential(m: &map::Mapped, name: &str) -> Value {
        m.outputs
            .iter()
            .find_map(|o| match o {
                Output::Credential { name: n, value } if n == name => {
                    serde_json::from_str(value).ok()
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("no {name}"))
    }

    #[test]
    fn a_record_name_that_is_not_a_filename_is_refused() {
        let s = target();
        for name in ["", "a/b", ".hidden"] {
            let out = Output::Credential {
                name: format!("userdb.user.{name}"),
                value: "{}".into(),
            };
            let err = bake(s.dir(), &[out], &Owners::default()).expect_err(name);
            assert!(err.to_string().contains("not a usable name"), "{err}");
        }
    }

    /// Only a missing skel is an empty one.
    #[test]
    fn a_skel_that_is_not_a_directory_is_an_error() {
        let s = target();
        std::fs::remove_dir_all(s.path("etc/skel")).expect("rm skel");
        s.write("etc/skel", b"not a dir\n");
        let m = mapped("users:\n  - name: op\n", s.dir());
        let err = bake(s.dir(), &m.outputs, &Owners::default()).expect_err("refused");
        assert!(err.to_string().contains("etc/skel"), "{err}");
    }

    /// Symlinks above the root are the host's business, not the target's.
    #[test]
    fn a_root_reached_through_a_symlink_bakes() {
        let s = target();
        let host = Scratch::new("via-link");
        let via = host.path("root");
        std::os::unix::fs::symlink(s.dir(), &via).expect("symlink");
        let m = mapped("users:\n  - name: op\n", &via);
        bake(&via, &m.outputs, &Owners::default()).expect("bake");
        assert!(s.path("etc/userdb/op.user").is_file());
    }

    #[test]
    fn mkdir_p_over_a_file_is_an_error() {
        let s = Scratch::new("mkdir-file");
        s.write("a/b", b"x");
        assert!(mkdir_p(&s.path("a/b")).is_err());
        assert!(mkdir_p(&s.path("a/b/c")).is_err());
        mkdir_p(&s.path("a/c/d")).expect("mkdir");
        assert!(s.path("a/c/d").is_dir());
    }

    /// The real chown, as the process's own ids so it needs no privilege.
    #[test]
    fn the_default_baker_chowns_for_real() {
        let s = target();
        let (uid, gid) = (
            rustix::process::getuid().as_raw(),
            rustix::process::getgid().as_raw(),
        );
        let m = mapped(
            &format!("users:\n  - name: op\n    uid: {uid}\n    gid: {gid}\n"),
            s.dir(),
        );
        Baker::new(s.dir()).apply(&m.outputs).expect("bake");
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(s.path("home/op/.bashrc")).expect("stat");
        assert_eq!((meta.uid(), meta.gid()), (uid, gid));
    }
}

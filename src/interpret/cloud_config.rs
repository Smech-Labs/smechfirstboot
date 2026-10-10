//! cloud-config YAML into an internal document, hand-mapped.
//!
//! Hand-mapped rather than derived, per docs/DESIGN.md section 2. The keyword
//! set is small, fixed, and explicitly not meant to grow (PLAN.md 4.5), and
//! doing it by hand makes "warn on unknown key and continue" a precise thing
//! this module decides rather than a serde attribute nobody reads.
//!
//! Everything here is total: no input, however malformed, produces a panic or
//! a partial document. The seed is unauthenticated and this runs as root
//! (PLAN.md 9), so a key of the wrong shape is a warning and a skip, never an
//! abort and never a half-applied record.

use yaml_rust2::parser::{Event, EventReceiver, Parser};
use yaml_rust2::yaml::Hash;
use yaml_rust2::{Yaml, YamlLoader};

/// A parsed cloud-config document.
///
/// Absent is not the same as empty for `hostname`, which is why it is an
/// `Option`; for the lists it is, so they are plain `Vec`s.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CloudConfig {
    pub users: Vec<User>,
    pub groups: Vec<Group>,
    /// Top-level `ssh_authorized_keys`, which apply to the first user.
    pub ssh_authorized_keys: Vec<String>,
    pub hostname: Option<String>,
    pub repos: Vec<Repo>,
    pub write_files: Vec<WriteFile>,
    /// Every key skipped, and why. Reported by the caller; never fatal.
    pub warnings: Vec<String>,
}

/// One `write_files` entry: a file the seed wants on disk.
///
/// The keyword exists because some configuration has no record type and no
/// keyword of its own. Pointing gdm at an autologin account is the case that
/// drove this -- gdm reads exactly `/etc/gdm/custom.conf`, has no drop-in
/// directory, and nothing else in cloud-config can express it.
#[derive(Debug, PartialEq, Eq)]
pub struct WriteFile {
    /// Absolute path. Relative paths and `..` are refused rather than
    /// resolved: this content comes from a seed, and a seed is not entitled
    /// to name a file outside the tree it was pointed at.
    pub path: String,
    pub content: String,
    /// Octal, as written. Defaults to cloud-init's `0644`.
    pub permissions: String,
    pub owner: String,
}

impl WriteFile {
    /// `owner` as the two tmpfiles fields it becomes. A bare name means the
    /// group of the same name, which is cloud-init's reading of it.
    pub fn owner_parts(&self) -> (&str, &str) {
        match self.owner.split_once(':') {
            Some((u, g)) => (u, g),
            None => (self.owner.as_str(), self.owner.as_str()),
        }
    }
}

impl Default for WriteFile {
    fn default() -> Self {
        WriteFile {
            path: String::new(),
            content: String::new(),
            permissions: "0644".into(),
            owner: "root:root".into(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct User {
    pub name: String,
    /// Explicit ids from the seed. Absent for most seeds; `ids.rs` allocates.
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    /// `gecos` in cloud-config, `realName` in a systemd user record.
    pub gecos: Option<String>,
    pub homedir: Option<String>,
    pub shell: Option<String>,
    pub primary_group: Option<String>,
    /// Supplementary groups. cloud-config allows a comma-separated string or
    /// a list; both land here as a list.
    pub groups: Vec<String>,
    /// A password *hash*, never a plaintext password.
    pub passwd: Option<String>,
    /// `lock-passwd: true` means the account has no usable password. The
    /// default, per PLAN.md 2.2, is locked.
    pub lock_passwd: bool,
    pub ssh_authorized_keys: Vec<String>,
    /// Raw sudoers lines. The account name is prepended by the mapping layer,
    /// as `ucd` did (`docs/cloud-config.5.md:185`).
    pub sudo: Vec<String>,
    pub system: bool,
    /// Keys accepted without effect, as the seed spelled them. Live mode
    /// ignores them; offline mode refuses a seed that carries any.
    pub ignored: Vec<String>,
}

impl Default for User {
    fn default() -> Self {
        User {
            name: String::new(),
            uid: None,
            gid: None,
            gecos: None,
            homedir: None,
            shell: None,
            primary_group: None,
            groups: Vec::new(),
            passwd: None,
            // PLAN.md 2.2: a seeded account is locked unless the seed supplies
            // a hash. Written out rather than derived, so `User::default()`
            // cannot hand a later caller an unlocked account.
            lock_passwd: true,
            ssh_authorized_keys: Vec::new(),
            sudo: Vec::new(),
            system: false,
            ignored: Vec::new(),
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Group {
    pub name: String,
    pub members: Vec<String>,
}

/// One `pkg` repository, with `pkg-repos.d(5)`'s key names, except that
/// `tuf_root` is the anchor's content rather than a path: the file does not
/// exist on the target yet, so `repos.rs` decides where it lands.
#[derive(Debug, PartialEq, Eq)]
pub struct Repo {
    pub name: String,
    pub url: Option<String>,
    pub path: Option<String>,
    /// The trust anchor's content, not its path. Required with `url`.
    pub tuf_root: Option<String>,
    pub priority: i64,
    pub enabled: bool,
    pub consumes: Vec<String>,
    /// pkg-repos.d(5)'s record of the product line; written through.
    pub stream: Option<String>,
}

impl Default for Repo {
    fn default() -> Self {
        Repo {
            name: String::new(),
            url: None,
            path: None,
            tuf_root: None,
            // pkg-repos.d(5): priority defaults to 0, enabled to true. Match
            // the man page's defaults rather than inventing our own, so a
            // drop-in this writes and one `pkg repo add` writes agree.
            priority: 0,
            enabled: true,
            consumes: Vec::new(),
            stream: None,
        }
    }
}

/// Keys this milestone implements. Anything else is warned about and skipped.
///
/// Listed rather than inferred so that adding a keyword is a visible edit here
/// and in `map.rs`, which is the point of PLAN.md 4.5.
const KNOWN_KEYS: &[&str] = &[
    // M3, implemented
    "users",
    "groups",
    "ssh_authorized_keys",
    "hostname",
    "fqdn",
    // M4, implemented
    "repos",
    "write_files",
    // Later milestones. Recognised so an operator's seed does not produce a
    // warning for something that is coming, but not yet acted on.
    "envar",
    "service",
    "runcmd",
    "fbootcmd",
    "packages",
    "package_upgrade",
    "wait-for-network",
];

impl CloudConfig {
    /// Parse `input` as cloud-config.
    ///
    /// A document that is not a YAML mapping is an error: that is a malformed
    /// seed rather than an empty one, and PLAN.md 9 wants it logged loudly
    /// instead of silently provisioning nothing.
    pub fn parse(input: &str) -> Result<CloudConfig, String> {
        refuse_aliases(input)?;
        let docs = YamlLoader::load_from_str(input).map_err(|e| format!("cloud-config: {e}"))?;

        // An empty document is legitimate: a seed may carry an empty
        // user-data file, and that is not an error.
        let Some(doc) = docs.first() else {
            return Ok(CloudConfig::default());
        };
        if matches!(doc, Yaml::Null | Yaml::BadValue) {
            return Ok(CloudConfig::default());
        }

        let Some(map) = doc.as_hash() else {
            return Err("cloud-config: top level is not a mapping".into());
        };

        let mut cfg = CloudConfig::default();
        if docs.len() > 1 {
            cfg.warnings.push(format!(
                "{} extra YAML documents after the first were ignored",
                docs.len() - 1
            ));
        }

        for (key, value) in map {
            let Some(key) = key.as_str() else {
                cfg.warnings.push("a non-string key was ignored".into());
                continue;
            };

            match key {
                "users" => cfg.parse_users(value),
                "groups" => cfg.parse_groups(value),
                "repos" => cfg.parse_repos(value),
                "write_files" => cfg.parse_write_files(value),
                "ssh_authorized_keys" => {
                    cfg.ssh_authorized_keys = string_or_list(value);
                    if cfg.ssh_authorized_keys.is_empty() {
                        cfg.warnings
                            .push("ssh_authorized_keys: not a list of strings".into());
                    }
                }
                // `fqdn` is the conventional spelling in much cloud tooling and
                // means the same thing here. First one wins.
                "hostname" | "fqdn" => match non_empty(value) {
                    Some(h) if valid_hostname(&h) => {
                        cfg.hostname.get_or_insert(h);
                    }
                    Some(h) => cfg
                        .warnings
                        .push(format!("{key}: {h:?} is not a valid hostname, skipped")),
                    None => cfg.warnings.push(format!("{key}: not a non-empty string")),
                },
                k if KNOWN_KEYS.contains(&k) => {
                    cfg.warnings
                        .push(format!("{k}: recognised but not implemented yet, skipped"));
                }
                k => cfg.warnings.push(format!("{k}: unknown keyword, skipped")),
            }
        }

        Ok(cfg)
    }

    fn parse_users(&mut self, value: &Yaml) {
        let Some(items) = value.as_vec() else {
            self.warnings.push("users: not a list".into());
            return;
        };

        for (i, item) in items.iter().enumerate() {
            // cloud-init allows the literal "default" as the first entry. We
            // have no baked default user to refer to, so say so rather than
            // silently producing nothing.
            if item.as_str() == Some("default") {
                self.warnings
                    .push("users: \"default\" has no meaning here, skipped".into());
                continue;
            }
            let Some(map) = item.as_hash() else {
                self.warnings.push(format!("users[{i}]: not a mapping"));
                continue;
            };
            match Self::parse_user(map) {
                Ok(mut u) => {
                    // A group *reference* is not a filename, so it cannot
                    // escape anywhere. But a name systemd will not accept
                    // fails the whole user record, and one rejected record
                    // fails every other record in the same load. Drop the
                    // reference and keep the account.
                    if let Some(g) = u.primary_group.take_if(|g| !valid_account_name(g)) {
                        self.warnings.push(format!(
                            "users[{i}]: primary-group {g:?} is not a usable group name, ignored"
                        ));
                    }
                    self.retain_valid_names(&mut u.groups, |g| {
                        format!("users[{i}]: group {g:?} is not a usable group name, ignored")
                    });
                    self.users.push(u);
                }
                Err(e) => self.warnings.push(format!("users[{i}]: {e}")),
            }
        }
    }

    fn parse_user(map: &Hash) -> Result<User, String> {
        let mut u = User::default();

        for (key, value) in map {
            let Some(key) = key.as_str() else { continue };
            // cloud-config writes `lock_passwd`, ucd wrote `lock-passwd`; both
            // are in the wild. No key here has a meaningful underscore.
            let matched = key.replace('_', "-");
            match matched.as_str() {
                "name" => u.name = req_str(key, value)?,
                "uid" => u.uid = Some(req_id(key, value)?),
                "gid" => u.gid = Some(req_id(key, value)?),
                "gecos" => u.gecos = opt_str(key, value)?,
                "homedir" => u.homedir = opt_str(key, value)?,
                "shell" => u.shell = opt_str(key, value)?,
                "primary-group" => u.primary_group = opt_name(key, value)?,
                "groups" => u.groups = string_list(value),
                "passwd" => u.passwd = opt_str(key, value)?,
                "lock-passwd" => u.lock_passwd = req_bool(key, value)?,
                "ssh-authorized-keys" => u.ssh_authorized_keys = string_or_list(value),
                "sudo" => u.sudo = string_or_list(value),
                "system" => u.system = req_bool(key, value)?,
                // Everything ucd accepted but that has no systemd user record
                // equivalent. Accepted silently rather than warned about: they
                // are valid cloud-config, and warning per user per key would
                // bury the warnings that matter.
                "no-create-home" | "no-user-group" | "no-log-init" | "inactive" | "expiredate"
                | "ssh-import-id" | "selinux-user" => u.ignored.push(key.to_string()),
                _ => return Err(format!("unknown key {key:?}")),
            }
        }

        if u.name.is_empty() {
            return Err("no name".into());
        }
        if !valid_account_name(&u.name) {
            return Err(format!("name {:?} is not a usable account name", u.name));
        }
        Ok(u)
    }

    fn parse_write_files(&mut self, value: &Yaml) {
        self.write_files = self.each_mapping("write_files", value, Self::parse_write_file);
    }

    /// `<key>` as a list of mappings, each through `parse`; anything else is a
    /// warning and a skip.
    fn each_mapping<T>(
        &mut self,
        key: &str,
        value: &Yaml,
        parse: impl Fn(&Hash) -> Result<T, String>,
    ) -> Vec<T> {
        let Some(items) = value.as_vec() else {
            self.warnings.push(format!("{key}: not a list"));
            return Vec::new();
        };
        let mut out = Vec::new();
        for (i, item) in items.iter().enumerate() {
            let Some(map) = item.as_hash() else {
                self.warnings.push(format!("{key}[{i}]: not a mapping"));
                continue;
            };
            match parse(map) {
                Ok(v) => out.push(v),
                Err(e) => self.warnings.push(format!("{key}[{i}]: {e}")),
            }
        }
        out
    }

    fn retain_valid_names(&mut self, names: &mut Vec<String>, msg: impl Fn(&str) -> String) {
        names.retain(|n| {
            let ok = valid_account_name(n);
            if !ok {
                self.warnings.push(msg(n));
            }
            ok
        });
    }

    fn parse_write_file(map: &Hash) -> Result<WriteFile, String> {
        let mut w = WriteFile::default();
        for (key, value) in map {
            let Some(key) = key.as_str() else { continue };
            match key {
                "path" => w.path = req_str(key, value)?,
                "content" => w.content = req_str(key, value)?,
                // YAML 1.2 reads unquoted `0600` as the integer 600, and cloud-init
                // (YAML 1.1) takes it as octal: guessing either way can widen a
                // secret, so only a string is a mode.
                "permissions" => match value {
                    Yaml::String(p) => w.permissions = p.clone(),
                    _ => {
                        return Err(
                            "permissions must be a quoted octal string such as \"0600\"".into()
                        );
                    }
                },
                "owner" => {
                    if let Some(o) = opt_name(key, value)? {
                        w.owner = o;
                    }
                }
                // Refused rather than ignored. Every one of these changes what
                // ends up in the file, so honouring the entry while dropping
                // the key would write something the seed did not ask for --
                // which is worse than not writing it at all.
                "encoding" | "append" | "defer" => return Err(format!("{key} is not implemented")),
                _ => return Err(format!("unknown key {key:?}")),
            }
        }

        if w.path.is_empty() {
            return Err("no path".into());
        }
        // A seed is untrusted input. `f+` follows the path as given, so a
        // relative one or a `..` component would let a seed write anywhere the
        // tmpfiles run can reach.
        if !w.path.starts_with('/') {
            return Err(format!("path {:?} is not absolute", w.path));
        }
        if w.path.split('/').any(|c| c == "..") {
            return Err(format!("path {:?} contains a .. component", w.path));
        }
        // A tmpfiles field has no escaping: whitespace shifts the fields and a
        // newline starts a directive of the seed's choosing, run as root.
        if !crate::map::is_literal_tmpfiles_path(&w.path) {
            return Err(format!(
                "path {:?} contains whitespace, a control character, or one of % \\ \" '",
                w.path
            ));
        }
        if !is_octal_mode(&w.permissions) {
            return Err(format!(
                "permissions {:?} is not three or four octal digits",
                w.permissions
            ));
        }
        // `owner` becomes two more fields of the same line and carries the
        // same injection unless it is constrained to real account names.
        let (user, group) = w.owner_parts();
        if !valid_account_name(user) || !valid_account_name(group) {
            return Err(format!(
                "owner {:?} is not a user or user:group name",
                w.owner
            ));
        }
        Ok(w)
    }

    fn parse_repos(&mut self, value: &Yaml) {
        self.repos = self.each_mapping("repos", value, Self::parse_repo);
    }

    fn parse_repo(map: &Hash) -> Result<Repo, String> {
        let mut r = Repo::default();

        for (key, value) in map {
            let Some(key) = key.as_str() else {
                return Err("a non-string key".into());
            };
            match key {
                "name" => r.name = req_str(key, value)?,
                "url" => r.url = opt_str(key, value)?,
                "path" => r.path = opt_str(key, value)?,
                "tuf_root" => r.tuf_root = opt_str(key, value)?,
                "stream" => r.stream = opt_str(key, value)?,
                "priority" => {
                    r.priority = value
                        .as_i64()
                        .ok_or("priority is not an integer".to_string())?
                }
                "enabled" => {
                    r.enabled = value
                        .as_bool()
                        .ok_or("enabled is not a boolean".to_string())?
                }
                "consumes" => r.consumes = string_list(value),
                // pkg-repos.d(5) KEYS: "Unknown keys are an error." Mirrored
                // rather than softened to a warning, because pkg itself will
                // refuse every later command over one -- so accepting a key we
                // do not understand and writing it through would turn a
                // typo in a seed into a machine that cannot install anything.
                k => return Err(format!("unknown key {k:?}")),
            }
        }

        if r.name.is_empty() {
            return Err("no name".into());
        }
        Ok(r)
    }

    fn parse_groups(&mut self, value: &Yaml) {
        // cloud-config allows both `groups: [a, b]` and
        // `groups: [{a: [member]}, b]`. Accept both.
        let Some(items) = value.as_vec() else {
            self.warnings.push("groups: not a list".into());
            return;
        };

        for (i, item) in items.iter().enumerate() {
            if let Some(name) = item.as_str() {
                self.push_group(i, name, Vec::new());
            } else if let Some(map) = item.as_hash() {
                for (name, members) in map {
                    match name.as_str() {
                        Some(name) => self.push_group(i, name, string_list(members)),
                        None => self.warnings.push(format!("groups[{i}]: bad group name")),
                    }
                }
            } else {
                self.warnings
                    .push(format!("groups[{i}]: not a name or a mapping"));
            }
        }
    }

    fn push_group(&mut self, i: usize, name: &str, mut members: Vec<String>) {
        if !valid_account_name(name) {
            self.warnings.push(format!(
                "groups[{i}]: {name:?} is not a usable group name, skipped"
            ));
            return;
        }
        self.retain_valid_names(&mut members, |m| {
            format!("groups[{i}]: member {m:?} is not a usable account name, ignored")
        });
        self.groups.push(Group {
            name: name.to_string(),
            members,
        });
    }
}

/// The loader deep-copies the anchored node at every alias, so nested aliases
/// grow exponentially: a sub-1 KB seed exhausts memory. cloud-config has no
/// use for them, so any alias refuses the document before it is loaded.
fn refuse_aliases(input: &str) -> Result<(), String> {
    struct Aliases(bool);
    impl EventReceiver for Aliases {
        fn on_event(&mut self, ev: Event) {
            self.0 |= matches!(ev, Event::Alias(_));
        }
    }
    let mut found = Aliases(false);
    Parser::new_from_str(input)
        .load(&mut found, true)
        .map_err(|e| format!("cloud-config: {e}"))?;
    if found.0 {
        return Err("cloud-config: YAML aliases are not supported".into());
    }
    Ok(())
}

fn req_str(key: &str, value: &Yaml) -> Result<String, String> {
    value
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| format!("{key}: expected a string"))
}

/// cloud-init reads YAML 1.1, where `no` and `on` are booleans; YAML 1.2
/// makes them strings, and `lock_passwd: no` must still unlock.
fn req_bool(key: &str, value: &Yaml) -> Result<bool, String> {
    if let Some(b) = value.as_bool() {
        return Ok(b);
    }
    match value.as_str().map(str::to_ascii_lowercase).as_deref() {
        Some("true" | "yes" | "on") => Ok(true),
        Some("false" | "no" | "off") => Ok(false),
        _ => Err(format!("{key}: expected a boolean")),
    }
}

/// A uid or gid. Refused rather than dropped when out of range or mistyped:
/// allocating a different id silently puts the wrong owner on a persistent
/// /home. 4294967295 is (uid_t)-1 and never an id; systemd refuses 65535
/// too, and with one such record the whole userdb load.
fn req_id(key: &str, value: &Yaml) -> Result<u32, String> {
    let n = match value {
        Yaml::Integer(n) => Some(*n),
        Yaml::String(s) => s.parse().ok(),
        _ => None,
    };
    n.and_then(|n| u32::try_from(n).ok())
        .filter(|&n| n != u32::MAX && n != u32::from(u16::MAX))
        .ok_or_else(|| format!("{key}: expected an integer 0..=4294967294, except 65535"))
}

/// A user or group name, which becomes a credential filename and a sudoers.d
/// path. Checked here so a bad one is a warning and a skip, not a sink error
/// halfway through writing. `useradd`(8)'s portable charset and 32-byte limit.
fn valid_account_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && !name.starts_with('-')
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// PID 1 refuses anything else in /etc/hostname at the next boot, and a
/// leading `-` makes the value a hostnamectl option.
fn valid_hostname(h: &str) -> bool {
    h.len() <= 64
        && h.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// `permissions`, as `systemd-tmpfiles` will read it: three or four octal
/// digits. Decimal digits are not enough: `0999` is digits, is not a mode,
/// and costs the whole line.
pub fn is_octal_mode(s: &str) -> bool {
    matches!(s.len(), 3 | 4) && s.bytes().all(|b| matches!(b, b'0'..=b'7'))
}

fn non_empty(value: &Yaml) -> Option<String> {
    match value.as_str() {
        Some(s) if !s.is_empty() => Some(s.to_string()),
        _ => None,
    }
}

/// An optional string key. Null or empty is absent; any other non-string is
/// refused, not read as absent: `passwd: 12345` quietly locked the account.
fn opt_str(key: &str, value: &Yaml) -> Result<Option<String>, String> {
    match value {
        Yaml::Null => Ok(None),
        Yaml::String(s) => Ok(Some(s.clone()).filter(|s| !s.is_empty())),
        _ => Err(format!("{key}: expected a string")),
    }
}

/// [`opt_str`] for a key that names an account or group, where a number is
/// the likely mistake.
fn opt_name(key: &str, value: &Yaml) -> Result<Option<String>, String> {
    match value {
        Yaml::Integer(_) => Err(format!("{key}: expected a name, not a number")),
        v => opt_str(key, v),
    }
}

/// A list of strings from either a YAML list or a comma-separated scalar.
///
/// cloud-config uses both spellings interchangeably -- `groups: users` and
/// `groups: [users, wheel]` are both idiomatic, and ucd's own example file
/// nests a list inside a list under `sudo`. Flattening one level accepts that
/// without a special case per key.
fn string_list(value: &Yaml) -> Vec<String> {
    match value {
        Yaml::String(s) => s
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        Yaml::Array(items) => items
            .iter()
            .flat_map(|item| match item {
                Yaml::Array(_) => string_list(item),
                Yaml::String(s) if !s.is_empty() => vec![s.clone()],
                _ => Vec::new(),
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// As [`string_list`], but a scalar is one entry. A sudoers command list and
/// ssh key options (`no-pty,from="a,b"`) carry commas as syntax.
fn string_or_list(value: &Yaml) -> Vec<String> {
    match value {
        Yaml::String(s) => match s.trim() {
            "" => Vec::new(),
            t => vec![t.to_string()],
        },
        _ => string_list(value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> CloudConfig {
        CloudConfig::parse(s).expect("parse")
    }

    /// The document live-install writes, verbatim. It spells the key the way
    /// cloud-config does, `lock_passwd`, and parse_user accepted only
    /// `lock-passwd` -- so the key fell through to the unknown-key arm, which
    /// fails the whole record, and the installed machine came up with no
    /// account at all. The only trace was one warning.
    ///
    /// Held byte-for-byte on purpose: the two programs are in separate repos
    /// and nothing else makes them agree on a spelling.
    #[test]
    fn the_document_the_installer_writes_yields_one_unlocked_account() {
        let c = parse(
            "#cloud-config\n             \n             hostname: box\n             \n             users:\n             \x20 - name: tester\n             \x20   shell: /bin/bash\n             \x20   passwd: '$y$j9T$saltsalt$hashhash'\n             \x20   lock_passwd: false\n             \x20   sudo: ALL=(ALL) ALL\n             \x20   groups:\n             \x20     - wheel\n             \x20     - video\n             \x20     - audio\n             \x20     - input\n",
        );
        assert!(c.warnings.is_empty(), "{:?}", c.warnings);
        assert_eq!(
            c.users.len(),
            1,
            "the account was dropped: {:?}",
            c.warnings
        );
        let u = &c.users[0];
        assert_eq!(u.name, "tester");
        assert!(
            !u.lock_passwd,
            "the account is locked and cannot be logged in to"
        );
        assert_eq!(u.passwd.as_deref(), Some("$y$j9T$saltsalt$hashhash"));
        assert_eq!(u.shell.as_deref(), Some("/bin/bash"));
        assert_eq!(u.groups, ["wheel", "video", "audio", "input"]);
        assert_eq!(u.sudo, ["ALL=(ALL) ALL"]);
    }

    /// Both spellings, for every multi-word user key, and an unknown key is
    /// still refused rather than quietly dropped.
    #[test]
    fn user_keys_take_either_underscores_or_hyphens() {
        for key in ["lock_passwd", "lock-passwd"] {
            let c = parse(&format!(
                "users:\n  - name: a\n    passwd: '$y$x'\n    {key}: false\n"
            ));
            assert!(c.warnings.is_empty(), "{key}: {:?}", c.warnings);
            assert!(!c.users[0].lock_passwd, "{key} did not unlock the account");
        }
        for key in ["primary_group", "primary-group"] {
            let c = parse(&format!("users:\n  - name: a\n    {key}: staff\n"));
            assert_eq!(c.users[0].primary_group.as_deref(), Some("staff"), "{key}");
        }
        for key in ["ssh_authorized_keys", "ssh-authorized-keys"] {
            let c = parse(&format!(
                "users:\n  - name: a\n    {key}:\n      - ssh-ed25519 AAAA\n"
            ));
            assert_eq!(
                c.users[0].ssh_authorized_keys,
                ["ssh-ed25519 AAAA"],
                "{key}"
            );
        }
        let c = parse("users:\n  - name: a\n    nonsense: 1\n");
        assert!(c.users.is_empty());
        assert_eq!(c.warnings.len(), 1);
        assert!(c.warnings[0].contains("nonsense"), "{:?}", c.warnings);
    }

    #[test]
    fn an_empty_document_is_not_an_error() {
        assert_eq!(parse(""), CloudConfig::default());
        assert_eq!(parse("#cloud-config\n"), CloudConfig::default());
        assert_eq!(parse("---\n"), CloudConfig::default());
    }

    #[test]
    fn a_scalar_document_is_an_error() {
        assert!(CloudConfig::parse("just a string").is_err());
        assert!(CloudConfig::parse("- a\n- b\n").is_err());
    }

    #[test]
    fn malformed_yaml_is_an_error_not_a_panic() {
        assert!(CloudConfig::parse("users:\n  - name: a\n   bad indent\n").is_err());
        assert!(CloudConfig::parse("\"unterminated").is_err());
    }

    #[test]
    fn parses_hostname() {
        assert_eq!(
            parse("hostname: web-01\n").hostname.as_deref(),
            Some("web-01")
        );
        assert_eq!(
            parse("fqdn: web-01.example\n").hostname.as_deref(),
            Some("web-01.example")
        );
    }

    #[test]
    fn a_hostname_systemd_would_refuse_is_skipped() {
        let long = "a".repeat(65);
        for h in [
            "--help",
            "-x",
            "my host",
            "a..b",
            ".a",
            "a-.b",
            long.as_str(),
        ] {
            let c = parse(&format!("hostname: {h:?}\n"));
            assert!(c.hostname.is_none(), "{h} was accepted");
            assert!(
                c.warnings[0].contains("not a valid hostname"),
                "{:?}",
                c.warnings
            );
        }
        let c = parse(&format!("hostname: {}\n", "a".repeat(64)));
        assert!(c.hostname.is_some());
        let c = parse("hostname: \"-x\"\nfqdn: host.example\n");
        assert_eq!(c.hostname.as_deref(), Some("host.example"));
    }

    #[test]
    fn an_empty_hostname_warns_rather_than_setting_one() {
        let c = parse("hostname: \"\"\n");
        assert!(c.hostname.is_none());
        assert_eq!(c.warnings.len(), 1);
    }

    /// PLAN.md 4.3: an unknown keyword warns and is skipped, never fails a
    /// boot. Both halves matter, so assert both.
    #[test]
    fn an_unknown_keyword_warns_and_does_not_fail() {
        let c = parse("apt_sources:\n  - source: ppa:x\nhostname: h\n");
        assert_eq!(c.hostname.as_deref(), Some("h"));
        assert_eq!(c.warnings, vec!["apt_sources: unknown keyword, skipped"]);
    }

    /// packages is in scope but lands in M5; it must not read as unknown.
    #[test]
    fn a_known_but_unimplemented_keyword_says_so() {
        let c = parse("packages:\n  - vim\n");
        assert!(
            c.warnings[0].contains("not implemented yet"),
            "{:?}",
            c.warnings
        );
    }

    #[test]
    fn parses_the_ucd_users_example() {
        // Trimmed from clr-cloud-init examples/users.yaml -- the keys that
        // survive into a systemd user record.
        let c = parse(
            r#"
users:
  - name: foobar
    gecos: Foo B. Bar
    homedir: /home/foobar
    primary-group: foobar
    groups: users
    lock-passwd: false
    passwd: $6$j212wezy$7H
    ssh-authorized-keys:
      - ssh-rsa AAAAB3Nza
      - ssh-rsa AAAAB3Nzb
    sudo:
      - [ "ALL=(ALL) NOPASSWD:ALL", "ALL=(ALL) NOPASSWD:/bin/mysql" ]
      - ALL=(ALL) NOPASSWD:ALL
    system: true
    no-create-home: true
    expiredate: 2015-12-31
"#,
        );
        assert!(c.warnings.is_empty(), "{:?}", c.warnings);
        let u = &c.users[0];
        assert_eq!(u.name, "foobar");
        assert_eq!(u.gecos.as_deref(), Some("Foo B. Bar"));
        assert_eq!(u.homedir.as_deref(), Some("/home/foobar"));
        assert_eq!(u.primary_group.as_deref(), Some("foobar"));
        assert_eq!(u.groups, vec!["users"]);
        assert!(!u.lock_passwd);
        assert_eq!(u.passwd.as_deref(), Some("$6$j212wezy$7H"));
        assert_eq!(u.ssh_authorized_keys.len(), 2);
        assert!(u.system);
        // The nested list under sudo is flattened, so all three lines survive.
        assert_eq!(
            u.sudo,
            vec![
                "ALL=(ALL) NOPASSWD:ALL",
                "ALL=(ALL) NOPASSWD:/bin/mysql",
                "ALL=(ALL) NOPASSWD:ALL",
            ]
        );
    }

    /// PLAN.md section 12 decision 1: no sudo unless the seed asks, and locked
    /// unless the seed supplies a hash.
    #[test]
    fn a_user_defaults_to_locked_with_no_sudo() {
        let c = parse("users:\n  - name: op\n");
        let u = &c.users[0];
        assert!(u.lock_passwd);
        assert!(u.sudo.is_empty());
        assert!(u.passwd.is_none());
        assert!(c.warnings.is_empty(), "{:?}", c.warnings);
    }

    #[test]
    fn groups_accept_both_spellings() {
        let c = parse("groups:\n  - admins\n  - devs: [alice, bob]\n");
        assert_eq!(c.groups[0].name, "admins");
        assert!(c.groups[0].members.is_empty());
        assert_eq!(c.groups[1].name, "devs");
        assert_eq!(c.groups[1].members, vec!["alice", "bob"]);
    }

    /// An empty string is no value, whichever key and spelling carries it.
    #[test]
    fn empty_strings_are_absent() {
        let c = parse("users:\n  - name: op\n    shell: ''\n    groups: ['', wheel]\n");
        assert!(c.users[0].shell.is_none());
        assert_eq!(c.users[0].groups, vec!["wheel"]);
        assert!(c.warnings.is_empty(), "{:?}", c.warnings);
    }

    #[test]
    fn comma_separated_and_list_groups_are_the_same() {
        let a = parse("users:\n  - name: op\n    groups: wheel, users\n");
        let b = parse("users:\n  - name: op\n    groups: [wheel, users]\n");
        assert_eq!(a.users[0].groups, vec!["wheel", "users"]);
        assert_eq!(a.users[0].groups, b.users[0].groups);
    }

    #[test]
    fn a_user_without_a_name_is_skipped_not_fatal() {
        let c = parse("users:\n  - gecos: nameless\n  - name: ok\n");
        assert_eq!(c.users.len(), 1);
        assert_eq!(c.users[0].name, "ok");
        assert!(c.warnings[0].contains("no name"), "{:?}", c.warnings);
    }

    #[test]
    fn the_literal_default_user_is_reported_not_silently_dropped() {
        let c = parse("users:\n  - default\n  - name: op\n");
        assert_eq!(c.users.len(), 1);
        assert!(c.warnings[0].contains("default"), "{:?}", c.warnings);
    }

    /// Splitting these on commas cut a sudoers command list in two (visudo
    /// then refused the drop-in) and stripped a key's restrictions.
    #[test]
    fn a_scalar_sudo_rule_or_key_is_one_entry() {
        let rule = "ALL=(root) NOPASSWD: /usr/bin/systemctl, /usr/bin/journalctl";
        let c = parse(&format!("users:\n  - name: op\n    sudo: \"{rule}\"\n"));
        assert_eq!(c.users[0].sudo, [rule]);
        for key in [
            "no-port-forwarding,no-pty ssh-ed25519 AAAA op@host",
            "from=\\\"a,b\\\" ssh-ed25519 AAAA op, at work",
        ] {
            let c = parse(&format!(
                "ssh_authorized_keys: \"{key}\"\nusers:\n  - name: op\n    ssh_authorized_keys: \"{key}\"\n"
            ));
            let want = key.replace('\\', "");
            assert_eq!(c.ssh_authorized_keys, [want.as_str()]);
            assert_eq!(c.users[0].ssh_authorized_keys, [want.as_str()]);
        }
    }

    #[test]
    fn a_mistyped_user_value_refuses_the_account() {
        for (kv, what) in [
            ("uid: -5", "uid"),
            ("uid: 4294967295", "uid"),
            ("gid: [1]", "gid"),
            ("uid: \"x\"", "uid"),
            ("lock_passwd: maybe", "lock_passwd"),
            ("system: 1", "system"),
            ("uid: 65535", "uid"),
            ("gid: 65535", "gid"),
            ("passwd: 12345", "passwd: expected a string"),
            ("shell: 1", "shell: expected a string"),
            ("primary_group: 100", "primary_group: expected a name, not a number"),
        ] {
            let c = parse(&format!("users:\n  - name: op\n    {kv}\n"));
            assert!(c.users.is_empty(), "{kv} was accepted");
            assert!(c.warnings[0].contains(what), "{kv}: {:?}", c.warnings);
        }
        let c = parse("users:\n  - name: 5\n");
        assert!(
            c.warnings[0].contains("name: expected a string"),
            "{:?}",
            c.warnings
        );
    }

    /// F5 of the 2026-10-08 review: a wrong-typed value for a known key was
    /// read as absent, with no warning.
    #[test]
    fn a_mistyped_file_owner_or_repo_url_refuses_the_entry_by_name() {
        let c = parse("write_files:\n  - path: /etc/x\n    owner: 1000\n");
        assert!(c.write_files.is_empty());
        assert!(c.warnings[0].contains("owner: expected a name, not a number"), "{:?}", c.warnings);
        let c = parse("repos:\n  - name: R\n    url: 5\n");
        assert!(c.repos.is_empty());
        assert!(c.warnings[0].contains("url: expected a string"), "{:?}", c.warnings);
        let c = parse("repos:\n  - name: R\n    path: /srv/r\n    stream: Sandcastle\n");
        assert!(c.warnings.is_empty(), "{:?}", c.warnings);
        assert_eq!(c.repos[0].stream.as_deref(), Some("Sandcastle"));
    }

    #[test]
    fn yaml_1_1_booleans_and_numeric_ids_read_as_cloud_init_reads_them() {
        let c = parse(
            "users:\n  - name: op\n    passwd: '$y$x'\n    lock_passwd: no\n    system: Yes\n    uid: \"1001\"\n    gid: 1002\n",
        );
        assert!(c.warnings.is_empty(), "{:?}", c.warnings);
        let u = &c.users[0];
        assert!(!u.lock_passwd);
        assert!(u.system);
        assert_eq!((u.uid, u.gid), (Some(1001), Some(1002)));
    }

    #[test]
    fn a_non_string_content_or_path_refuses_the_entry() {
        for entry in [
            "path: /etc/a\n    content: 12345",
            "path: [a]\n    content: hi",
        ] {
            let c = parse(&format!("write_files:\n  - {entry}\n"));
            assert!(c.write_files.is_empty(), "{entry}");
            assert!(
                c.warnings[0].contains("expected a string"),
                "{:?}",
                c.warnings
            );
        }
        let c = parse("repos:\n  - name: 5\n    path: /srv/r\n");
        assert!(c.repos.is_empty());
        assert!(
            c.warnings[0].contains("name: expected a string"),
            "{:?}",
            c.warnings
        );
    }

    #[test]
    fn top_level_ssh_authorized_keys() {
        let c = parse("ssh_authorized_keys:\n  - ssh-ed25519 AAAA\n");
        assert_eq!(c.ssh_authorized_keys, vec!["ssh-ed25519 AAAA"]);
    }

    #[test]
    fn extra_documents_are_reported() {
        let c = parse("hostname: a\n---\nhostname: b\n");
        assert_eq!(c.hostname.as_deref(), Some("a"));
        assert!(
            c.warnings[0].contains("extra YAML documents"),
            "{:?}",
            c.warnings
        );
    }

    /// The parser consumes attacker-controlled bytes as root. It may reject
    /// anything, but it may not panic or hang. A cheap stand-in for the
    /// property test PLAN.md 10 asks for.
    #[test]
    fn hostile_input_never_panics() {
        let cases: &[&[u8]] = &[
            b"users:\n  - name: [not, a, string]\n",
            b"users: {}\n",
            b"groups: 5\n",
            b"hostname: [a]\n",
            b"ssh_authorized_keys: 42\n",
            b"users:\n  - name: \xff\xfe\n",
            b"\x00\x00\x00",
            b"!!python/object:os.system\n",
            b"a: &x [*x]\n",
            b"users:\n  - name: ok\n    sudo: {a: b}\n",
        ];
        let laughs = laughs();
        for raw in cases.iter().copied().chain([laughs.as_bytes()]) {
            let s = String::from_utf8_lossy(raw);
            // Either outcome is fine; not returning is not.
            let _ = CloudConfig::parse(&s);
        }
    }

    /// Thirteen levels of ten aliases each: ~700 bytes that expand to 10^13
    /// nodes if the loader ever sees them.
    fn laughs() -> String {
        let mut s = format!("a0: &a0 [{}]\n", ["x"; 10].join(","));
        for i in 1..=13 {
            let refs = vec![format!("*a{}", i - 1); 10].join(",");
            s.push_str(&format!("a{i}: &a{i} [{refs}]\n"));
        }
        s
    }

    #[test]
    fn nested_aliases_are_refused_before_they_expand() {
        let start = std::time::Instant::now();
        let e = CloudConfig::parse(&laughs()).unwrap_err();
        assert!(e.contains("aliases"), "{e}");
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
        assert!(CloudConfig::parse("a: &x 1\nb: *x\n").is_err());
        assert!(CloudConfig::parse("hostname: &h box\n").is_ok());
    }

    /// Deeply nested input must not blow the stack.
    #[test]
    fn deep_nesting_does_not_overflow() {
        let deep = format!("a: {}{}", "[".repeat(300), "]".repeat(300));
        let _ = CloudConfig::parse(&deep);
    }

    /// A newline in `path` used to end the tmpfiles line and leave the rest
    /// of the value standing as a directive of its own: a file at any path,
    /// with any mode and owner, created by systemd-tmpfiles as root. The
    /// contents are escaped; the fields before them cannot be.
    #[test]
    fn a_path_that_would_inject_a_tmpfiles_directive_is_refused() {
        let cfg = CloudConfig::parse(
            "write_files:\n  - path: \"/etc/ok.conf\\nf+ /etc/cron.d/x 0755 root root - evil\"\n    content: hi\n",
        )
        .expect("parse");
        assert!(cfg.write_files.is_empty());
        assert!(
            cfg.warnings.iter().any(|w| w.contains("control character")),
            "{:?}",
            cfg.warnings
        );
    }

    /// A space is the quiet version of the same bug: it shifts every later
    /// field along by one, so the mode becomes whatever follows the space.
    #[test]
    fn a_path_with_a_space_is_refused() {
        let cfg = CloudConfig::parse("write_files:\n  - path: \"/etc/a b\"\n    content: hi\n")
            .expect("parse");
        assert!(cfg.write_files.is_empty());
        assert!(!cfg.warnings.is_empty());
    }

    #[test]
    fn a_path_tmpfiles_would_rewrite_is_refused() {
        for path in [
            "/etc/x%H.conf",
            "/etc/y\\x41.conf",
            "/etc/\"q\"",
            "/etc/it's",
        ] {
            let cfg = CloudConfig::parse(&format!(
                "write_files:\n  - path: {path:?}\n    content: hi\n"
            ))
            .expect("parse");
            assert!(cfg.write_files.is_empty(), "{path} was accepted");
            assert!(cfg.warnings[0].contains("one of %"), "{:?}", cfg.warnings);
        }
    }

    /// `owner` reaches two more fields of the same line.
    #[test]
    fn an_owner_that_is_not_an_account_name_is_refused() {
        for owner in [
            "root root - injected",
            "root\nf+ /etc/cron.d/x 0755 root root - evil",
            "a:b:c",
            "../../root",
        ] {
            let cfg = CloudConfig::parse(&format!(
                "write_files:\n  - path: /etc/a\n    content: hi\n    owner: {owner:?}\n"
            ))
            .expect("parse");
            assert!(cfg.write_files.is_empty(), "{owner:?} was accepted");
            assert!(
                cfg.warnings
                    .iter()
                    .any(|w| w.contains("user or user:group")),
                "{owner:?}: {:?}",
                cfg.warnings
            );
        }
    }

    /// Digits are not a mode. tmpfiles drops the whole line over `0999`.
    #[test]
    fn permissions_must_be_octal() {
        for (mode, ok) in [
            ("0644", true),
            ("644", true),
            ("0999", false),
            ("06444", false),
        ] {
            let cfg = CloudConfig::parse(&format!(
                "write_files:\n  - path: /etc/a\n    content: hi\n    permissions: \"{mode}\"\n"
            ))
            .expect("parse");
            assert_eq!(!cfg.write_files.is_empty(), ok, "{mode}");
        }
    }

    /// An unquoted mode is an integer in YAML 1.2, and dropping it left the
    /// file at the 0644 default: a secret made world-readable, no warning.
    #[test]
    fn an_unquoted_mode_is_refused_not_defaulted() {
        for mode in ["0600", "0o600", "600"] {
            let cfg = CloudConfig::parse(&format!(
                "write_files:\n  - path: /etc/a\n    content: hi\n    permissions: {mode}\n"
            ))
            .expect("parse");
            assert!(cfg.write_files.is_empty(), "{mode} was accepted");
            assert!(
                cfg.warnings.iter().any(|w| w.contains("quoted octal")),
                "{mode}: {:?}",
                cfg.warnings
            );
        }
    }

    /// A name that cannot be a credential filename has to die here. The sink
    /// rejects it too, but only part-way through writing: the records already
    /// on disk stay, and tmpfiles.extra, which carries every other keyword in
    /// the seed, never lands at all.
    #[test]
    fn a_user_name_that_is_not_an_account_name_is_skipped_not_fatal() {
        let cfg = CloudConfig::parse(
            "users:\n  - name: alice\n  - name: \"../../evil\"\n  - name: \"has space\"\n",
        )
        .expect("parse");
        assert_eq!(cfg.users.len(), 1);
        assert_eq!(cfg.users[0].name, "alice");
        assert_eq!(cfg.warnings.len(), 2, "{:?}", cfg.warnings);
    }

    #[test]
    fn a_bad_group_name_is_skipped_and_the_good_ones_survive() {
        let cfg = CloudConfig::parse("groups:\n  - devs\n  - \"../../evil\"\n  - .hidden\n")
            .expect("parse");
        assert_eq!(cfg.groups.len(), 1);
        assert_eq!(cfg.groups[0].name, "devs");
        assert_eq!(cfg.warnings.len(), 2, "{:?}", cfg.warnings);
    }

    /// A reference is not a filename and cannot escape anywhere, but systemd
    /// rejects the record over it, and one rejected record fails every other
    /// record in the same load. Drop the reference, keep the account.
    #[test]
    fn unusable_group_references_are_dropped_and_the_account_survives() {
        let cfg = CloudConfig::parse(
            "users:\n  - name: op\n    primary-group: \"../evil\"\n    groups: [wheel, \"bad name\"]\n",
        )
        .expect("parse");
        assert_eq!(cfg.users.len(), 1);
        assert_eq!(cfg.users[0].primary_group, None);
        assert_eq!(cfg.users[0].groups, vec!["wheel".to_string()]);
        assert_eq!(cfg.warnings.len(), 2, "{:?}", cfg.warnings);
    }

    #[test]
    fn a_bad_group_member_is_dropped() {
        let cfg = CloudConfig::parse("groups:\n  - devs: [alice, \"../evil\"]\n").expect("parse");
        assert_eq!(cfg.groups[0].members, vec!["alice".to_string()]);
        assert!(
            cfg.warnings.iter().any(|w| w.contains("member")),
            "{:?}",
            cfg.warnings
        );
    }

    #[test]
    fn ordinary_names_still_parse() {
        for name in ["op", "live-usb-user", "svc_1", "a.b", "x"] {
            let cfg = CloudConfig::parse(&format!("users:\n  - name: {name}\n")).expect("parse");
            assert_eq!(cfg.users.len(), 1, "{name} was refused: {:?}", cfg.warnings);
        }
    }
}

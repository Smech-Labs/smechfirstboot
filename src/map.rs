//! THE TABLE. cloud-config keyword -> credential name + rendered value.
//!
//! PLAN.md 4.5: the mapping is data, not code. A twelfth keyword should be an
//! entry here plus a test, never a new module and a release. So this module
//! produces a flat list of [`Output`]s and knows nothing about how they are
//! written; `sink.rs` knows nothing about what they mean.
//!
//! Two rows do not fit the "one keyword, one credential" shape, and both are
//! findings recorded in docs/DESIGN.md rather than sloppiness:
//!
//! - `sudo` has no credential of its own. There is no systemd component that
//!   consumes sudoers, so it is a file written through `tmpfiles.extra`.
//! - `hostname` reaches no consumer as a credential at all (DESIGN.md 6), so
//!   it is a `tmpfiles.extra` line plus a command for
//!   instance-setup-commands.service.

use std::collections::BTreeMap;
use std::path::Path;

use crate::ids::Allocator;
use crate::interpret::cloud_config::{self, CloudConfig, User};
use crate::repos;
use crate::userdb;

/// One thing to write. The sink turns these into files.
pub enum Output {
    /// A credential, written to `/run/credstore/<name>`.
    Credential { name: String, value: String },
    /// A line for the aggregated `tmpfiles.extra` credential. Collected and
    /// written as one file, because systemd imports one credential of that
    /// name rather than a directory of them.
    Tmpfiles(String),
    /// A command for instance-setup-commands.service, as argv. Never a shell
    /// string: these are built partly from seed-supplied text, and PLAN.md 4.2
    /// requires argv rather than a shell for exactly that reason.
    Command(Vec<String>),
    /// A file written straight into the root. Offline mode only: there is no
    /// boot for a `tmpfiles.extra` line to be applied on.
    File {
        path: String,
        mode: u32,
        user: String,
        group: String,
        content: String,
    },
}

/// What the outputs are for: the running system's `/run`, or a target root
/// that is not booted, where only persistent forms survive (`--offline`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Target {
    #[default]
    Live,
    Offline,
}

/// Everything a document maps to, plus whatever was skipped on the way.
#[derive(Default)]
pub struct Mapped {
    pub outputs: Vec<Output>,
    pub warnings: Vec<String>,
    target: Target,
}

impl Mapped {
    fn warn(&mut self, msg: String) {
        self.warnings.push(msg);
    }

    /// A file owned by root, in the form the target takes.
    fn file(&self, path: &str, mode: &str, contents: &str) -> Result<Output, String> {
        self.file_owned(path, mode, "root", "root", contents)
    }

    fn file_owned(
        &self,
        path: &str,
        mode: &str,
        user: &str,
        group: &str,
        contents: &str,
    ) -> Result<Output, String> {
        match self.target {
            Target::Live => {
                tmpfiles_file_line_owned(path, mode, user, group, contents).map(Output::Tmpfiles)
            }
            Target::Offline => {
                check_file_fields(path, mode, user, group)?;
                Ok(Output::File {
                    path: path.to_string(),
                    mode: u32::from_str_radix(mode, 8).map_err(|e| e.to_string())?,
                    user: user.to_string(),
                    group: group.to_string(),
                    content: contents.to_string(),
                })
            }
        }
    }
}

/// Where a per-user sudoers drop-in goes. `50-` so an image's own policy can
/// sort before or after it deliberately.
const SUDOERS_D: &str = "/etc/sudoers.d";
const SUDOERS_PREFIX: &str = "50-instance-setup-";

fn sudoers_path(user: &str) -> String {
    format!("{SUDOERS_D}/{SUDOERS_PREFIX}{user}")
}

/// Reserve an id the seed named by number.
///
/// Honoured rather than refused, since an operator matching an account the
/// image already has is a real thing. Never silent, though: two accounts
/// sharing a uid own each other's files, and that is invisible until it is
/// not.
fn reserve_seeded(
    alloc: &mut Allocator,
    id: u32,
    what: &str,
    whose: &str,
    warnings: &mut Vec<String>,
) {
    let own = alloc.existing_user(whose) == Some(id) || alloc.existing_group(whose) == Some(id);
    if alloc.is_taken(id) && !own {
        warnings.push(format!(
            "{what} {id} requested for {whose} is already in use on this image"
        ));
    }
    alloc.reserve(id);
}

pub fn map(cfg: &CloudConfig, root: &Path, target: Target) -> Mapped {
    let mut m = Mapped {
        warnings: cfg.warnings.clone(),
        target,
        ..Mapped::default()
    };

    // Ids first, in one pass, so a seed-supplied uid is reserved before any
    // allocation can hand the same number to somebody else.
    let mut alloc = Allocator::new(root);
    reserve_seeded_ids(cfg, &mut alloc, &mut m);

    let group_gids = map_groups(cfg, &mut alloc, &mut m);
    map_users(cfg, &mut alloc, &group_gids, &mut m);
    map_hostname(cfg, &mut m);
    map_repos(cfg, root, &mut m);
    map_write_files(cfg, &mut m);
    if target == Target::Live {
        revoke_stale(root, &mut m);
    }

    m
}

/// `f+` only rewrites the files this seed still names, so a sudo grant or a
/// repository dropped from the seed would outlive it forever. Remove every
/// file an earlier run wrote that this one did not; `systemd-tmpfiles-setup`
/// runs with `--remove`. Live only: a bake has no boot to apply `r` on.
fn revoke_stale(root: &Path, m: &mut Mapped) {
    let written: Vec<String> = m
        .outputs
        .iter()
        .filter_map(|o| match o {
            Output::Tmpfiles(line) => line.strip_prefix("f+ ")?.split(' ').next(),
            _ => None,
        })
        .map(str::to_string)
        .collect();
    let sudoers = std::fs::read_dir(root.join(SUDOERS_D.trim_start_matches('/')))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|f| f.starts_with(SUDOERS_PREFIX))
        .map(|f| format!("{SUDOERS_D}/{f}"));
    let dropins = repos::configured(root)
        .into_iter()
        .filter(|c| c.ours)
        .map(|c| c.path);
    let mut stale: Vec<String> = sudoers
        .chain(dropins)
        .filter(|p| !written.contains(p))
        .collect();
    stale.sort();
    for path in stale {
        if is_literal_tmpfiles_path(&path) {
            m.warn(format!("{path}: no longer granted by the seed, removed"));
            m.outputs.push(Output::Tmpfiles(format!("r {path}\n")));
        } else {
            m.warn(format!("{path}: no longer granted by the seed, cannot remove it"));
        }
    }
}

fn reserve_seeded_ids(cfg: &CloudConfig, alloc: &mut Allocator, m: &mut Mapped) {
    for u in &cfg.users {
        if let Some(uid) = u.uid {
            reserve_seeded(alloc, uid, "uid", &u.name, &mut m.warnings);
        }
        // A user's gid names its primary group, so finding it already in use
        // is the point, not a collision.
        if let Some(gid) = u.gid {
            alloc.reserve(gid);
        }
    }
}

/// Named groups get their gid before users, so a user naming one as its
/// primary group resolves to a real number rather than a fresh one.
fn map_groups<'a>(
    cfg: &'a CloudConfig,
    alloc: &mut Allocator,
    m: &mut Mapped,
) -> BTreeMap<&'a str, u32> {
    let mut group_gids = BTreeMap::new();
    for g in &cfg.groups {
        let Some(gid) = alloc
            .existing_group(&g.name)
            .or_else(|| alloc.allocate())
        else {
            m.warn(format!("groups: {}: no free gid, skipped", g.name));
            continue;
        };
        group_gids.insert(g.name.as_str(), gid);
        m.outputs.push(Output::Credential {
            name: userdb::group_credential(&g.name),
            value: userdb::group_record(&g.name, gid, &g.members),
        });
    }
    group_gids
}

fn map_users(
    cfg: &CloudConfig,
    alloc: &mut Allocator,
    group_gids: &BTreeMap<&str, u32>,
    m: &mut Mapped,
) {
    // Top-level ssh_authorized_keys attach to the first user, which is what
    // cloud-config means by them. With no users they have nowhere to go, and
    // silently dropping a key an operator supplied would be the worst kind of
    // quiet failure -- so say so.
    if !cfg.ssh_authorized_keys.is_empty() && cfg.users.is_empty() {
        m.warn("ssh_authorized_keys: no users to attach them to, skipped".into());
    }

    for (i, user) in cfg.users.iter().enumerate() {
        if m.target == Target::Offline {
            for key in &user.ignored {
                m.warn(format!("users: {}: {key}: has no effect here", user.name));
            }
        }
        let existing = alloc.existing_user(&user.name);
        let Some(uid) = user.uid.or(existing).or_else(|| alloc.allocate()) else {
            m.warn(format!("users: {}: no free uid, skipped", user.name));
            continue;
        };

        // The gid: an explicit one wins, then the named primary group if the
        // seed defined it, then a seed group of the user's own name, then a
        // per-user group at the same number as the uid -- which is what
        // useradd does and what makes `memberOf` meaningful.
        let named = user.gid.or_else(|| {
            user.primary_group
                .as_deref()
                .and_then(|g| group_gids.get(g).copied())
        });
        let gid = match named.or_else(|| group_gids.get(user.name.as_str()).copied()) {
            Some(gid) => gid,
            None => {
                // A user with no group is a record systemd will load and
                // nothing can own a file as. Emit the group its gid points at.
                let gid = alloc.existing_group(&user.name).unwrap_or(uid);
                alloc.reserve(gid);
                m.outputs.push(Output::Credential {
                    name: userdb::group_credential(&user.name),
                    value: userdb::group_record(&user.name, gid, &[]),
                });
                gid
            }
        };

        let extra = if i == 0 {
            &cfg.ssh_authorized_keys[..]
        } else {
            &[][..]
        };
        m.outputs.push(Output::Credential {
            name: userdb::user_credential(&user.name),
            value: userdb::user_record(user, uid, gid, extra),
        });

        map_sudo(user, m);
    }
}

/// `sudo` -> a per-user drop-in under `/etc/sudoers.d/`.
///
/// PLAN.md 12 decision 1: nothing is written unless the seed asks. Split out
/// of the user loop so that a rejected drop-in returns from this and not from
/// the loop body -- anything a later milestone appends per user would
/// otherwise be skipped for exactly the users whose sudoers visudo refused.
fn map_sudo(user: &User, m: &mut Mapped) {
    if user.sudo.is_empty() {
        return;
    }

    let mut body = format!("# instance-setup: sudo for {}\n", user.name);
    for line in &user.sudo {
        // ucd prepended the account name (cloud-config.5.md:185), so a seed
        // says "ALL=(ALL) NOPASSWD:ALL" and means it for this user.
        body.push_str(&format!("{} {}\n", user.name, line));
    }

    match check_sudoers(&body) {
        SudoersCheck::Valid => {}
        SudoersCheck::Unchecked(why) => {
            m.warn(format!("sudo: {}: not validated ({why})", user.name));
        }
        SudoersCheck::Invalid(detail) => {
            // A malformed drop-in that lands breaks sudo for every account on
            // the system, which is worse than the escalation not appearing.
            // Drop it and say so.
            m.warn(format!(
                "sudo: {}: rejected by visudo, drop-in not written: {detail}",
                user.name
            ));
            return;
        }
    }

    match m.file(&sudoers_path(&user.name), "0440", &body) {
        Ok(out) => m.outputs.push(out),
        Err(why) => m.warn(format!("sudo: {}: drop-in not written: {why}", user.name)),
    }
}

/// `hostname` -> a file for the next boot and a command for this one.
///
/// Neither half alone is right: PID 1 read /etc/hostname long before we ran,
/// and a command leaves nothing behind. See DESIGN.md section 6.
fn map_hostname(cfg: &CloudConfig, m: &mut Mapped) {
    let Some(hostname) = &cfg.hostname else {
        return;
    };
    match m.file("/etc/hostname", "0644", &format!("{hostname}\n")) {
        Ok(out) => m.outputs.push(out),
        Err(why) => m.warn(format!("hostname: not persisted: {why}")),
    }
    if m.target == Target::Offline {
        return;
    }
    m.outputs.push(Output::Command(vec![
        "/usr/bin/hostnamectl".into(),
        "hostname".into(),
        hostname.clone(),
    ]));
}

/// `write_files` -> one `tmpfiles.extra` line per file.
///
/// The keyword exists for configuration with no record type and no keyword of
/// its own. The case that drove it: gdm reads exactly `/etc/gdm/custom.conf`
/// and has no drop-in directory, so pointing it at an autologin account is
/// otherwise inexpressible from a seed.
///
/// `f+` creates leading directories, verified against systemd-tmpfiles rather
/// than assumed -- which matters because a seed naming a path under a
/// directory no package ships would otherwise produce nothing at all, exit 0,
/// and no warning.
///
/// A file that cannot be written is warned about and the rest still go. PLAN.md
/// 9: fail loud, boot anyway.
fn map_write_files(cfg: &CloudConfig, m: &mut Mapped) {
    for w in &cfg.write_files {
        // cloud-init's owner is "user:group"; a bare name means that user and
        // a group of the same name, which is what useradd would have made.
        let (user, group) = w.owner_parts();
        match m.file_owned(&w.path, &w.permissions, user, group, &w.content) {
            Ok(out) => m.outputs.push(out),
            Err(why) => m.warn(format!("write_files {}: not written: {why}", w.path)),
        }
    }
}

/// `repos` -> a `pkg-repos.d(5)` drop-in per repository, plus its trust anchor.
///
/// Split out because it is the one keyword whose validation is not local to a
/// single entry: `consumes` edges and duplicate names are properties of the
/// set, and both are hard errors in `pkg` that take down every repository
/// rather than just the offending one. See `repos.rs`.
fn map_repos(cfg: &CloudConfig, root: &Path, m: &mut Mapped) {
    if cfg.repos.is_empty() {
        return;
    }

    let mut configured = repos::configured(root);
    // Live mode rewrites or revokes every drop-in an earlier run wrote, so
    // one at an old priority is no duplicate of the seed's new one.
    if m.target == Target::Live {
        configured.retain(|c| !c.ours);
    }
    let mut kept: Vec<&cloud_config::Repo> = Vec::new();
    let mut files: Vec<Vec<Output>> = Vec::new();

    // Dropped rather than written through: each refusal is a load-time error
    // in pkg, which refuses every later pkg command for every repository.
    for repo in &cfg.repos {
        if let Err(why) = repos::check(repo, &kept, &configured) {
            m.warn(format!("repos: {}: not configured: {why}", repo.name));
            continue;
        }
        // The anchor is rendered first so an anchor that cannot be written
        // drops the repo here, before a consumer is validated against it.
        let anchor = repo.tuf_root.as_ref().map(|content| {
            let path = repos::anchor_path(&repo.name);
            m.file(&path, "0644", content).map(|out| (out, path))
        });
        let (anchor_out, anchor_path) = match anchor {
            Some(Ok((out, path))) => (Some(out), Some(path)),
            Some(Err(why)) => {
                m.warn(format!(
                    "repos: {}: not configured, trust anchor not written: {why}",
                    repo.name
                ));
                continue;
            }
            None => (None, None),
        };
        let dropin = repos::dropin_path(&repo.name, repo.priority);
        match m.file(&dropin, "0644", &repos::render(repo, anchor_path.as_deref())) {
            Ok(out) => {
                kept.push(repo);
                files.push(anchor_out.into_iter().chain([out]).collect());
            }
            Err(why) => m.warn(format!("repos: {}: not configured: {why}", repo.name)),
        }
    }

    let dropped = repos::settle(&kept, &configured);
    for (i, (repo, outs)) in kept.iter().zip(files).enumerate() {
        match dropped.iter().find(|d| d.0 == i) {
            Some((_, why)) => m.warn(format!("repos: {}: not configured: {why}", repo.name)),
            None => m.outputs.extend(outs),
        }
    }
}

/// Outcome of running the rendered sudoers body past `visudo -c`.
pub enum SudoersCheck {
    Valid,
    /// visudo could not be run at all -- absent from the image, typically,
    /// which also means sudo is absent and the drop-in is inert anyway.
    Unchecked(String),
    Invalid(String),
}

/// Validate a sudoers drop-in before it is written (PLAN.md 12 decision 1).
///
/// The seed supplies raw sudoers lines, as `ucd` accepted, so the content is
/// unauthenticated and arbitrary. `visudo -c` is the only real parser for it.
///
/// The file is staged with a restrictive mode and removed straight away:
/// visudo needs a real path, and the body may name accounts an operator would
/// rather not leave lying about.
///
/// Created `O_EXCL|O_NOFOLLOW` at 0600 rather than written with
/// `std::fs::write`. This runs as root, the name is predictable from a pid,
/// and a plain create follows a symlink somebody else planted, truncating
/// whatever it points at. `O_EXCL` also means the mode is right from the first
/// byte rather than one chmod later.
fn check_sudoers(body: &str) -> SudoersCheck {
    use std::io::Write;

    use rustix::fs::{Mode, OFlags};

    let tmp =
        std::env::temp_dir().join(format!("instance-setup-sudoers-{}", crate::atomic::uniq()));
    let Ok(fd) = rustix::fs::open(
        &tmp,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    ) else {
        // Nothing was created, so there is nothing to clean up. With
        // O_EXCL a name that is somehow already taken belongs to somebody
        // else, who should keep it.
        return SudoersCheck::Unchecked("cannot stage a file to check".into());
    };
    if std::fs::File::from(fd).write_all(body.as_bytes()).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return SudoersCheck::Unchecked("cannot stage a file to check".into());
    }

    let result = match std::process::Command::new(visudo())
        .arg("-c")
        .arg("-f")
        .arg(&tmp)
        .output()
    {
        Err(e) => SudoersCheck::Unchecked(format!("visudo: {e}")),
        Ok(out) if out.status.success() => SudoersCheck::Valid,
        Ok(out) => {
            let detail = String::from_utf8_lossy(&out.stderr);
            let detail = detail.trim();
            // visudo echoes the offending line; keep it short and strip the
            // temp path so the message names the user, not a random file.
            SudoersCheck::Invalid(
                detail
                    .replace(&tmp.display().to_string(), "<drop-in>")
                    .lines()
                    .take(2)
                    .collect::<Vec<_>>()
                    .join("; "),
            )
        }
    };

    let _ = std::fs::remove_file(&tmp);
    result
}

/// visudo lives in sbin, which an unprivileged PATH does not carry. Without
/// the fallback every run outside a root shell reported "not validated".
fn visudo() -> &'static str {
    ["/usr/sbin/visudo", "/usr/bin/visudo"]
        .into_iter()
        .find(|p| Path::new(p).exists())
        .unwrap_or("visudo")
}

/// The largest argument `systemd-tmpfiles` will accept, after escaping.
///
/// Measured, not guessed: tmpfiles runs the argument through specifier
/// expansion with a `PATH_MAX`-sized buffer, so 4095 bytes is written and 4096
/// fails the whole line with "Failed to substitute specifiers in argument:
/// File name too long". Checked against systemd 258; the buffer is `PATH_MAX`
/// in every version that has had this code.
///
/// This is a real ceiling on what `tmpfiles.extra` can carry as a sink. A TUF
/// root.json with one key measures under 1KB, so realistic trust anchors fit
/// with room to spare -- but a seed can always supply something bigger, and
/// the failure it would otherwise hit is a line that silently does nothing.
const TMPFILES_ARG_MAX: usize = 4095;

/// A `tmpfiles.d` line creating a file with the given contents.
///
/// `f+` truncates and rewrites an existing file, where plain `f` leaves it
/// alone: the seed is the source of truth on every boot (PLAN.md 5.3). It
/// refreshes only the files the seed still names; [`revoke_stale`] removes
/// the rest.
///
/// `Err` carries a reason for the caller to warn with. Contents that do not
/// fit are the caller's problem to report, because a line dropped here is a
/// file that never appears, and PLAN.md 9 wants that loud.
#[cfg(test)]
fn tmpfiles_file_line(path: &str, mode: &str, contents: &str) -> Result<String, String> {
    tmpfiles_file_line_owned(path, mode, "root", "root", contents)
}

/// As [`tmpfiles_file_line`], for content whose owner the seed chose.
///
/// Only `write_files` needs this. Everything else this file emits is system
/// configuration that belongs to root by definition.
fn tmpfiles_file_line_owned(
    path: &str,
    mode: &str,
    user: &str,
    group: &str,
    contents: &str,
) -> Result<String, String> {
    check_file_fields(path, mode, user, group)?;
    let escaped = escape_tmpfiles(contents);
    if escaped.len() > TMPFILES_ARG_MAX {
        return Err(format!(
            "{} bytes of content exceed the {TMPFILES_ARG_MAX}-byte tmpfiles argument limit",
            escaped.len()
        ));
    }
    Ok(format!("f+ {path} {mode} {user} {group} - {escaped}\n"))
}

/// The checks every file output passes, whichever form it takes. Offline has
/// no tmpfiles line to break, but a mode, owner or path that live mode would
/// refuse is refused there too, so the two modes accept the same seeds.
fn check_file_fields(path: &str, mode: &str, user: &str, group: &str) -> Result<(), String> {
    // Everything before the argument is a whitespace-separated *field*, and
    // no escaping exists for those. The parser refuses a seed that would put
    // whitespace or a newline in one, and this is the same check at the point
    // the line is actually rendered: a second keyword mapping to a path built
    // from seed text should not be able to reintroduce the injection.
    for (what, field) in [
        ("path", path),
        ("mode", mode),
        ("user", user),
        ("group", group),
    ] {
        if !is_single_tmpfiles_field(field) {
            return Err(format!("{what} {field:?} is not a single tmpfiles field"));
        }
    }
    if !is_literal_tmpfiles_path(path) {
        return Err(format!("path {path:?} contains a tmpfiles quote, escape or specifier"));
    }
    // `0999` is digits, is not a mode, and costs the whole line. The parser
    // refuses it for `write_files`; enforcing it here means a keyword added
    // later cannot render one past this point either.
    if !cloud_config::is_octal_mode(mode) {
        return Err(format!("mode {mode:?} is not three or four octal digits"));
    }
    Ok(())
}

/// Whether `s` can stand as one whitespace-separated field of a tmpfiles
/// line. Fields have no escaping at all: a space shifts every later field
/// along by one, and a newline ends the line outright and leaves the rest
/// standing as a directive of its own. The parser refuses seed text that
/// would break this and [`tmpfiles_file_line_owned`] refuses it again at the
/// point the line is rendered, so both call one rule rather than two copies.
pub fn is_single_tmpfiles_field(s: &str) -> bool {
    !s.is_empty() && !s.chars().any(|c| c.is_ascii_whitespace() || c.is_control())
}

/// tmpfiles unquotes, C-unescapes and specifier-expands the path field, so
/// `%H` or `\x41` would name a different file than offline mode writes, and a
/// quote fails the line. Refused rather than escaped: no real path needs them.
pub fn is_literal_tmpfiles_path(s: &str) -> bool {
    is_single_tmpfiles_field(s) && !s.contains(['%', '\\', '"', '\''])
}

/// Escape file contents for a `tmpfiles.d` argument field.
///
/// Two separate decoders run over this field and both have to be satisfied:
///
/// - systemd-tmpfiles decodes C-style escapes, so a literal backslash has to
///   be doubled or it silently becomes something else. Order matters:
///   backslash first, or the escapes introduced below get re-escaped.
/// - It then runs **specifier expansion**, where `%` introduces a specifier.
///   An unknown one does not warn: the line is dropped, `systemd-tmpfiles`
///   still exits 0, and no file appears. Verified against systemd 258 with a
///   sudoers body containing `%wheel`, which is entirely ordinary syntax.
///   `%%` is the literal.
fn escape_tmpfiles(s: &str) -> String {
    let escaped = s
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\t', "\\t")
        .replace('\r', "\\r")
        .replace('%', "%%");
    // tmpfiles trims the argument and reads a bare `-` as no argument.
    if escaped == "-" {
        return "\\x2d".into();
    }
    let body = escaped.trim_matches(' ');
    if body.is_empty() {
        return "\\x20".repeat(escaped.len());
    }
    let lead = escaped.len() - escaped.trim_start_matches(' ').len();
    let trail = escaped.len() - escaped.trim_end_matches(' ').len();
    format!("{}{body}{}", "\\x20".repeat(lead), "\\x20".repeat(trail))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interpret::cloud_config::CloudConfig;

    fn map_str(s: &str) -> Mapped {
        // A root with no /etc/passwd: allocation starts clean at 1000, which
        // is the locked-root image this exists for.
        map(
            &CloudConfig::parse(s).expect("parse"),
            Path::new("/nonexistent"),
            Target::Live,
        )
    }

    fn credentials(m: &Mapped) -> Vec<(&str, &str)> {
        m.outputs
            .iter()
            .filter_map(|o| match o {
                Output::Credential { name, value } => Some((name.as_str(), value.as_str())),
                _ => None,
            })
            .collect()
    }

    fn tmpfiles(m: &Mapped) -> Vec<&str> {
        m.outputs
            .iter()
            .filter_map(|o| match o {
                Output::Tmpfiles(l) => Some(l.as_str()),
                _ => None,
            })
            .collect()
    }

    fn commands(m: &Mapped) -> Vec<&Vec<String>> {
        m.outputs
            .iter()
            .filter_map(|o| match o {
                Output::Command(c) => Some(c),
                _ => None,
            })
            .collect()
    }

    /// A user becomes a user record *and* the group its gid points at. A
    /// record whose gid names no group loads fine and then owns nothing.
    #[test]
    fn a_user_becomes_a_user_record_and_its_own_group() {
        let m = map_str("users:\n  - name: op\n");
        let creds = credentials(&m);
        assert_eq!(creds.len(), 2);
        let names: Vec<&str> = creds.iter().map(|c| c.0).collect();
        assert!(names.contains(&"userdb.user.op"), "{names:?}");
        assert!(names.contains(&"userdb.group.op"), "{names:?}");

        let user = creds
            .iter()
            .find(|c| c.0 == "userdb.user.op")
            .expect("user")
            .1;
        assert!(user.contains("\"userName\": \"op\""), "{user}");
        // userdbctl rejects a record with no uid, and one rejection fails the
        // whole load. Allocation starts at 1000 on a clean image.
        assert!(user.contains("\"uid\": 1000"), "{user}");
        assert!(user.contains("\"gid\": 1000"), "{user}");
    }

    #[test]
    fn a_seed_supplied_uid_wins_and_is_not_reallocated() {
        let m = map_str("users:\n  - name: a\n    uid: 1000\n  - name: b\n");
        let creds = credentials(&m);
        let a = creds.iter().find(|c| c.0 == "userdb.user.a").expect("a").1;
        let b = creds.iter().find(|c| c.0 == "userdb.user.b").expect("b").1;
        assert!(a.contains("\"uid\": 1000"), "{a}");
        // b must not collide with a's explicit 1000.
        assert!(!b.contains("\"uid\": 1000"), "{b}");
    }

    /// A second run over a root that already carries the account -- the next
    /// boot after load-credentials, or a re-bake -- produces the same ids, and
    /// a new account does not take the old one's.
    #[test]
    fn an_account_the_target_already_has_keeps_its_ids() {
        let s = crate::testutil::Scratch::new("rerun");
        s.write(
            "etc/userdb/op.user",
            br#"{"userName":"op","uid":1000,"gid":1000}"#,
        );
        s.write("etc/userdb/op.group", br#"{"groupName":"op","gid":1000}"#);
        let cfg = CloudConfig::parse("users:\n  - name: new\n  - name: op\n    uid: 1000\n")
            .expect("parse");
        let m = map(&cfg, s.dir(), Target::Live);
        assert!(m.warnings.is_empty(), "{:?}", m.warnings);
        let creds = credentials(&m);
        let op = creds
            .iter()
            .find(|c| c.0 == "userdb.user.op")
            .expect("op")
            .1;
        let new = creds
            .iter()
            .find(|c| c.0 == "userdb.user.new")
            .expect("new")
            .1;
        assert!(op.contains("\"gid\": 1000"), "{op}");
        assert!(new.contains("\"uid\": 1001"), "{new}");
    }

    #[test]
    fn a_user_gid_naming_a_group_in_use_is_not_a_collision() {
        let s = crate::testutil::Scratch::new("usergid");
        s.group("users:x:100:\n");
        let cfg = CloudConfig::parse(
            "users:\n  - name: a\n    uid: 1000\n    gid: 1000\n  - name: b\n    gid: 100\n",
        )
        .expect("parse");
        let m = map(&cfg, s.dir(), Target::Live);
        assert!(m.warnings.is_empty(), "{:?}", m.warnings);

        s.passwd("x:x:1000:1000::/:/bin/sh\n");
        let m = map(&cfg, s.dir(), Target::Live);
        assert_eq!(m.warnings.len(), 1, "{:?}", m.warnings);
        assert!(m.warnings[0].starts_with("uid 1000"), "{:?}", m.warnings);
    }

    /// A user naming a group the seed also defines shares that group's gid
    /// rather than getting a private one.
    #[test]
    fn a_named_primary_group_supplies_the_gid() {
        let m = map_str("groups:\n  - devs\nusers:\n  - name: op\n    primary-group: devs\n");
        let creds = credentials(&m);
        let devs = creds
            .iter()
            .find(|c| c.0 == "userdb.group.devs")
            .expect("devs")
            .1;
        let op = creds
            .iter()
            .find(|c| c.0 == "userdb.user.op")
            .expect("op")
            .1;
        let gid: u32 = serde_json::from_str::<serde_json::Value>(devs).expect("json")["gid"]
            .as_u64()
            .expect("gid") as u32;
        assert!(op.contains(&format!("\"gid\": {gid}")), "{op}");
        // and no private group was minted for the user
        assert!(!creds.iter().any(|c| c.0 == "userdb.group.op"));
    }

    #[test]
    fn groups_become_group_credentials() {
        let m = map_str("groups:\n  - devs: [alice]\n");
        let creds = credentials(&m);
        assert_eq!(creds[0].0, "userdb.group.devs");
        assert!(creds[0].1.contains("\"groupName\": \"devs\""));
        assert!(creds[0].1.contains("\"gid\": 1000"), "{}", creds[0].1);
    }

    /// PLAN.md 12 decision 1: nothing unless the seed asks.
    #[test]
    fn a_written_file_becomes_a_tmpfiles_line_with_its_own_mode_and_owner() {
        let m = map_str(
            "write_files:\n  - path: /etc/gdm/custom.conf\n    \
             content: \"[daemon]\\nAutomaticLogin=live-usb-user\\n\"\n    \
             permissions: \"0644\"\n",
        );
        let t = tmpfiles(&m);
        assert_eq!(t.len(), 1, "{t:?}");
        assert!(
            t[0].starts_with("f+ /etc/gdm/custom.conf 0644 root root - "),
            "{}",
            t[0]
        );
        // Newlines escaped, not literal: a raw newline ends the tmpfiles line
        // and the rest of the file becomes a second, malformed directive.
        assert!(
            t[0].contains("[daemon]\\nAutomaticLogin=live-usb-user"),
            "{}",
            t[0]
        );
        assert_eq!(
            t[0].matches('\n').count(),
            1,
            "content leaked a real newline"
        );
    }

    #[test]
    fn an_owner_reaches_the_line_and_a_bare_name_means_user_and_group() {
        let m = map_str(
            "write_files:\n  - path: /home/u/.config/x\n    content: hi\n    \
             owner: live-usb-user\n    permissions: \"0600\"\n",
        );
        let t = tmpfiles(&m);
        assert!(
            t[0].starts_with("f+ /home/u/.config/x 0600 live-usb-user live-usb-user - "),
            "{}",
            t[0]
        );

        let m = map_str("write_files:\n  - path: /a\n    content: hi\n    owner: alice:staff\n");
        assert!(
            tmpfiles(&m)[0].contains(" alice staff - "),
            "{:?}",
            tmpfiles(&m)
        );
    }

    #[test]
    fn a_seed_cannot_write_outside_the_tree_it_was_pointed_at() {
        // f+ follows the path as given, so these have to die at parse time.
        for bad in ["../../etc/shadow", "etc/passwd", "/etc/../../root/.ssh/x"] {
            let m = map_str(&format!("write_files:\n  - path: {bad}\n    content: x\n"));
            assert!(tmpfiles(&m).is_empty(), "{bad} was written");
            assert!(!m.warnings.is_empty(), "{bad} was refused silently");
        }
    }

    #[test]
    fn a_key_that_would_change_the_content_is_refused_not_ignored() {
        // Honouring the entry while dropping the key writes something the seed
        // did not ask for, which is worse than writing nothing.
        for key in ["encoding: b64", "append: true", "defer: true"] {
            let m = map_str(&format!(
                "write_files:\n  - path: /a\n    content: x\n    {key}\n"
            ));
            assert!(tmpfiles(&m).is_empty(), "{key} was honoured anyway");
            assert!(
                m.warnings.iter().any(|w| w.contains("not implemented")),
                "{key}: {:?}",
                m.warnings
            );
        }
    }

    #[test]
    fn one_bad_entry_does_not_take_the_others_with_it() {
        let m = map_str(
            "write_files:\n  - path: relative\n    content: x\n  \
             - path: /etc/good.conf\n    content: y\n",
        );
        let t = tmpfiles(&m);
        assert_eq!(t.len(), 1, "{t:?}");
        assert!(t[0].contains("/etc/good.conf"), "{}", t[0]);
        assert!(!m.warnings.is_empty());
    }

    #[test]
    fn content_over_the_tmpfiles_limit_is_warned_about_rather_than_truncated() {
        let big = "a".repeat(TMPFILES_ARG_MAX + 1);
        let m = map_str(&format!("write_files:\n  - path: /a\n    content: {big}\n"));
        assert!(tmpfiles(&m).is_empty());
        assert!(
            m.warnings.iter().any(|w| w.contains("exceed")),
            "{:?}",
            m.warnings
        );
    }

    #[test]
    fn no_sudo_keyword_means_no_sudoers_file() {
        let m = map_str("users:\n  - name: op\n");
        assert!(tmpfiles(&m).is_empty());
    }

    /// And when it does ask, the account name is prepended, as ucd did.
    #[test]
    fn sudo_prepends_the_account_name() {
        let m = map_str("users:\n  - name: op\n    sudo: ALL=(ALL) NOPASSWD:ALL\n");
        let t = tmpfiles(&m);
        assert_eq!(t.len(), 1);
        assert!(
            t[0].starts_with("f+ /etc/sudoers.d/50-instance-setup-op 0440 root root - "),
            "{}",
            t[0]
        );
        assert!(t[0].contains("op ALL=(ALL) NOPASSWD:ALL"), "{}", t[0]);
    }

    /// A sudoers file readable by anyone but root is refused by sudo itself.
    #[test]
    fn the_sudoers_drop_in_is_0440() {
        let m = map_str("users:\n  - name: op\n    sudo: ALL=(ALL) ALL\n");
        assert!(tmpfiles(&m)[0].contains(" 0440 "), "{}", tmpfiles(&m)[0]);
    }

    /// Newlines must not end the tmpfiles line early; if they did, the rest of
    /// the sudoers body would be parsed as further tmpfiles directives.
    #[test]
    fn tmpfiles_contents_are_escaped_and_stay_one_line() {
        // Real sudoers syntax: with visudo present the check would otherwise
        // reject the body and there would be no line to assert about.
        let m = map_str(
            "users:\n  - name: op\n    sudo: [\"ALL=(ALL) NOPASSWD:ALL\", \"ALL=(ALL) NOPASSWD:/bin/ls\"]\n",
        );
        let t = tmpfiles(&m);
        assert_eq!(t.len(), 1, "{:?}", m.warnings);
        let line = t[0];
        assert_eq!(
            line.matches('\n').count(),
            1,
            "must be a single line: {line}"
        );
        assert!(line.contains("\\n"), "newlines must be escaped: {line}");
    }

    fn have_visudo() -> bool {
        std::process::Command::new(visudo())
            .arg("-h")
            .output()
            .is_ok()
    }

    /// PLAN.md 12 decision 1: raw sudoers lines, validated with visudo -c.
    /// A drop-in that would break sudo for every account must not be written.
    #[test]
    fn a_malformed_sudoers_line_is_rejected_and_nothing_is_written() {
        if !have_visudo() {
            eprintln!("skip: visudo not installed");
            return;
        }
        let m = map_str("users:\n  - name: op\n    sudo: \"this is not sudoers syntax\"\n");
        assert!(tmpfiles(&m).is_empty(), "{:?}", tmpfiles(&m));
        assert!(
            m.warnings.iter().any(|w| w.contains("rejected by visudo")),
            "{:?}",
            m.warnings
        );
        // The user record is still written: losing the escalation is bad,
        // losing the account is worse.
        assert!(credentials(&m).iter().any(|c| c.0 == "userdb.user.op"));
    }

    #[test]
    fn a_valid_sudoers_line_passes_the_check() {
        if !have_visudo() {
            eprintln!("skip: visudo not installed");
            return;
        }
        let m = map_str("users:\n  - name: op\n    sudo: ALL=(ALL) NOPASSWD:ALL\n");
        assert_eq!(tmpfiles(&m).len(), 1, "{:?}", m.warnings);
        assert!(
            !m.warnings.iter().any(|w| w.contains("visudo")),
            "{:?}",
            m.warnings
        );
    }

    /// An image with no visudo warns and proceeds rather than refusing to
    /// provision -- no visudo means no sudo, so the drop-in is inert anyway.
    #[test]
    fn a_missing_visudo_is_reported_not_fatal() {
        match check_sudoers("op ALL=(ALL) ALL\n") {
            SudoersCheck::Valid | SudoersCheck::Invalid(_) => assert!(have_visudo()),
            SudoersCheck::Unchecked(why) => assert!(!why.is_empty()),
        }
    }

    #[test]
    fn backslashes_are_escaped_before_the_escapes_are_introduced() {
        assert_eq!(escape_tmpfiles("a\\b\nc"), "a\\\\b\\nc");
    }

    /// systemd-tmpfiles expands `%` specifiers in the argument, and an unknown
    /// one drops the line while still exiting 0 -- no file, no error. Ordinary
    /// sudoers uses `%group`, so this is reachable from the `sudo` keyword.
    /// Verified against systemd 258.
    #[test]
    fn percent_is_escaped_because_tmpfiles_expands_specifiers() {
        assert_eq!(escape_tmpfiles("%wheel ALL"), "%%wheel ALL");
        assert_eq!(escape_tmpfiles("100%"), "100%%");
        // and the backslash pass must not double-escape it
        assert_eq!(escape_tmpfiles("\\%"), "\\\\%%");
    }

    #[test]
    fn edge_spaces_and_a_bare_dash_survive_tmpfiles_parsing() {
        assert_eq!(escape_tmpfiles("  a b "), "\\x20\\x20a b\\x20");
        assert_eq!(escape_tmpfiles("   "), "\\x20\\x20\\x20");
        assert_eq!(escape_tmpfiles("-"), "\\x2d");
        assert_eq!(escape_tmpfiles("--"), "--");
        assert_eq!(escape_tmpfiles(" \n"), "\\x20\\n");
    }

    /// A line whose argument exceeds the limit is dropped by tmpfiles with no
    /// file and no error, so it has to be caught here or it is invisible.
    #[test]
    fn oversized_contents_are_refused_rather_than_silently_dropped() {
        assert!(tmpfiles_file_line("/etc/x", "0644", &"a".repeat(TMPFILES_ARG_MAX)).is_ok());
        let err = tmpfiles_file_line("/etc/x", "0644", &"a".repeat(TMPFILES_ARG_MAX + 1))
            .expect_err("must refuse");
        assert!(err.contains("exceed"), "{err}");
        // Escaping counts toward the limit: these expand to two bytes each.
        assert!(tmpfiles_file_line("/etc/x", "0644", &"%".repeat(2049)).is_err());
    }

    fn repo_seed(extra: &str) -> String {
        format!(
            "repos:\n  - name: Base\n    url: http://repo:8082/Base\n    tuf_root: '{{\"signed\":{{}}}}'\n{extra}"
        )
    }

    /// The whole point: a seed becomes a drop-in and an anchor, at the paths
    /// pkg-repos.d(5) specifies, with the drop-in naming the anchor it wrote.
    #[test]
    fn a_repo_becomes_a_drop_in_and_an_anchor() {
        let m = map_str(&repo_seed("    priority: 10\n"));
        assert!(m.warnings.is_empty(), "{:?}", m.warnings);
        let t = tmpfiles(&m);
        assert_eq!(t.len(), 2, "{t:?}");

        let anchor = t
            .iter()
            .find(|l| l.starts_with("f+ /etc/pkg/base.root.json "))
            .expect("anchor");
        assert!(anchor.contains(r#"{"signed":{}}"#), "{anchor}");

        let dropin = t
            .iter()
            .find(|l| l.starts_with("f+ /etc/pkg/repos.d/10-base.toml "))
            .expect("drop-in");
        // Quotes need no tmpfiles escaping: the argument is the rest of the
        // line, so only newlines, backslashes and `%` have to be encoded.
        assert!(dropin.contains(r#"name = "Base""#), "{dropin}");
        assert!(
            dropin.contains(r#"tuf_root = "/etc/pkg/base.root.json""#),
            "{dropin}"
        );
        assert!(dropin.contains("priority = 10"), "{dropin}");
    }

    /// pkg-repos.d(5) EXACTLY ONE OF url OR path, and url without an anchor.
    /// Each is a load-time error in pkg that refuses every later command, so
    /// none of them may be written through.
    #[test]
    fn the_man_pages_hard_errors_are_refused_before_they_are_written() {
        for (seed, expect) in [
            ("repos:\n  - name: Base\n", "exactly one of url or path"),
            (
                "repos:\n  - name: Base\n    url: http://r/B\n    path: /srv/b\n",
                "mutually exclusive",
            ),
            (
                "repos:\n  - name: Base\n    url: http://r/B\n",
                "url requires tuf_root",
            ),
            (
                "repos:\n  - name: Base\n    path: /srv/b\n    tuf_root: '{}'\n",
                "meaningless with path",
            ),
        ] {
            let m = map_str(seed);
            assert!(tmpfiles(&m).is_empty(), "{seed}: wrote {:?}", tmpfiles(&m));
            assert!(
                m.warnings.iter().any(|w| w.contains(expect)),
                "{seed}: {:?}",
                m.warnings
            );
        }
    }

    /// A dangling consume edge refuses every later pkg command, for every
    /// repository. Dropping the offender keeps the rest usable.
    #[test]
    fn a_dangling_consume_edge_is_refused_and_the_rest_survive() {
        let m = map_str(&repo_seed(
            "  - name: Common\n    url: http://repo:8082/Common\n    tuf_root: '{}'\n    consumes: [Nowhere]\n",
        ));
        let t = tmpfiles(&m);
        assert!(t.iter().any(|l| l.contains("00-base.toml")), "{t:?}");
        assert!(!t.iter().any(|l| l.contains("common.toml")), "{t:?}");
        assert!(
            m.warnings.iter().any(|w| w.contains("dangling consume")),
            "{:?}",
            m.warnings
        );
    }

    /// An edge onto a repository defined later in the same seed is fine: pkg
    /// reads the whole directory before resolving the chain.
    #[test]
    fn a_consume_edge_within_the_seed_resolves_in_either_order() {
        let m = map_str(
            "repos:\n  - name: Common\n    url: http://r/C\n    tuf_root: '{}'\n    consumes: [Base]\n  - name: Base\n    url: http://r/B\n    tuf_root: '{}'\n",
        );
        assert!(m.warnings.is_empty(), "{:?}", m.warnings);
        assert_eq!(tmpfiles(&m).len(), 4, "{:?}", tmpfiles(&m));
    }

    /// The seed is unauthenticated and the name becomes a path. A name that
    /// escapes /etc/pkg must never reach a tmpfiles line.
    #[test]
    fn a_traversing_repo_name_never_reaches_a_tmpfiles_line() {
        let m = map_str(
            "repos:\n  - name: ../../etc/cron.d/x\n    url: http://r/B\n    tuf_root: '{}'\n",
        );
        assert!(tmpfiles(&m).is_empty(), "{:?}", tmpfiles(&m));
        assert!(
            m.warnings.iter().any(|w| w.contains("name must be")),
            "{:?}",
            m.warnings
        );
    }

    /// Two drop-ins carrying the same name are refused by pkg, so the second
    /// one is dropped rather than written.
    #[test]
    fn a_duplicate_repo_name_is_refused() {
        let m = map_str(&repo_seed(
            "  - name: Base\n    url: http://other/B\n    tuf_root: '{}'\n    priority: 5\n",
        ));
        let t = tmpfiles(&m);
        assert!(!t.iter().any(|l| l.contains("05-base.toml")), "{t:?}");
        assert!(
            m.warnings.iter().any(|w| w.contains("already in the seed")),
            "{:?}",
            m.warnings
        );
    }

    /// Every refusal used to be decided before the others: a consumer of a
    /// repo dropped later, or of a disabled one, was written, and pkg then
    /// refused every command over the dangling edge.
    #[test]
    fn a_consumer_of_a_repo_pkg_will_not_load_is_dropped() {
        for provider in [
            "  - name: A\n    url: http://x/A\n",
            "  - name: A\n    path: /srv/a\n    enabled: false\n",
        ] {
            let m = map_str(&format!(
                "repos:\n{provider}  - name: B\n    path: /srv/b\n    consumes: [A]\n"
            ));
            assert!(!tmpfiles(&m).iter().any(|l| l.contains("-b.toml")), "{provider}");
            assert!(m.warnings.iter().any(|w| w.contains("B: not configured: consumes")));
        }
        let m = map_str(
            "repos:\n  - name: A\n    path: /srv/a\n    consumes: [B]\n  - name: B\n    path: /srv/b\n    consumes: [A]\n",
        );
        assert!(tmpfiles(&m).is_empty(), "{:?}", tmpfiles(&m));
        assert_eq!(m.warnings.len(), 2, "{:?}", m.warnings);
    }

    #[test]
    fn a_seed_repo_already_configured_at_another_priority_is_refused() {
        let s = crate::testutil::Scratch::new("map-repos");
        s.write(
            "etc/pkg/repos.d/10-base.toml",
            b"name = \"Base\"\npath = \"/srv/base\"\n",
        );
        let at = |prio: u32| {
            map(
                &CloudConfig::parse(&format!(
                    "repos:\n  - name: Base\n    path: /srv/b\n    priority: {prio}\n"
                ))
                .expect("parse"),
                s.dir(),
                Target::Live,
            )
        };
        let m = at(20);
        assert!(tmpfiles(&m).is_empty(), "{:?}", tmpfiles(&m));
        assert!(m.warnings[0].contains("10-base.toml already configures it"), "{:?}", m.warnings);
        let m = at(10);
        assert!(m.warnings.is_empty(), "{:?}", m.warnings);
        assert!(tmpfiles(&m)[0].starts_with("f+ /etc/pkg/repos.d/10-base.toml "));
    }

    /// Removing a grant from the seed must remove it from the machine, or
    /// the account keeps root for good. A visudo-rejected body revokes too.
    #[test]
    fn a_grant_the_seed_no_longer_makes_is_removed() {
        let s = crate::testutil::Scratch::new("map-revoke");
        s.write("etc/sudoers.d/50-instance-setup-op", b"op ALL=(ALL) ALL\n");
        s.write("etc/sudoers.d/50-instance-setup-keep", b"keep ALL=(ALL) ALL\n");
        s.write("etc/sudoers.d/10-image", b"%wheel ALL=(ALL) ALL\n");
        let old = cloud_config::Repo {
            name: "Old".into(),
            path: Some("/srv/old".into()),
            ..cloud_config::Repo::default()
        };
        s.write("etc/pkg/repos.d/10-old.toml", repos::render(&old, None).as_bytes());
        s.write("etc/pkg/repos.d/10-image.toml", b"name = \"Image\"\npath = \"/srv\"\n");
        let seed = "users:\n  - name: op\n  - name: keep\n    sudo: ALL=(ALL) ALL\n";
        let m = map(&CloudConfig::parse(seed).expect("parse"), s.dir(), Target::Live);
        let r: Vec<&str> = tmpfiles(&m)
            .into_iter()
            .filter(|l| l.starts_with("r "))
            .collect();
        assert_eq!(
            r,
            [
                "r /etc/pkg/repos.d/10-old.toml\n",
                "r /etc/sudoers.d/50-instance-setup-op\n"
            ]
        );
        assert_eq!(m.warnings.len(), 2, "{:?}", m.warnings);
        let offline = map(&CloudConfig::parse(seed).expect("parse"), s.dir(), Target::Offline);
        assert!(offline.warnings.is_empty(), "{:?}", offline.warnings);
    }

    /// An earlier run's drop-in at the old priority is revoked, not a
    /// duplicate that refuses the new one.
    #[test]
    fn moving_a_seeded_repo_to_a_new_priority_replaces_it() {
        let s = crate::testutil::Scratch::new("map-move");
        let base = cloud_config::Repo {
            name: "Base".into(),
            path: Some("/srv/b".into()),
            priority: 10,
            ..cloud_config::Repo::default()
        };
        s.write("etc/pkg/repos.d/10-base.toml", repos::render(&base, None).as_bytes());
        let m = map(
            &CloudConfig::parse("repos:\n  - name: Base\n    path: /srv/b\n    priority: 20\n")
                .expect("parse"),
            s.dir(),
            Target::Live,
        );
        let t = tmpfiles(&m);
        assert!(t[0].starts_with("f+ /etc/pkg/repos.d/20-base.toml "), "{t:?}");
        assert_eq!(t[1], "r /etc/pkg/repos.d/10-base.toml\n");
    }

    /// A local repository needs no anchor, and emitting one would be an error.
    #[test]
    fn a_path_repo_writes_one_file_and_no_anchor() {
        let m = map_str("repos:\n  - name: Mirror\n    path: /srv/mirror\n    priority: 30\n");
        let t = tmpfiles(&m);
        assert_eq!(t.len(), 1, "{t:?}");
        assert!(
            t[0].starts_with("f+ /etc/pkg/repos.d/30-mirror.toml "),
            "{}",
            t[0]
        );
        assert!(!t[0].contains("tuf_root"), "{}", t[0]);
    }

    /// pkg-repos.d(5): "Unknown keys are an error." A typo must not become a
    /// machine that cannot install anything.
    #[test]
    fn an_unknown_repo_key_is_an_error_for_that_repo_only() {
        let m = map_str(&repo_seed(
            "  - name: Common\n    url: http://r/C\n    tuf_root: '{}'\n    gpgcheck: true\n",
        ));
        assert!(
            m.warnings.iter().any(|w| w.contains("unknown key")),
            "{:?}",
            m.warnings
        );
        // Base still landed.
        assert!(tmpfiles(&m).iter().any(|l| l.contains("00-base.toml")));
    }

    /// An anchor too large for the tmpfiles argument field leaves no drop-in
    /// pointing at a file that was never written.
    #[test]
    fn an_oversized_anchor_drops_the_repo_not_just_the_anchor() {
        let big = "x".repeat(TMPFILES_ARG_MAX + 1);
        let m = map_str(&format!(
            "repos:\n  - name: Base\n    url: http://r/B\n    tuf_root: '{big}'\n"
        ));
        assert!(
            !tmpfiles(&m).iter().any(|l| l.contains(".toml")),
            "{:?}",
            tmpfiles(&m)
        );
        assert!(
            m.warnings.iter().any(|w| w.contains("trust anchor")),
            "{:?}",
            m.warnings
        );
    }

    #[test]
    fn no_repos_keyword_writes_nothing() {
        let m = map_str("hostname: h\n");
        assert!(!tmpfiles(&m).iter().any(|l| l.contains("/etc/pkg")));
    }

    /// DESIGN.md 6: the file alone is wrong on this boot, the command alone
    /// does not survive a reboot. Both, or the keyword is broken.
    #[test]
    fn hostname_emits_both_a_file_and_a_command() {
        let m = map_str("hostname: web-01\n");
        let t = tmpfiles(&m);
        assert_eq!(t.len(), 1);
        assert!(
            t[0].starts_with("f+ /etc/hostname 0644 root root - web-01"),
            "{}",
            t[0]
        );
        let c = commands(&m);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0], &vec!["/usr/bin/hostnamectl", "hostname", "web-01"]);
    }

    fn map_offline(s: &str) -> Mapped {
        map(
            &CloudConfig::parse(s).expect("parse"),
            Path::new("/nonexistent"),
            Target::Offline,
        )
    }

    fn files(m: &Mapped) -> Vec<(&str, u32, &str)> {
        m.outputs
            .iter()
            .filter_map(|o| match o {
                Output::File {
                    path,
                    mode,
                    content,
                    ..
                } => Some((path.as_str(), *mode, content.as_str())),
                _ => None,
            })
            .collect()
    }

    /// Offline there is no boot to apply a tmpfiles line or run hostnamectl
    /// on: the file is the whole of it.
    #[test]
    fn offline_hostname_is_a_file_and_no_command() {
        let m = map_offline("hostname: web-01\n");
        assert!(tmpfiles(&m).is_empty());
        assert!(commands(&m).is_empty());
        assert_eq!(files(&m), vec![("/etc/hostname", 0o644, "web-01\n")]);
    }

    /// The 4095-byte ceiling is tmpfiles' (3.4), and offline writes no
    /// tmpfiles line. The field checks still hold, so both modes refuse the
    /// same seeds.
    #[test]
    fn offline_files_skip_the_tmpfiles_ceiling_but_not_the_field_checks() {
        let big = "a".repeat(TMPFILES_ARG_MAX + 1);
        let m = map_offline(&format!(
            "write_files:\n  - path: /etc/big\n    content: {big}\n"
        ));
        assert!(m.warnings.is_empty(), "{:?}", m.warnings);
        assert_eq!(files(&m)[0].2, big);

        let m = map_offline("write_files:\n  - path: /etc/x\n    content: x\n    owner: 'a b'\n");
        assert!(files(&m).is_empty());
    }

    /// Live ignores these keys without a word; offline cannot, because each
    /// asks for something the bake would then silently not do.
    #[test]
    fn offline_reports_keys_live_mode_ignores() {
        let seed = "users:\n  - name: op\n    no_create_home: true\n";
        assert!(map_str(seed).warnings.is_empty());
        let m = map_offline(seed);
        assert_eq!(m.warnings.len(), 1, "{:?}", m.warnings);
        assert!(m.warnings[0].contains("no_create_home"), "{:?}", m.warnings);
    }

    #[test]
    fn a_hostname_with_shell_metacharacters_never_reaches_argv() {
        let m = map_str("hostname: \"a; rm -rf /\"\n");
        assert!(commands(&m).is_empty());
        assert!(m.outputs.is_empty());
    }

    /// The per-user group used to be emitted as a second credential of the
    /// same name, which replaced the seed's group and its members.
    #[test]
    fn a_seed_group_named_like_a_user_is_that_users_group() {
        let m = map_str("groups:\n  - op: [alice]\nusers:\n  - name: op\n");
        let creds = credentials(&m);
        let groups: Vec<&str> = creds
            .iter()
            .filter(|c| c.0 == "userdb.group.op")
            .map(|c| c.1)
            .collect();
        assert_eq!(groups.len(), 1, "{groups:?}");
        assert!(groups[0].contains("alice"), "{}", groups[0]);
        let user = creds.iter().find(|c| c.0 == "userdb.user.op").expect("op").1;
        assert!(user.contains("\"gid\": 1000"), "{user}");
        assert!(user.contains("\"uid\": 1001"), "{user}");
    }

    #[test]
    fn top_level_keys_go_to_the_first_user_only() {
        let m = map_str(
            "ssh_authorized_keys:\n  - ssh-ed25519 TOP\nusers:\n  - name: a\n  - name: b\n",
        );
        let creds = credentials(&m);
        let a = creds.iter().find(|c| c.0 == "userdb.user.a").expect("a").1;
        let b = creds.iter().find(|c| c.0 == "userdb.user.b").expect("b").1;
        assert!(a.contains("ssh-ed25519 TOP"), "{a}");
        assert!(!b.contains("ssh-ed25519 TOP"), "{b}");
    }

    #[test]
    fn keys_with_no_user_warn_rather_than_vanishing() {
        let m = map_str("ssh_authorized_keys:\n  - ssh-ed25519 TOP\n");
        assert!(m.outputs.is_empty());
        assert!(
            m.warnings.iter().any(|w| w.contains("no users to attach")),
            "{:?}",
            m.warnings
        );
    }

    #[test]
    fn parser_warnings_are_carried_through() {
        let m = map_str("nonsense_key: 1\n");
        assert!(
            m.warnings.iter().any(|w| w.contains("unknown keyword")),
            "{:?}",
            m.warnings
        );
    }

    /// The fields before the argument have no escaping of any kind, so the
    /// renderer refuses one that is not a single field. The parser refuses
    /// these too; this is the guard at the point the line is built, so a
    /// keyword added later cannot reintroduce the injection.
    #[test]
    fn a_field_that_is_not_one_tmpfiles_field_is_refused() {
        assert!(tmpfiles_file_line("/etc/a b", "0644", "x").is_err());
        assert!(
            tmpfiles_file_line(
                "/etc/a\nf+ /etc/cron.d/x 0755 root root - evil",
                "0644",
                "x"
            )
            .is_err()
        );
        assert!(tmpfiles_file_line_owned("/etc/a", "0644", "ro ot", "root", "x").is_err());
        assert!(tmpfiles_file_line_owned("/etc/a", "0644", "root", "", "x").is_err());
        assert!(tmpfiles_file_line("/etc/a", "0644", "x").is_ok());
        for path in ["/etc/%H", "/etc/\\x41", "/etc/\"a\"", "/etc/'a'"] {
            assert!(tmpfiles_file_line(path, "0644", "x").is_err(), "{path}");
            assert!(map_offline_file_refused(path), "{path}");
        }
    }

    fn map_offline_file_refused(path: &str) -> bool {
        let m = Mapped {
            target: Target::Offline,
            ..Mapped::default()
        };
        m.file(path, "0644", "x").is_err()
    }

    /// The drop-in filename is lowercased, so two names differing only in
    /// case land on the same file. The second one has to be refused as the
    /// duplicate it becomes.
    #[test]
    fn repo_names_differing_only_in_case_are_a_duplicate() {
        let m = map_str(&repo_seed(
            "  - name: BASE\n    url: http://other/B\n    tuf_root: '{}'\n",
        ));
        let t = tmpfiles(&m);
        assert_eq!(t.len(), 2, "{t:?}");
        assert!(
            m.warnings.iter().any(|w| w.contains("already in the seed")),
            "{:?}",
            m.warnings
        );
    }

    /// Sharing a uid with an account the image already has is honoured and
    /// reported. Silently sharing it is how two accounts come to own each
    /// other's files.
    #[test]
    fn a_seed_id_the_image_already_uses_is_warned_about() {
        let s = Scratch::new("taken");
        std::fs::create_dir_all(s.0.join("etc")).expect("mkdir");
        std::fs::write(
            s.0.join("etc/passwd"),
            "build:x:1000:1000::/home/build:/bin/sh\n",
        )
        .expect("write");

        let cfg = CloudConfig::parse("users:\n  - name: op\n    uid: 1000\n").expect("parse");
        let m = map(&cfg, &s.0, Target::Live);
        assert!(
            m.warnings
                .iter()
                .any(|w| w.contains("uid 1000") && w.contains("already in use")),
            "{:?}",
            m.warnings
        );
        // Honoured, not refused: the seed asked for that number by name.
        let creds = credentials(&m);
        let op = creds
            .iter()
            .find(|c| c.0 == "userdb.user.op")
            .expect("op")
            .1;
        assert!(op.contains("\"uid\": 1000"), "{op}");
    }
    use crate::testutil::Scratch;

    #[test]
    fn an_empty_document_maps_to_nothing() {
        let m = map_str("");
        assert!(m.outputs.is_empty());
        assert!(m.warnings.is_empty());
    }
}

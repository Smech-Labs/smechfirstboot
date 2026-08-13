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
//!   it is a `tmpfiles.extra` line plus a command for the generated oneshot.

use std::collections::BTreeMap;
use std::path::Path;

use crate::ids::Allocator;
use crate::interpret::cloud_config::{CloudConfig, Group};
use crate::userdb;

/// One thing to write. The sink turns these into files.
#[derive(Debug, PartialEq, Eq)]
pub enum Output {
    /// A credential, written to `/run/credstore/<name>`.
    Credential { name: String, value: String },
    /// A line for the aggregated `tmpfiles.extra` credential. Collected and
    /// written as one file, because systemd imports one credential of that
    /// name rather than a directory of them.
    Tmpfiles(String),
    /// A command for the generated oneshot unit, as argv. Never a shell
    /// string: these are built partly from seed-supplied text, and PLAN.md 4.2
    /// requires argv rather than a shell for exactly that reason.
    Command(Vec<String>),
}

/// Everything a document maps to, plus whatever was skipped on the way.
#[derive(Debug, Default)]
pub struct Mapped {
    pub outputs: Vec<Output>,
    pub warnings: Vec<String>,
}

/// Where a per-user sudoers drop-in goes. `50-` so an image's own policy can
/// sort before or after it deliberately.
fn sudoers_path(user: &str) -> String {
    format!("/etc/sudoers.d/50-instance-setup-{user}")
}

pub fn map(cfg: &CloudConfig, root: &Path) -> Mapped {
    let mut m = Mapped {
        warnings: cfg.warnings.clone(),
        ..Mapped::default()
    };

    // Ids first, in one pass, so a seed-supplied uid is reserved before any
    // allocation can hand the same number to somebody else.
    let mut alloc = Allocator::new(root);
    for u in &cfg.users {
        if let Some(uid) = u.uid {
            alloc.reserve(uid);
        }
        if let Some(gid) = u.gid {
            alloc.reserve(gid);
        }
    }
    for g in &cfg.groups {
        if let Some(gid) = g.gid {
            alloc.reserve(gid);
        }
    }

    // Named groups get their gid before users, so a user naming one as its
    // primary group resolves to a real number rather than a fresh one.
    let mut group_gids: BTreeMap<&str, u32> = BTreeMap::new();
    for g in &cfg.groups {
        let gid = match g.gid.or_else(|| alloc.allocate()) {
            Some(gid) => gid,
            None => {
                m.warnings
                    .push(format!("groups: {}: no free gid, skipped", g.name));
                continue;
            }
        };
        group_gids.insert(g.name.as_str(), gid);
        m.outputs.push(Output::Credential {
            name: userdb::group_credential(&g.name),
            value: userdb::group_record(g, gid),
        });
    }

    // Top-level ssh_authorized_keys attach to the first user, which is what
    // cloud-config means by them. With no users they have nowhere to go, and
    // silently dropping a key an operator supplied would be the worst kind of
    // quiet failure -- so say so.
    if !cfg.ssh_authorized_keys.is_empty() && cfg.users.is_empty() {
        m.warnings.push(
            "ssh_authorized_keys: no users to attach them to, skipped".into(),
        );
    }

    for (i, user) in cfg.users.iter().enumerate() {
        let Some(uid) = user.uid.or_else(|| alloc.allocate()) else {
            m.warnings
                .push(format!("users: {}: no free uid, skipped", user.name));
            continue;
        };

        // The gid: an explicit one wins, then the named primary group if the
        // seed defined it, then a per-user group at the same number as the uid
        // -- which is what useradd does and what makes `memberOf` meaningful.
        let (gid, own_group) = match user.gid {
            Some(gid) => (gid, false),
            None => match user.primary_group.as_deref().and_then(|g| group_gids.get(g)) {
                Some(&gid) => (gid, false),
                None => {
                    alloc.reserve(uid);
                    (uid, true)
                }
            },
        };

        if own_group {
            // A user with no group is a record systemd will load and nothing
            // can own a file as. Emit the group the user's gid points at.
            let g = Group {
                name: user.name.clone(),
                gid: Some(gid),
                members: Vec::new(),
            };
            m.outputs.push(Output::Credential {
                name: userdb::group_credential(&user.name),
                value: userdb::group_record(&g, gid),
            });
        }

        let extra = if i == 0 { &cfg.ssh_authorized_keys[..] } else { &[][..] };
        m.outputs.push(Output::Credential {
            name: userdb::user_credential(&user.name),
            value: userdb::user_record(user, uid, gid, extra),
        });

        // PLAN.md 12 decision 1: no sudoers drop-in unless the seed asks.
        if !user.sudo.is_empty() {
            let mut body = format!("# instance-setup: sudo for {}\n", user.name);
            for line in &user.sudo {
                // ucd prepended the account name (cloud-config.5.md:185), so a
                // seed says "ALL=(ALL) NOPASSWD:ALL" and means it for this user.
                body.push_str(&format!("{} {}\n", user.name, line));
            }

            match check_sudoers(&body) {
                SudoersCheck::Valid => {}
                SudoersCheck::Unchecked(why) => {
                    m.warnings
                        .push(format!("sudo: {}: not validated ({why})", user.name));
                }
                SudoersCheck::Invalid(detail) => {
                    // A malformed drop-in that lands breaks sudo for every
                    // account on the system, which is worse than the
                    // escalation not appearing. Drop it and say so.
                    m.warnings.push(format!(
                        "sudo: {}: rejected by visudo, drop-in not written: {detail}",
                        user.name
                    ));
                    continue;
                }
            }

            match tmpfiles_file_line(&sudoers_path(&user.name), "0440", &body) {
                Ok(line) => m.outputs.push(Output::Tmpfiles(line)),
                Err(why) => m
                    .warnings
                    .push(format!("sudo: {}: drop-in not written: {why}", user.name)),
            }
        }
    }

    // hostname: a file for the next boot and a command for this one. Neither
    // half alone is right -- PID 1 read /etc/hostname long before we ran, and
    // a command leaves nothing behind. See DESIGN.md section 6.
    if let Some(hostname) = &cfg.hostname {
        match tmpfiles_file_line("/etc/hostname", "0644", &format!("{hostname}\n")) {
            Ok(line) => m.outputs.push(Output::Tmpfiles(line)),
            Err(why) => m.warnings.push(format!("hostname: not persisted: {why}")),
        }
        m.outputs.push(Output::Command(vec![
            "/usr/bin/hostnamectl".into(),
            "hostname".into(),
            hostname.clone(),
        ]));
    }

    m
}

/// Outcome of running the rendered sudoers body past `visudo -c`.
#[derive(Debug, PartialEq, Eq)]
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
/// The file is staged in `/run` with a restrictive mode and removed straight
/// away: visudo needs a real path, and the body may name accounts an operator
/// would rather not leave lying about.
fn check_sudoers(body: &str) -> SudoersCheck {
    use std::os::unix::fs::PermissionsExt;

    let tmp = std::env::temp_dir().join(format!(
        "instance-setup-sudoers-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    if std::fs::write(&tmp, body).is_err() {
        return SudoersCheck::Unchecked("cannot stage a file to check".into());
    }
    let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));

    let result = match std::process::Command::new("visudo").arg("-c").arg("-f").arg(&tmp).output() {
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

/// The largest argument `systemd-tmpfiles` will accept, after escaping.
///
/// Measured, not guessed: tmpfiles runs the argument through specifier
/// expansion with a `PATH_MAX`-sized buffer, so 4095 bytes is written and 4096
/// fails the whole line with "Failed to substitute specifiers in argument:
/// File name too long". Checked against systemd 258; the buffer is `PATH_MAX`
/// in every version that has had this code.
const TMPFILES_ARG_MAX: usize = 4095;

/// A `tmpfiles.d` line creating a file with the given contents.
///
/// `f+` truncates and rewrites an existing file, where plain `f` leaves it
/// alone. Rewriting is right here: the seed is the source of truth on every
/// boot (PLAN.md 5.3), and a stale drop-in from a previous instance-id would
/// otherwise survive forever.
///
/// `Err` carries a reason for the caller to warn with. Contents that do not
/// fit are the caller's problem to report, because a line dropped here is a
/// file that never appears, and PLAN.md 9 wants that loud.
fn tmpfiles_file_line(path: &str, mode: &str, contents: &str) -> Result<String, String> {
    let escaped = escape_tmpfiles(contents);
    if escaped.len() > TMPFILES_ARG_MAX {
        return Err(format!(
            "{} bytes of content exceed the {TMPFILES_ARG_MAX}-byte tmpfiles argument limit",
            escaped.len()
        ));
    }
    Ok(format!("f+ {path} {mode} root root - {escaped}\n"))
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
    s.replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\t', "\\t")
        .replace('\r', "\\r")
        .replace('%', "%%")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interpret::cloud_config::CloudConfig;

    fn map_str(s: &str) -> Mapped {
        // A root with no /etc/passwd: allocation starts clean at 1000, which
        // is the locked-root image this exists for.
        map(&CloudConfig::parse(s).expect("parse"), Path::new("/nonexistent"))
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

        let user = creds.iter().find(|c| c.0 == "userdb.user.op").expect("user").1;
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

    /// A user naming a group the seed also defines shares that group's gid
    /// rather than getting a private one.
    #[test]
    fn a_named_primary_group_supplies_the_gid() {
        let m = map_str("groups:\n  - devs\nusers:\n  - name: op\n    primary-group: devs\n");
        let creds = credentials(&m);
        let devs = creds.iter().find(|c| c.0 == "userdb.group.devs").expect("devs").1;
        let op = creds.iter().find(|c| c.0 == "userdb.user.op").expect("op").1;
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
        assert!(t[0].starts_with("f+ /etc/sudoers.d/50-instance-setup-op 0440 root root - "), "{}", t[0]);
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
        assert_eq!(line.matches('\n').count(), 1, "must be a single line: {line}");
        assert!(line.contains("\\n"), "newlines must be escaped: {line}");
    }

    fn have_visudo() -> bool {
        std::process::Command::new("visudo").arg("-h").output().is_ok()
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
        assert!(!m.warnings.iter().any(|w| w.contains("visudo")), "{:?}", m.warnings);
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

    /// DESIGN.md 6: the file alone is wrong on this boot, the command alone
    /// does not survive a reboot. Both, or the keyword is broken.
    #[test]
    fn hostname_emits_both_a_file_and_a_command() {
        let m = map_str("hostname: web-01\n");
        let t = tmpfiles(&m);
        assert_eq!(t.len(), 1);
        assert!(t[0].starts_with("f+ /etc/hostname 0644 root root - web-01"), "{}", t[0]);
        let c = commands(&m);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0], &vec!["/usr/bin/hostnamectl", "hostname", "web-01"]);
    }

    /// Never a shell string: the hostname comes from an unauthenticated seed.
    #[test]
    fn a_hostname_with_shell_metacharacters_stays_one_argv_element() {
        let m = map_str("hostname: \"a; rm -rf /\"\n");
        let c = commands(&m);
        assert_eq!(c[0][2], "a; rm -rf /");
        assert_eq!(c[0].len(), 3);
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
        assert!(m.warnings.iter().any(|w| w.contains("unknown keyword")), "{:?}", m.warnings);
    }

    #[test]
    fn an_empty_document_maps_to_nothing() {
        let m = map_str("");
        assert!(m.outputs.is_empty());
        assert!(m.warnings.is_empty());
    }
}

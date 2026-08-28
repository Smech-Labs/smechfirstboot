//! systemd JSON user and group records.
//!
//! Consumed by `systemd-userdb-load-credentials.service` from
//! `/run/credstore/userdb.user.<name>` and `userdb.group.<name>`.
//!
//! **Field names are load-bearing and fail silently.** systemd ignores a field
//! it does not recognise, so a misspelling does not error -- it produces a user
//! who exists but cannot log in, which is indistinguishable from a seed that
//! did not ask for a key. The names here were taken from real records emitted
//! by `userdbctl user <name> --output=json`, not from memory. Verify the same
//! way before changing any of them.
//!
//! Records are built by hand rather than derived, per docs/DESIGN.md section 3:
//! this is precisely the place where a reader should be able to check the wire
//! format against the spec without going through a derive.

use serde_json::{Map, Value, json};

use crate::interpret::cloud_config::{Group, User};

/// The `privileged` section holds fields that are not world-readable --
/// password hashes and ssh keys. Putting them at the top level instead is the
/// classic mistake: it parses, and it exposes the hash to every local user
/// through the userdb query interface.
const PRIVILEGED: &str = "privileged";

/// Render a user record.
///
/// `extra_keys` are ssh keys from the document's top-level
/// `ssh_authorized_keys`, which cloud-config applies to the first user.
pub fn user_record(user: &User, uid: u32, gid: u32, extra_keys: &[String]) -> String {
    let mut rec = Map::new();
    rec.insert("userName".into(), json!(user.name));
    // Required. userdbctl rejects a record without them, and rejecting one
    // record fails the whole load -- every other user in the seed with it.
    rec.insert("uid".into(), json!(uid));
    rec.insert("gid".into(), json!(gid));

    // "regular" for a login account, "system" for one that exists to own
    // files and services. systemd uses this to decide whether the account is
    // offered at login and which uid range it belongs in.
    rec.insert(
        "disposition".into(),
        json!(if user.system { "system" } else { "regular" }),
    );

    if let Some(gecos) = &user.gecos {
        rec.insert("realName".into(), json!(gecos));
    }
    if let Some(home) = &user.homedir {
        rec.insert("homeDirectory".into(), json!(home));
    }
    if let Some(shell) = &user.shell {
        rec.insert("shell".into(), json!(shell));
    }

    // Supplementary groups, plus the primary group if one was named. systemd
    // calls this memberOf; there is no separate "primary group" field in a
    // user record, so a named primary group becomes membership and the group
    // record carries the rest.
    let mut member_of: Vec<&String> = Vec::new();
    if let Some(primary) = &user.primary_group {
        member_of.push(primary);
    }
    for g in &user.groups {
        if !member_of.contains(&g) {
            member_of.push(g);
        }
    }
    if !member_of.is_empty() {
        rec.insert("memberOf".into(), json!(member_of));
    }

    let mut privileged = Map::new();

    // A locked account has no usable password. systemd spells that as the
    // single "!" hash, which is also what ucd's default_user.h used
    // (DEFAULT_USER_PASSWORD "!"). An account is locked unless the seed
    // supplied a hash and did not ask for it to be locked -- PLAN.md 12.1.
    let hashed = match (&user.passwd, user.lock_passwd) {
        (Some(hash), false) => hash.clone(),
        _ => "!".to_string(),
    };
    privileged.insert("hashedPassword".into(), json!([hashed]));

    let keys: Vec<&String> = user
        .ssh_authorized_keys
        .iter()
        .chain(extra_keys.iter())
        .collect();
    if !keys.is_empty() {
        // A flat array of key lines. Not an object keyed by user name -- that
        // shape was tried and rejected outright by `userdbctl load-credentials`
        // with "JSON field 'sshAuthorizedKeys' is not an array", which also
        // failed every *other* record in the same run. See DESIGN.md 8.1.
        privileged.insert("sshAuthorizedKeys".into(), json!(keys));
    }

    rec.insert(PRIVILEGED.into(), Value::Object(privileged));
    render(&Value::Object(rec))
}

/// Render a group record.
pub fn group_record(group: &Group, gid: u32) -> String {
    let mut rec = Map::new();
    rec.insert("groupName".into(), json!(group.name));
    rec.insert("gid".into(), json!(gid));
    rec.insert("disposition".into(), json!("regular"));
    if !group.members.is_empty() {
        rec.insert("members".into(), json!(group.members));
    }
    render(&Value::Object(rec))
}

/// Credential name for a user record.
pub fn user_credential(name: &str) -> String {
    format!("userdb.user.{name}")
}

/// Credential name for a group record.
pub fn group_credential(name: &str) -> String {
    format!("userdb.group.{name}")
}

/// Pretty-print with a trailing newline.
///
/// Pretty rather than compact on purpose: these land in `/run/credstore/`,
/// where the first thing anyone debugging a failed provisioning will do is
/// `cat` one. The bytes cost nothing and a readable record is the difference
/// between spotting a wrong field name and not.
fn render(value: &Value) -> String {
    let mut s = serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".into());
    s.push('\n');
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Value {
        serde_json::from_str(s).expect("valid JSON")
    }

    fn user(name: &str) -> User {
        User {
            name: name.to_string(),
            lock_passwd: true,
            ..User::default()
        }
    }

    #[test]
    fn a_minimal_record_names_the_user_and_locks_it() {
        let v = parse(&user_record(&user("op"), 1000, 1000, &[]));
        assert_eq!(v["userName"], "op");
        assert_eq!(v["disposition"], "regular");
        assert_eq!(v["privileged"]["hashedPassword"][0], "!");
    }

    /// PLAN.md 2.2: a locked password is "!", as ucd's default_user.h had it.
    #[test]
    fn a_supplied_hash_is_used_only_when_not_locked() {
        let mut u = user("op");
        u.passwd = Some("$6$salt$hash".into());

        u.lock_passwd = true;
        let locked = parse(&user_record(&u, 1000, 1000, &[]));
        assert_eq!(locked["privileged"]["hashedPassword"][0], "!");

        u.lock_passwd = false;
        let unlocked = parse(&user_record(&u, 1000, 1000, &[]));
        assert_eq!(unlocked["privileged"]["hashedPassword"][0], "$6$salt$hash");
    }

    /// The hash must not appear outside the privileged section, where any
    /// local user could read it back through the userdb query interface.
    #[test]
    fn the_hash_lives_only_in_the_privileged_section() {
        let mut u = user("op");
        u.passwd = Some("$6$secret".into());
        u.lock_passwd = false;
        let rendered = user_record(&u, 1000, 1000, &[]);
        let v = parse(&rendered);
        assert!(v.as_object().expect("obj").get("hashedPassword").is_none());
        assert_eq!(v["privileged"]["hashedPassword"][0], "$6$secret");
    }

    /// A flat array. An object keyed by user name parses as JSON but is
    /// rejected by userdbctl, and takes every other record in the run with it.
    #[test]
    fn ssh_keys_are_a_flat_array() {
        let mut u = user("op");
        u.ssh_authorized_keys = vec!["ssh-ed25519 AAAA".into()];
        let v = parse(&user_record(&u, 1000, 1000, &[]));
        let keys = v["privileged"]["sshAuthorizedKeys"]
            .as_array()
            .expect("must be an array");
        assert_eq!(keys[0], "ssh-ed25519 AAAA");
    }

    /// Top-level ssh_authorized_keys apply to the user as well, after the
    /// user's own.
    #[test]
    fn top_level_keys_are_merged_in() {
        let mut u = user("op");
        u.ssh_authorized_keys = vec!["ssh-ed25519 OWN".into()];
        let v = parse(&user_record(
            &u,
            1000,
            1000,
            &["ssh-ed25519 TOP".to_string()],
        ));
        let keys = v["privileged"]["sshAuthorizedKeys"]
            .as_array()
            .expect("array");
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0], "ssh-ed25519 OWN");
        assert_eq!(keys[1], "ssh-ed25519 TOP");
    }

    #[test]
    fn no_keys_means_no_field_at_all() {
        let v = parse(&user_record(&user("op"), 1000, 1000, &[]));
        assert!(
            v["privileged"]
                .as_object()
                .expect("obj")
                .get("sshAuthorizedKeys")
                .is_none()
        );
    }

    #[test]
    fn primary_group_and_groups_both_become_member_of() {
        let mut u = user("op");
        u.primary_group = Some("op".into());
        u.groups = vec!["wheel".into(), "op".into()];
        let v = parse(&user_record(&u, 1000, 1000, &[]));
        let m = v["memberOf"].as_array().expect("array");
        // The primary group comes first and is not duplicated.
        assert_eq!(m.len(), 2);
        assert_eq!(m[0], "op");
        assert_eq!(m[1], "wheel");
    }

    #[test]
    fn a_system_account_says_so() {
        let mut u = user("svc");
        u.system = true;
        assert_eq!(
            parse(&user_record(&u, 1000, 1000, &[]))["disposition"],
            "system"
        );
    }

    #[test]
    fn optional_fields_are_omitted_rather_than_nulled() {
        let v = parse(&user_record(&user("op"), 1000, 1000, &[]));
        let o = v.as_object().expect("obj");
        for absent in ["realName", "homeDirectory", "shell", "memberOf"] {
            assert!(o.get(absent).is_none(), "{absent} should be omitted");
        }
    }

    #[test]
    fn group_records() {
        let g = Group {
            name: "devs".into(),
            gid: None,
            members: vec!["alice".into()],
        };
        let v = parse(&group_record(&g, 1500));
        assert_eq!(v["groupName"], "devs");
        assert_eq!(v["disposition"], "regular");
        assert_eq!(v["members"][0], "alice");

        let empty = Group {
            name: "solo".into(),
            gid: None,
            members: Vec::new(),
        };
        let v = parse(&group_record(&empty, 1500));
        assert!(v.as_object().expect("obj").get("members").is_none());
    }

    #[test]
    fn credential_names() {
        assert_eq!(user_credential("op"), "userdb.user.op");
        assert_eq!(group_credential("devs"), "userdb.group.devs");
    }

    /// A name carrying JSON metacharacters must be escaped, not injected. The
    /// sink separately rejects it as a filename; this asserts the record stays
    /// well-formed regardless.
    #[test]
    fn a_hostile_name_does_not_break_the_json() {
        let v = parse(&user_record(&user(r#"ev"il\"#), 1000, 1000, &[]));
        assert_eq!(v["userName"], r#"ev"il\"#);
    }

    #[test]
    fn records_end_with_a_newline() {
        assert!(user_record(&user("op"), 1000, 1000, &[]).ends_with('\n'));
        assert!(
            group_record(
                &Group {
                    name: "g".into(),
                    gid: None,
                    members: vec![]
                },
                1500
            )
            .ends_with('\n')
        );
    }
}

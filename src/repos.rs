//! `pkg` repository drop-ins: `/etc/pkg/repos.d/*.toml` and `/etc/pkg/*.root.json`.
//!
//! The target format is `pkg-repos.d(5)`, and it is rendered by hand here for
//! the same reason `userdb.rs` renders records by hand (docs/DESIGN.md 3): a
//! reader should be able to check the emitted file against the man page
//! without going through a derive, and this project takes no TOML dependency
//! to write six keys.
//!
//! Two properties of `pkg-repos.d(5)` shape everything below:
//!
//! - **Unknown keys are an error**, and so are `url` without `tuf_root`, both
//!   of `url` and `path`, neither of them, a duplicate name, and a `consumes`
//!   edge naming a repository that is not configured. Every one of those is a
//!   hard error at *load* time, which means it does not break the repository
//!   that carries it -- it refuses every later `pkg` command, for every
//!   repository. So validation here is not politeness. A drop-in this tool
//!   writes badly takes the whole package manager down with it, exactly the
//!   way a malformed sudoers drop-in takes down `sudo` (see `map.rs`).
//! - `tuf_root` on disk is a **path**. A seed cannot reference a file that
//!   does not exist on the target yet, so the seed carries the anchor's
//!   *content* and this module writes it to `/etc/pkg/<name>.root.json` and
//!   puts that path in the drop-in.

use std::path::Path;

use crate::interpret::cloud_config::Repo;

/// Where drop-ins live, and where the anchors live one directory above.
/// `pkg-repos.d(5)` FILE NAMING CONVENTION.
const REPOS_D: &str = "/etc/pkg/repos.d";
const PKG_DIR: &str = "/etc/pkg";

/// First line of every drop-in a live run writes, so a later run can tell
/// its own. A bake writes [`OFFLINE_HEADER`] instead: a seed found at boot
/// rewrites or revokes only what an earlier boot wrote, never the bake.
const HEADER: &str = "# Written by instance-setup from the instance seed.";
const OFFLINE_HEADER: &str = "# Written by instance-setup --offline from the install seed.";

/// The name becomes part of a filename, so it is restricted, not sanitised:
/// `../../etc/passwd` would otherwise be a file written as root.
pub fn is_valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// `/etc/pkg/repos.d/<priority>-<lowercase-name>.toml`, per the man page's
/// FILE NAMING CONVENTION. The priority is zero-padded to two digits so
/// filename order matches priority order for the common single-digit case;
/// nothing enforces this, the chain is computed from file contents.
pub fn dropin_path(name: &str, priority: i64) -> String {
    format!("{REPOS_D}/{priority:02}-{}.toml", name.to_lowercase())
}

/// `/etc/pkg/<lowercase-name>.root.json`, one directory above `repos.d`.
pub fn anchor_path(name: &str) -> String {
    format!("{PKG_DIR}/{}.root.json", name.to_lowercase())
}

/// Render a drop-in. `anchor` is the on-target path to the trust anchor, which
/// the caller has arranged to write; `None` for a `path` repository, which has
/// no anchor.
///
/// Key order follows the man page's EXAMPLES so a hand-written file and a
/// seeded one diff cleanly.
pub fn render(repo: &Repo, anchor: Option<&str>) -> String {
    render_for(repo, anchor, false)
}

/// [`render`], with the header that marks a bake when `offline`.
pub fn render_for(repo: &Repo, anchor: Option<&str>, offline: bool) -> String {
    let mut out = String::new();
    out.push_str(if offline { OFFLINE_HEADER } else { HEADER });
    out.push('\n');
    out.push_str(&format!("name = \"{}\"\n", escape_toml(&repo.name)));

    if let Some(url) = &repo.url {
        out.push_str(&format!("url = \"{}\"\n", escape_toml(url)));
    }
    if let Some(anchor) = anchor {
        out.push_str(&format!("tuf_root = \"{}\"\n", escape_toml(anchor)));
    }
    if let Some(path) = &repo.path {
        out.push_str(&format!("path = \"{}\"\n", escape_toml(path)));
    }

    out.push_str(&format!("priority = {}\n", repo.priority));
    out.push_str(&format!("enabled = {}\n", repo.enabled));

    if !repo.consumes.is_empty() {
        let names: Vec<String> = repo
            .consumes
            .iter()
            .map(|n| format!("\"{}\"", escape_toml(n)))
            .collect();
        out.push_str(&format!("consumes = [{}]\n", names.join(", ")));
    }
    if let Some(stream) = &repo.stream {
        out.push_str(&format!("stream = \"{}\"\n", escape_toml(stream)));
    }

    out
}

/// Escape a TOML basic string.
///
/// Only the characters TOML actually requires. A URL or a path from the seed
/// is arbitrary bytes as far as this tool is concerned, and an unescaped quote
/// would end the string early and turn the rest of the value into keys -- the
/// same class of failure the `tmpfiles` escaping in `map.rs` exists to stop.
fn escape_toml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\u{:04X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

/// One drop-in already on the target, as pkg will load it.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Configured {
    pub name: String,
    pub enabled: bool,
    /// On-target path, comparable with [`dropin_path`].
    pub path: String,
    /// Written by an earlier live run: rewritten or revoked by this one. A
    /// bake's drop-in is not.
    pub ours: bool,
    /// Written by a bake. A seed found at boot that names it again rewrites
    /// it as the bake's, so it is never revoked.
    pub baked: bool,
    /// The names its `consumes` line lists.
    pub consumes: Vec<String>,
    /// The `tuf_root` path it names.
    pub tuf_root: Option<String>,
}

/// The drop-ins already configured on the target.
///
/// A line scan rather than a TOML parser: only `name`, `enabled`,
/// `consumes` and `tuf_root` are wanted, and a TOML dependency to read four
/// keys is the drift PLAN.md 7 exists to prevent. A drop-in this scan
/// misreads costs a warning and a skipped repository, never a wrong file.
pub fn configured(root: &Path) -> Vec<Configured> {
    let dir = root.join(REPOS_D.trim_start_matches('/'));
    // A missing directory means no configured repositories, not an error.
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for entry in entries.flatten() {
        let file = entry.file_name();
        let Some(file) = file.to_str().filter(|f| f.ends_with(".toml")) else {
            continue;
        };
        let Ok(text) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        let quoted = |v: &str| -> Option<String> {
            v.strip_prefix('"')
                .and_then(|r| r.split('"').next())
                .filter(|n| !n.is_empty())
                .map(str::to_string)
        };
        let mut name = None;
        let mut enabled = true;
        let mut consumes = Vec::new();
        let mut tuf_root = None;
        for line in text.lines() {
            match line.split_once('=').map(|(k, v)| (k.trim(), v.trim())) {
                Some(("name", v)) if name.is_none() => name = quoted(v),
                Some(("enabled", v)) => enabled = !v.starts_with("false"),
                Some(("tuf_root", v)) => tuf_root = quoted(v),
                Some(("consumes", v)) => {
                    consumes = v
                        .trim_start_matches('[')
                        .trim_end_matches(']')
                        .split(',')
                        .filter_map(|n| quoted(n.trim()))
                        .collect();
                }
                _ => {}
            }
        }
        if let Some(name) = name {
            let path = format!("{REPOS_D}/{file}");
            let first = text.lines().next();
            let predates = crate::offline::predates_bake(root, &entry.path());
            let ours = first == Some(HEADER) && !predates;
            let baked = first == Some(OFFLINE_HEADER) || (first == Some(HEADER) && predates);
            out.push(Configured { name, enabled, path, ours, baked, consumes, tuf_root });
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// The checks one entry passes on its own, against the seed entries kept
/// before it and the target's drop-ins. Each is a load-time error in pkg.
pub fn check(repo: &Repo, earlier: &[&Repo], configured: &[Configured]) -> Result<(), String> {
    if !is_valid_name(&repo.name) {
        return Err(
            "name must be non-empty and only [A-Za-z0-9._-], and may not start with a dot".into(),
        );
    }
    if earlier
        .iter()
        .any(|e| e.name.eq_ignore_ascii_case(&repo.name))
    {
        return Err(
            "a repository of this name is already in the seed; drop-in filenames \
             are lowercased, so two names differing only in case land on the same file"
                .into(),
        );
    }
    let own = dropin_path(&repo.name, repo.priority);
    if let Some(c) = configured
        .iter()
        .find(|c| repo.enabled && c.enabled && c.name == repo.name && c.path != own)
    {
        return Err(format!(
            "{} already configures it; pkg refuses two enabled drop-ins of one name",
            c.path
        ));
    }
    match (&repo.url, &repo.path) {
        (Some(_), Some(_)) => Err("url and path are mutually exclusive".into()),
        (None, None) => Err("exactly one of url or path is required, neither was given".into()),
        (Some(_), None) if repo.tuf_root.is_none() => Err("url requires tuf_root".into()),
        (None, Some(_)) if repo.tuf_root.is_some() => {
            Err("tuf_root is meaningless with path; no anchor is involved".into())
        }
        _ => Ok(()),
    }
}

/// Drop every entry whose `consumes` pkg could not resolve once the set is
/// loaded: an edge onto a name that is not enabled here or on the target, or
/// a cycle. Dropping one can strand another, so this runs to a fixpoint.
/// Returns the indices into `repos` that were dropped, with the reason.
pub fn settle(repos: &[&Repo], configured: &[Configured]) -> Vec<(usize, String)> {
    let mut dropped: Vec<(usize, String)> = Vec::new();
    loop {
        let kept: Vec<(usize, &Repo)> = repos
            .iter()
            .copied()
            .enumerate()
            .filter(|(i, _)| !dropped.iter().any(|(d, _)| d == i))
            .collect();
        let enabled: Vec<&str> = kept
            .iter()
            .filter(|(_, r)| r.enabled)
            .map(|(_, r)| r.name.as_str())
            .collect();
        let rewritten = |c: &Configured| {
            kept.iter()
                .any(|(_, r)| dropin_path(&r.name, r.priority) == c.path)
        };
        let known = |n: &str| {
            enabled.contains(&n)
                || configured
                    .iter()
                    .any(|c| c.enabled && c.name == n && !rewritten(c))
        };

        if let Some((i, missing)) = kept
            .iter()
            .find_map(|(i, r)| r.consumes.iter().find(|c| !known(c)).map(|c| (*i, c)))
        {
            dropped.push((
                i,
                format!(
                    "consumes {missing:?}, which is not an enabled repository here or on the \
                     target; a dangling consume edge refuses every later pkg command"
                ),
            ));
            continue;
        }

        // The target's own drop-ins close cycles too: a seed repo consuming
        // one that already consumes it.
        let edges = |n: &str| -> Vec<&str> {
            kept.iter()
                .find(|(_, r)| r.enabled && r.name == n)
                .map(|(_, r)| r.consumes.iter().map(String::as_str).collect())
                .or_else(|| {
                    configured
                        .iter()
                        .find(|c| c.enabled && c.name == n && !rewritten(c))
                        .map(|c| c.consumes.iter().map(String::as_str).collect())
                })
                .unwrap_or_default()
        };
        let cyclic: Vec<usize> = kept
            .iter()
            .filter(|(_, r)| r.enabled && reaches(&r.name, &r.name, &edges))
            .map(|(i, _)| *i)
            .collect();
        if cyclic.is_empty() {
            return dropped;
        }
        for i in cyclic {
            dropped.push((
                i,
                "its consumes edges form a cycle, which refuses every later pkg command".into(),
            ));
        }
    }
}

fn reaches<'a>(from: &'a str, to: &str, edges: &impl Fn(&'a str) -> Vec<&'a str>) -> bool {
    let mut seen: Vec<&str> = Vec::new();
    let mut stack = edges(from);
    while let Some(n) = stack.pop() {
        if n == to {
            return true;
        }
        if !seen.contains(&n) {
            seen.push(n);
            stack.extend(edges(n));
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(name: &str) -> Repo {
        Repo {
            name: name.into(),
            enabled: true,
            ..Repo::default()
        }
    }

    /// The seed is unauthenticated and the name becomes a filename. This is
    /// the test that stops a seed writing to an arbitrary path as root.
    #[test]
    fn a_name_that_could_escape_the_directory_is_refused() {
        assert!(!is_valid_name("../../etc/passwd"));
        assert!(!is_valid_name("a/b"));
        assert!(!is_valid_name(".hidden"));
        assert!(!is_valid_name(""));
        assert!(!is_valid_name("a b"));
        assert!(!is_valid_name("a\nname = \"x\""));
        assert!(is_valid_name("Base"));
        assert!(is_valid_name("common-2.0_x"));
    }

    /// F6: pkg-repos.d(5)'s optional `stream`, written after `consumes`.
    #[test]
    fn a_stream_is_written_through() {
        let r = Repo { path: Some("/srv/b".into()), stream: Some("Sandcastle".into()), ..repo("Base") };
        assert!(render(&r, None).ends_with("enabled = true\nstream = \"Sandcastle\"\n"), "{}", render(&r, None));
    }

    /// pkg-repos.d(5) FILE NAMING CONVENTION, verbatim.
    #[test]
    fn paths_follow_the_naming_convention() {
        assert_eq!(dropin_path("Base", 10), "/etc/pkg/repos.d/10-base.toml");
        assert_eq!(dropin_path("Common", 0), "/etc/pkg/repos.d/00-common.toml");
        assert_eq!(anchor_path("Base"), "/etc/pkg/base.root.json");
    }

    #[test]
    fn a_url_repo_renders_the_man_pages_example() {
        let r = Repo {
            name: "Common".into(),
            url: Some("http://repo.example:8082/Common".into()),
            priority: 20,
            enabled: true,
            consumes: vec!["Base".into()],
            tuf_root: Some("{}".into()),
            ..Repo::default()
        };
        let t = render(&r, Some("/etc/pkg/common.root.json"));
        assert!(t.contains("name = \"Common\"\n"), "{t}");
        assert!(
            t.contains("url = \"http://repo.example:8082/Common\"\n"),
            "{t}"
        );
        assert!(
            t.contains("tuf_root = \"/etc/pkg/common.root.json\"\n"),
            "{t}"
        );
        assert!(t.contains("priority = 20\n"), "{t}");
        assert!(t.contains("enabled = true\n"), "{t}");
        assert!(t.contains("consumes = [\"Base\"]\n"), "{t}");
        assert!(!t.contains("path ="), "{t}");
    }

    /// A local repository has no anchor, and emitting an empty tuf_root would
    /// be an error at pkg load time rather than a harmless extra key.
    #[test]
    fn a_path_repo_carries_no_anchor() {
        let r = Repo {
            name: "Mirror".into(),
            path: Some("/srv/mirror/Common".into()),
            priority: 30,
            enabled: true,
            ..Repo::default()
        };
        let t = render(&r, None);
        assert!(t.contains("path = \"/srv/mirror/Common\"\n"), "{t}");
        assert!(!t.contains("tuf_root"), "{t}");
        assert!(!t.contains("url ="), "{t}");
    }

    #[test]
    fn a_parked_repo_says_so() {
        let r = Repo {
            name: "Staging".into(),
            url: Some("http://staging:8082/Common".into()),
            enabled: false,
            ..repo("Staging")
        };
        assert!(render(&r, Some("/etc/pkg/staging.root.json")).contains("enabled = false\n"));
    }

    /// A quote in a URL would otherwise end the TOML string and turn the rest
    /// of the value into keys.
    #[test]
    fn toml_strings_are_escaped() {
        assert_eq!(escape_toml(r#"a"b"#), r#"a\"b"#);
        assert_eq!(escape_toml(r"a\b"), r"a\\b");
        assert_eq!(escape_toml("a\nb"), "a\\nb");
        assert_eq!(escape_toml("a\u{1}b"), "a\\u0001b");
        assert_eq!(escape_toml("a b"), "a b");

        let r = Repo {
            url: Some("http://x/\"\nevil = true".into()),
            ..repo("Evil")
        };
        let t = render(&r, Some("/etc/pkg/evil.root.json"));
        assert!(!t.contains("\nevil = true"), "{t}");
        assert_eq!(
            t.lines().filter(|l| l.starts_with("url =")).count(),
            1,
            "{t}"
        );
    }

    fn url(name: &str, consumes: &[&str]) -> Repo {
        Repo {
            url: Some("http://r".into()),
            tuf_root: Some("{}".into()),
            consumes: consumes.iter().map(|c| c.to_string()).collect(),
            ..repo(name)
        }
    }

    fn configured_at(name: &str, enabled: bool, file: &str) -> Configured {
        Configured {
            name: name.into(),
            enabled,
            path: format!("{REPOS_D}/{file}"),
            ours: false,
            ..Configured::default()
        }
    }

    #[test]
    fn check_refuses_each_man_page_error() {
        let base = url("Base", &[]);
        assert!(check(&base, &[], &[]).is_ok());
        assert!(check(&url("../x", &[]), &[], &[]).is_err());
        assert!(check(&url("BASE", &[]), &[&base], &[]).is_err());
        assert!(check(&repo("Base"), &[], &[]).is_err());
        assert!(
            check(
                &Repo {
                    tuf_root: None,
                    ..url("B", &[])
                },
                &[],
                &[]
            )
            .is_err()
        );
    }

    /// pkg's load_dir refuses two enabled drop-ins of one name, so a seed
    /// moving a repository to a new priority cannot sit beside the old file.
    #[test]
    fn a_name_configured_at_another_path_is_a_duplicate() {
        let base = url("Base", &[]);
        let other = [configured_at("Base", true, "20-base.toml")];
        assert!(
            check(&base, &[], &other)
                .unwrap_err()
                .contains("20-base.toml")
        );
        let same = [configured_at("Base", true, "00-base.toml")];
        assert!(check(&base, &[], &same).is_ok());
        let parked = [configured_at("Base", false, "20-base.toml")];
        assert!(check(&base, &[], &parked).is_ok());
        let disabled = Repo {
            enabled: false,
            ..url("Base", &[])
        };
        assert!(check(&disabled, &[], &other).is_ok());
    }

    #[test]
    fn settle_drops_consumers_of_what_pkg_will_not_load() {
        let a = url("A", &[]);
        let b = url("B", &["A"]);
        let c = url("C", &["B"]);
        assert!(settle(&[&a, &b, &c], &[]).is_empty());
        // B's provider is gone, and C goes with it.
        let dropped = settle(&[&b, &c], &[]);
        assert_eq!(dropped.iter().map(|d| d.0).collect::<Vec<_>>(), [0, 1]);
        // A disabled provider, in the seed or on the target, is not loaded.
        let off = Repo {
            enabled: false,
            ..url("A", &[])
        };
        assert_eq!(settle(&[&off, &b], &[]).len(), 1);
        assert_eq!(
            settle(&[&b], &[configured_at("A", false, "00-a.toml")]).len(),
            1
        );
        assert!(settle(&[&b], &[configured_at("A", true, "00-a.toml")]).is_empty());
        // The seed's own file replaces the target's copy.
        assert_eq!(
            settle(&[&off, &b], &[configured_at("A", true, "00-a.toml")]).len(),
            1
        );
    }

    #[test]
    fn settle_drops_a_cycle_and_what_consumes_it() {
        let a = url("A", &["B"]);
        let b = url("B", &["A"]);
        let c = url("C", &["A"]);
        let d = url("D", &[]);
        let dropped = settle(&[&a, &b, &c, &d], &[]);
        let mut idx: Vec<usize> = dropped.iter().map(|d| d.0).collect();
        idx.sort();
        assert_eq!(idx, [0, 1, 2]);
        assert!(dropped.iter().any(|d| d.1.contains("cycle")));
        assert_eq!(settle(&[&url("S", &["S"])], &[]).len(), 1);
    }

    #[test]
    fn existing_drop_ins_are_found_by_name() {
        let s = crate::testutil::Scratch::new("repos");
        let dir = s.dir();
        let repos_d = dir.join("etc/pkg/repos.d");
        std::fs::create_dir_all(&repos_d).expect("mkdir");
        std::fs::write(
            repos_d.join("10-base.toml"),
            "# a comment\nname = \"Base\"\nurl = \"http://x/Base\"\n",
        )
        .expect("write");
        // Not a .toml, so not read.
        std::fs::write(repos_d.join("notes.txt"), "name = \"Ignored\"\n").expect("write");

        std::fs::write(
            repos_d.join("20-off.toml"),
            "name = \"Off\"\npath = \"/srv\"\nenabled = false\n",
        )
        .expect("write");

        std::fs::write(
            repos_d.join("30-seeded.toml"),
            render(&url("Seeded", &[]), None),
        )
        .expect("write");

        assert_eq!(
            configured(dir),
            [
                configured_at("Base", true, "10-base.toml"),
                configured_at("Off", false, "20-off.toml"),
                Configured {
                    ours: true,
                    ..configured_at("Seeded", true, "30-seeded.toml")
                },
            ]
        );
    }

    /// The line scan does not see tables, so the top-level name is the first.
    #[test]
    fn a_nested_name_does_not_rename_the_repo() {
        let s = crate::testutil::Scratch::new("repos-nested");
        s.write(
            "etc/pkg/repos.d/10-base.toml",
            b"name = \"Base\"\nurl = \"http://x\"\n[auth]\nname = \"user\"\n",
        );
        assert_eq!(
            configured(s.dir()),
            [configured_at("Base", true, "10-base.toml")]
        );
    }

    #[test]
    fn a_missing_repos_dir_is_not_an_error() {
        assert!(configured(Path::new("/nonexistent")).is_empty());
    }
}

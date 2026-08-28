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

/// Why a repository was refused. Carried rather than logged here so the
/// mapping layer owns every warning the run emits.
pub enum Invalid {
    BadName,
    NoSource,
    BothSources,
    UrlWithoutAnchor,
    AnchorWithoutUrl,
    Duplicate,
    DanglingConsume(String),
}

impl Invalid {
    pub fn reason(&self) -> String {
        match self {
            Invalid::BadName => {
                "name must be non-empty and only [A-Za-z0-9._-], and may not start with a dot"
                    .into()
            }
            Invalid::NoSource => "exactly one of url or path is required, neither was given".into(),
            Invalid::BothSources => "url and path are mutually exclusive".into(),
            Invalid::UrlWithoutAnchor => "url requires tuf_root".into(),
            Invalid::AnchorWithoutUrl => {
                "tuf_root is meaningless with path; no anchor is involved".into()
            }
            Invalid::Duplicate => "a repository of this name is already configured; \
                 drop-in filenames are lowercased, so two names differing only \
                 in case land on the same file"
                .into(),
            Invalid::DanglingConsume(n) => format!(
                "consumes {n:?}, which is not configured here or on the target; \
                 a dangling consume edge refuses every later pkg command"
            ),
        }
    }
}

/// A repository name is used unquoted as part of a filename, so it is the one
/// field in a seed that can escape the directory it is meant to land in.
///
/// `pkg-repos.d(5)` only requires it to be non-empty. That is not enough here:
/// the seed is unauthenticated (PLAN.md 9) and `name: ../../../etc/passwd`
/// would otherwise render a `tmpfiles.d` line that overwrites an arbitrary
/// file as root. Restrict rather than sanitise -- a rejected name is visible
/// in the log, a silently rewritten one is not.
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
    let mut out = String::new();
    out.push_str("# Written by instance-setup from the instance seed.\n");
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

/// Repository names already configured on the target.
///
/// Needed to tell a legitimate `consumes` edge onto a repository baked into
/// the image from a dangling one that would refuse every later `pkg` command.
///
/// A line scan rather than a TOML parser: the only thing wanted is the `name`
/// key of each drop-in, this runs before any package is installed, and taking
/// a TOML dependency to read one key would be the kind of drift PLAN.md 7
/// exists to prevent. A drop-in whose name this scan misses costs a warning
/// and a skipped repository, never a wrong file.
pub fn configured_names(root: &Path) -> Vec<String> {
    let dir = root.join(REPOS_D.trim_start_matches('/'));
    let Ok(entries) = std::fs::read_dir(&dir) else {
        // A missing directory means "no configured repositories", which the
        // man page is explicit is not an error.
        return Vec::new();
    };

    let mut names = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("toml") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        for line in text.lines() {
            let line = line.trim();
            let Some(rest) = line.strip_prefix("name") else {
                continue;
            };
            let rest = rest.trim_start();
            let Some(rest) = rest.strip_prefix('=') else {
                continue;
            };
            let rest = rest.trim();
            if let Some(value) = rest.strip_prefix('"').and_then(|r| r.split('"').next()) {
                if !value.is_empty() {
                    names.push(value.to_string());
                }
                break;
            }
        }
    }
    names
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

    #[test]
    fn existing_drop_ins_are_found_by_name() {
        let dir = std::env::temp_dir().join(format!("is-repos-{}", std::process::id()));
        let repos_d = dir.join("etc/pkg/repos.d");
        std::fs::create_dir_all(&repos_d).expect("mkdir");
        std::fs::write(
            repos_d.join("10-base.toml"),
            "# a comment\nname = \"Base\"\nurl = \"http://x/Base\"\n",
        )
        .expect("write");
        // Not a .toml, so not read.
        std::fs::write(repos_d.join("notes.txt"), "name = \"Ignored\"\n").expect("write");

        let names = configured_names(&dir);
        assert_eq!(names, vec!["Base"]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_repos_dir_is_not_an_error() {
        assert!(configured_names(Path::new("/nonexistent")).is_empty());
    }
}

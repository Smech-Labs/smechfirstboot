//! Generated seeds through parse and map, checking the properties that keep a
//! seed from writing outside what it names. Hand-rolled rather than proptest:
//! a deterministic xorshift and a fragment table need no new dependency.

use std::path::Path;

use crate::interpret::cloud_config::{self, CloudConfig};
use crate::map::{self, Output, Target};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[self.below(from.len())]
    }

    fn text(&mut self, alphabet: &[&str], max: usize) -> String {
        (0..self.below(max + 1))
            .map(|_| self.pick(alphabet))
            .collect()
    }
}

const PATHS: &[&str] = &[
    "/etc/a.conf",
    "/etc/deep/b",
    "/etc/c",
    "/srv/d.toml",
    "/etc/e",
    "/etc/f/g",
    "/var/h",
    "/etc/i",
    "/etc/j",
    "/etc/k",
    "/etc/a b",
    "/etc/x%H",
    "/etc/y\\x2e\\x2e/z",
    "/etc/'q'",
    "/etc/\"q\"",
    "rel/path",
    "/etc/../shadow",
    "/etc/a\nf+ /evil 0777 root root - x",
    "/etc/tab\there",
    "/etc/nl\nx",
    "/etc/cr\rx",
    "",
];
const MODES: &[&str] = &[
    "\"0644\"",
    "\"600\"",
    "\"0400\"",
    "\"1777\"",
    "0600",
    "\"0999\"",
    "\"06444\"",
];
const OWNERS: &[&str] = &[
    "root",
    "op",
    "op:wheel",
    "root:root",
    "alice",
    "a b",
    "root:root:x",
    "../x",
    "-x",
];
const NAMES: &[&str] = &[
    "op", "alice", "Base", "a.b", "../evil", "bad name", "-x", "wheel",
];
const CONTENT: &[&str] = &[
    "a", " ", "-", "%", "%H", "\\", "\\x41", "\n", "\t", "\r", "\"", "'", "#", ":", "\u{7f}", "\0",
    "\u{1}",
];
const HOSTS: &[&str] = &[
    "box",
    "a.b.c",
    "--help",
    "-x",
    "my host",
    "a..b",
    "x;rm -rf /",
];

/// A YAML double-quoted scalar for any string.
fn quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn seed(rng: &mut Rng) -> String {
    let mut s = String::from("#cloud-config\n");
    if rng.below(2) == 0 {
        s.push_str(&format!("hostname: {}\n", quote(rng.pick(HOSTS))));
    }
    s.push_str("write_files:\n");
    for _ in 0..rng.below(4) {
        s.push_str(&format!("  - path: {}\n", quote(rng.pick(PATHS))));
        s.push_str(&format!("    content: {}\n", quote(&rng.text(CONTENT, 12))));
        if rng.below(2) == 0 {
            s.push_str(&format!("    permissions: {}\n", rng.pick(MODES)));
        }
        if rng.below(2) == 0 {
            s.push_str(&format!("    owner: {}\n", quote(rng.pick(OWNERS))));
        }
    }
    s.push_str("users:\n");
    for _ in 0..rng.below(3) {
        s.push_str(&format!("  - name: {}\n", quote(rng.pick(NAMES))));
        if rng.below(2) == 0 {
            s.push_str(&format!("    sudo: {}\n", quote(&rng.text(CONTENT, 8))));
        }
        s.push_str(&format!("    groups: {}\n", quote(rng.pick(NAMES))));
    }
    s.push_str("repos:\n");
    for _ in 0..rng.below(3) {
        s.push_str(&format!("  - name: {}\n", quote(rng.pick(NAMES))));
        s.push_str(&format!("    path: {}\n", quote(rng.pick(PATHS))));
        s.push_str(&format!("    consumes: [{}]\n", quote(rng.pick(NAMES))));
    }
    s
}

fn plain_absolute(path: &str) -> bool {
    path.starts_with('/') && !path.split('/').any(|c| c == "..") && literal_field(path)
}

/// Written out rather than calling map's helpers, which are what is under test.
fn literal_field(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_graphic() && !"%\\\"'".contains(c))
}

/// No seed yields a tmpfiles line that is not exactly one line of single,
/// literal fields, a file outside the root, or a command other than ours.
#[test]
fn no_generated_seed_escapes_its_fields() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut lines = 0;
    for _ in 0..3000 {
        let doc = seed(&mut rng);
        let Ok(cfg) = CloudConfig::parse(&doc) else {
            continue;
        };
        for target in [Target::Live, Target::Offline] {
            let m = map::map(&cfg, Path::new("/nonexistent"), target);
            for out in &m.outputs {
                match out {
                    Output::Tmpfiles(line) => {
                        lines += 1;
                        assert!(line.ends_with('\n'), "{doc}\n{line:?}");
                        assert_eq!(line.matches('\n').count(), 1, "{doc}\n{line:?}");
                        // systemd ends a line at NUL too, and a raw CR is no
                        // part of a single line either.
                        assert!(!line.contains(['\0', '\r']), "{doc}\n{line:?}");
                        let f: Vec<&str> = line.trim_end_matches('\n').splitn(7, ' ').collect();
                        assert_eq!(f[0], "f+", "{doc}\n{line:?}");
                        assert_eq!(f.len(), 7, "{doc}\n{line:?}");
                        assert!(plain_absolute(f[1]), "{doc}\n{line:?}");
                        assert!(cloud_config::is_octal_mode(f[2]), "{doc}\n{line:?}");
                        for field in &f[3..5] {
                            assert!(literal_field(field), "{doc}\n{line:?}");
                        }
                        assert_eq!(f[5], "-", "{doc}\n{line:?}");
                    }
                    Output::File { path, .. } => {
                        assert!(plain_absolute(path), "{doc}\n{path:?}");
                    }
                    Output::Command(argv) => {
                        assert_eq!(argv[0], "/usr/bin/hostnamectl", "{doc}");
                        assert_eq!(argv.len(), 3, "{doc}");
                    }
                    Output::Credential { name, .. } => {
                        assert!(
                            !name.contains('/') && name.chars().all(|c| c.is_ascii_graphic()),
                            "{doc}\n{name:?}"
                        );
                    }
                }
            }
        }
    }
    assert!(
        lines > 1000,
        "only {lines} tmpfiles lines: the generator is too strict"
    );
}

/// What systemd-tmpfiles does to the argument field: trim, `-` is none,
/// C-unescape, then `%%` is `%`.
fn tmpfiles_decode(arg: &str) -> String {
    let arg = arg.trim_matches(|c: char| c.is_ascii_whitespace());
    if arg == "-" {
        return String::new();
    }
    let mut out = String::new();
    let mut chars = arg.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some('x') => {
                let hex: String = chars.by_ref().take(2).collect();
                out.push(u8::from_str_radix(&hex, 16).expect("hex") as char);
            }
            other => panic!("unexpected escape {other:?} in {arg:?}"),
        }
    }
    out.replace("%%", "%")
}

#[test]
fn file_content_survives_tmpfiles_decoding() {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    for _ in 0..5000 {
        let content = rng.text(&[" ", "-", "a", "%", "\\", "\n", "\t", "\r", "x2d"], 10);
        let cfg = CloudConfig {
            write_files: vec![cloud_config::WriteFile {
                path: "/etc/a".into(),
                content: content.clone(),
                ..cloud_config::WriteFile::default()
            }],
            ..CloudConfig::default()
        };
        let m = map::map(&cfg, Path::new("/nonexistent"), Target::Live);
        let [Output::Tmpfiles(line)] = &m.outputs[..] else {
            panic!("{content:?}: {:?}", m.warnings);
        };
        let arg = line
            .trim_end_matches('\n')
            .splitn(7, ' ')
            .nth(6)
            .expect("argument");
        assert_eq!(tmpfiles_decode(arg), content, "{line:?}");
    }
}

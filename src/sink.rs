//! The sink: the only stage that touches the system.
//!
//! Everything upstream of here is a pure transformation from seed bytes to a
//! set of named credentials. This module writes them, and it takes its root as
//! a parameter so the mapping layer is testable unprivileged against a temp
//! tree and so M6 offline mode is the same code path pointed somewhere else --
//! not a second implementation that can drift.
//!
//! `/run/credstore/` is the interface (PLAN.md 5.1). Stock systemd units
//! already carry matching `ImportCredential=` lines, so nothing in the image
//! needs patching to consume what is written here. If a mapping ever seems to
//! require patching a systemd unit, the mapping is wrong.

use std::io;
use std::path::{Path, PathBuf};

use crate::atomic;
use crate::map::Output;

/// Credential store for unencrypted credentials, relative to the sink root.
///
/// `/run` rather than `/etc`: the store is volatile on purpose. `instance-setup`
/// re-derives everything every boot (PLAN.md 5.3), so there is no stale-stamp
/// failure mode to manage.
const CREDSTORE: &str = "run/credstore";

/// systemd requires the credential store to be inaccessible to anyone but
/// root, and refuses to load from a directory that is not.
const CREDSTORE_DIR_MODE: u32 = 0o700;

/// Credentials are secrets often enough that systemd's own tooling writes them
/// read-only to root and nothing else.
const CREDENTIAL_MODE: u32 = 0o400;

/// Commands the seed asked for, as JSON: an array of argv arrays.
///
/// **Data, not a unit.** PLAN.md 3 says `runcmd` maps to "a generated oneshot
/// unit", and that was tried first -- writing the unit into
/// `/run/systemd/system` plus a `multi-user.target.wants` symlink, the way a
/// generator does. It does not work, and it fails quietly: the unit loads as
/// `enabled-runtime` and then sits at `inactive (dead)` forever, because
/// `multi-user.target`'s dependencies were resolved when it was loaded at the
/// start of the boot, long before this runs. A generator cannot help either --
/// generators run before local storage, so the seed is not readable yet.
///
/// So the unit is static and ships in the image, enabled at install time when
/// enabling still means something, and the seed supplies only its argument
/// list. See docs/DESIGN.md 8.3.
const COMMAND_FILE: &str = "run/instance-setup/commands.json";

pub struct Sink {
    credstore: PathBuf,
    command_file: PathBuf,
}

impl Sink {
    /// A sink rooted at `root`. `/` in production; a temp tree under test and
    /// a staging directory in offline mode.
    pub fn new(root: &Path) -> Sink {
        Sink {
            credstore: root.join(CREDSTORE),
            command_file: root.join(COMMAND_FILE),
        }
    }

    /// Where a credential named `name` lands. Exposed so tests can assert the
    /// path without reaching into the module's constants.
    pub fn credential_path(&self, name: &str) -> PathBuf {
        self.credstore.join(name)
    }

    /// Write one credential, atomically.
    ///
    /// Atomicity is load-bearing rather than tidy: the reader is a different
    /// process, ordered to start immediately after this one, and a torn user
    /// record deserializes to a silently partial identity rather than an
    /// error. See atomic.rs.
    pub fn write_credential(&self, name: &str, value: &[u8]) -> io::Result<PathBuf> {
        if !is_valid_credential_name(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("not a usable credential name: {name:?}"),
            ));
        }

        ensure_dir(&self.credstore, CREDSTORE_DIR_MODE)?;
        let path = self.credential_path(name);
        atomic::write(&path, value)?;
        set_mode(&path, CREDENTIAL_MODE)?;
        Ok(path)
    }

    /// Write everything the mapping layer produced.
    ///
    /// The `tmpfiles.extra` lines are aggregated into one credential because
    /// systemd imports a credential of that *name*, not a directory of them --
    /// writing one per keyword would leave only the last.
    ///
    /// Returns the paths written, for logging.
    pub fn apply(&self, outputs: &[Output]) -> io::Result<Vec<PathBuf>> {
        let mut written = Vec::new();
        let mut tmpfiles = String::new();
        let mut commands = Vec::new();

        for out in outputs {
            match out {
                Output::Credential { name, value } => {
                    written.push(self.write_credential(name, value.as_bytes())?);
                }
                Output::Tmpfiles(line) => tmpfiles.push_str(line),
                Output::Command(argv) => commands.push(argv.clone()),
            }
        }

        if !tmpfiles.is_empty() {
            written.push(self.write_credential("tmpfiles.extra", tmpfiles.as_bytes())?);
        }
        if !commands.is_empty() {
            written.push(self.write_commands(&commands)?);
        }
        Ok(written)
    }

    /// Write the command list the static unit will execute.
    ///
    /// JSON rather than a shell script: PLAN.md 4.2 requires these to reach
    /// the kernel as argv and never through a shell, and a file of argv arrays
    /// is the shape that makes that impossible to get wrong later.
    fn write_commands(&self, commands: &[Vec<String>]) -> io::Result<PathBuf> {
        let body = serde_json::to_string_pretty(commands).map_err(io::Error::other)? + "\n";
        let dir = self
            .command_file
            .parent()
            .ok_or_else(|| io::Error::other("command file has no parent"))?;
        ensure_dir(dir, 0o755)?;
        atomic::write(&self.command_file, body.as_bytes())?;
        set_mode(&self.command_file, 0o600)?;
        Ok(self.command_file.clone())
    }

    /// The commands a previous run wrote, if any. Empty when there is no file.
    pub fn read_commands(&self) -> io::Result<Vec<Vec<String>>> {
        match std::fs::read(&self.command_file) {
            Ok(b) => serde_json::from_slice(&b).map_err(io::Error::other),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }
}

/// systemd credential names are filenames in a flat directory, and this one is
/// built partly from seed-supplied text (a user name becomes
/// `userdb.user.<name>`). A name that escapes the directory or is empty must be
/// rejected here rather than trusted upstream: the seed is unauthenticated
/// (PLAN.md 9), so this is the boundary that has to hold.
fn is_valid_credential_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\0')
        // systemd itself requires printable ASCII without whitespace.
        && name.chars().all(|c| c.is_ascii_graphic())
}

/// `mkdir -p` with an explicit mode on the final component. std's
/// `create_dir_all` applies the umask, which would leave the credential store
/// group- and world-readable on a default umask -- and systemd refuses to load
/// from it.
fn ensure_dir(dir: &Path, mode: u32) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    set_mode(dir, mode)
}

fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Scratch {
            let dir = std::env::temp_dir().join(format!(
                "instance-setup-sink-{tag}-{}-{:?}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            std::fs::create_dir_all(&dir).expect("scratch");
            Scratch(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn mode_of(p: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).expect("stat").permissions().mode() & 0o7777
    }

    #[test]
    fn commands_round_trip_as_argv() {
        let s = Scratch::new("cmds");
        let sink = Sink::new(&s.0);
        assert!(sink.read_commands().expect("empty").is_empty());

        let cmds = vec![vec![
            "/usr/bin/hostnamectl".to_string(),
            "hostname".to_string(),
            "a b; rm -rf /".to_string(),
        ]];
        sink.apply(&[Output::Command(cmds[0].clone())])
            .expect("apply");
        // Whitespace and metacharacters survive as one argv element, which is
        // the whole reason this is JSON and not a shell script.
        assert_eq!(sink.read_commands().expect("read"), cmds);
    }

    #[test]
    fn tmpfiles_lines_are_aggregated_into_one_credential() {
        let s = Scratch::new("agg");
        let sink = Sink::new(&s.0);
        sink.apply(&[
            Output::Tmpfiles("f+ /a 0644 root root - x\n".into()),
            Output::Tmpfiles("f+ /b 0644 root root - y\n".into()),
        ])
        .expect("apply");
        let body = std::fs::read_to_string(sink.credential_path("tmpfiles.extra")).expect("read");
        assert!(body.contains("/a"), "{body}");
        assert!(body.contains("/b"), "{body}");
    }

    #[test]
    fn nothing_is_written_when_there_is_nothing_to_write() {
        let s = Scratch::new("none");
        let sink = Sink::new(&s.0);
        assert!(sink.apply(&[]).expect("apply").is_empty());
        assert!(!s.0.join("run/credstore/tmpfiles.extra").exists());
    }

    #[test]
    fn writes_under_the_root_it_was_given() {
        let s = Scratch::new("root");
        let sink = Sink::new(&s.0);
        let p = sink
            .write_credential("tmpfiles.extra", b"x")
            .expect("write");
        assert_eq!(p, s.0.join("run/credstore/tmpfiles.extra"));
        assert_eq!(std::fs::read(&p).expect("read"), b"x");
    }

    /// systemd refuses to load credentials from a store anyone but root can
    /// read, so the umask must not get a say in either mode.
    #[test]
    fn store_and_credential_modes_are_explicit() {
        let s = Scratch::new("modes");
        let sink = Sink::new(&s.0);
        let p = sink
            .write_credential("userdb.user.alice", b"{}")
            .expect("write");
        assert_eq!(mode_of(&p), CREDENTIAL_MODE);
        assert_eq!(mode_of(&s.0.join("run/credstore")), CREDSTORE_DIR_MODE);
    }

    #[test]
    fn rewriting_a_credential_replaces_it() {
        let s = Scratch::new("rewrite");
        let sink = Sink::new(&s.0);
        sink.write_credential("system.hostname", b"old")
            .expect("first");
        let p = sink
            .write_credential("system.hostname", b"new")
            .expect("second");
        assert_eq!(std::fs::read(&p).expect("read"), b"new");
        assert_eq!(mode_of(&p), CREDENTIAL_MODE);
    }

    /// The seed is unauthenticated and a user name reaches this function as
    /// part of `userdb.user.<name>`. A name that escapes the store is the one
    /// bug in this module that would matter.
    #[test]
    fn a_name_that_escapes_the_store_is_rejected() {
        let s = Scratch::new("escape");
        let sink = Sink::new(&s.0);
        for bad in [
            "../../etc/passwd",
            "userdb.user./../../x",
            "with/slash",
            "",
            ".",
            "..",
            "has space",
            "tab\there",
        ] {
            assert!(
                sink.write_credential(bad, b"x").is_err(),
                "should have rejected {bad:?}"
            );
        }
        // and nothing was created on the way to rejecting them
        assert!(!s.0.join("etc/passwd").exists());
    }

    #[test]
    fn a_name_with_a_nul_is_rejected() {
        let s = Scratch::new("nul");
        let sink = Sink::new(&s.0);
        assert!(sink.write_credential("userdb.user.a\0b", b"x").is_err());
    }

    #[test]
    fn the_store_is_created_on_demand() {
        let s = Scratch::new("mkdir");
        assert!(!s.0.join("run/credstore").exists());
        Sink::new(&s.0)
            .write_credential("x.y", b"1")
            .expect("write");
        assert!(s.0.join("run/credstore").is_dir());
    }
}

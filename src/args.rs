//! Command-line parsing.
//!
//! The vocabulary is `ucd`'s, per PLAN.md section 2.3: where that tool already
//! had an option for something, reuse its name rather than inventing one. What
//! is deliberately absent is `--fix-disk` (systemd-repart and x-systemd.growfs
//! do it declaratively, PLAN.md 4.3) and the IMDS-only flags, which arrive with
//! M8 if they arrive at all.
//!
//! Options whose milestone has not landed are not accepted yet. A flag that
//! parses and then does nothing is worse than one that is missing: the operator
//! gets a successful exit and no provisioning.

use std::path::PathBuf;

use lexopt::prelude::*;

pub const USAGE: &str = "\
instance-setup reads a cloud config-drive and writes systemd credentials

USAGE:
    instance-setup [--root DIR] [SEED SOURCE]
    instance-setup --dump [SEED SOURCE]
    instance-setup --offline --root DIR -u FILE

MODES:
    (default)   Read the seed, write credentials and generated units.
    --dump      Parse the seed and print what would be written. Touches
                nothing. Needs no privileges beyond reading the seed.
    --offline   Bake the seed into the root at DIR, which is not booted:
                userdb records, memberships and the home directory, sudoers,
                /etc/hostname -- what the first boot would have persisted.
                Needs --root and an explicit seed (-u or
                --openstack-config-drive); never reads the host's accounts
                or searches for a seed device. Anything the seed carries that
                cannot be baked fails the run with nothing written. Exits 0
                only when all of it was baked. Needs root for ownership.

SEED SOURCE:
    --openstack-config-drive PATH
                Process this config drive rather than searching by filesystem
                label. PATH may be a block device, an image file, or an
                already-unpacked directory.
    -u, --user-data-file FILE
                Read user-data from FILE instead of from a seed device.
    --openstack-metadata-file FILE
                Read meta_data.json from FILE instead of from a seed device.

OPTIONS:
    --root DIR        Write under DIR instead of /. The sink takes its root
                      as a parameter so the mapping layer is testable
                      unprivileged. With --offline, the target to bake.
    --no-network      Use local datasources only. Accepted and currently a
                      no-op: every datasource there is today is local, so it is
                      already true. The pre-network unit passes it so that it
                      stays true when IMDS lands (M8), rather than the unit
                      needing an edit then.
    --seed-timeout N  Seconds to wait for a seed device to appear (default 5,
                      or 0 on a root baked with --offline, which looks once).
                      local-fs.target is not ordered after udev finishes
                      coldplug, so a seed on a slow-to-appear device can be
                      missed without this. 0 disables the wait, for images that
                      never carry a seed.
    --run-commands    Run the commands a previous run derived from the seed.
                      Invoked by instance-setup-commands.service; not useful
                      by hand.
    --ordering-probe  Write one probe credential and exit, reading no seed.
                      Proves this unit is ordered early enough that a stock
                      systemd consumer still picks up what it writes. See
                      instance-setup(8); this is a diagnostic, not part of
                      provisioning.
    -V, --version     Print version and exit.
    -h, --help        Show this help.
";

#[derive(Debug, PartialEq, Eq)]
pub enum Mode {
    Run,
    Dump,
    /// Write one known credential and exit. The M1 ordering spike, kept as a
    /// standing diagnostic: it answers "is this unit early enough" without
    /// needing a seed device, which is the question that recurs every time the
    /// unit graph around it changes.
    OrderingProbe,
    /// Run the commands a previous `Run` derived from the seed. Invoked by
    /// `instance-setup-commands.service`, not by hand.
    RunCommands,
    Help,
    Version,
}

/// Where the seed documents come from. Explicit files win over a named config
/// drive, which wins over searching by label -- the same precedence `ucd` had,
/// where `--user-data-file` was a testing and image-build affordance rather
/// than a datasource.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SeedSource {
    /// `--openstack-config-drive`. A block device, an image file, or an
    /// unpacked directory.
    ///
    /// `ucd` made the path optional (`--openstack-config-drive [p]`). Not
    /// carried over: the bare form meant "search by label as usual", which is
    /// what omitting the flag already does, and an optional value cannot be
    /// written `--flag value` -- only `--flag=value` -- so the form everyone
    /// reaches for first would silently parse as a stray positional argument.
    pub config_drive: Option<PathBuf>,
    pub user_data_file: Option<PathBuf>,
    pub metadata_file: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Args {
    pub mode: Mode,
    /// Prefix for every path the sink writes. `/` in production.
    pub root: PathBuf,
    pub seed: SeedSource,
    /// `--no-network`. Nothing reads it yet: every datasource is local, so
    /// the restriction it asks for already holds. Kept rather than rejected
    /// because `instance-setup-pre-network.service` passes it, and that is the
    /// unit whose ordering makes it meaningful once M8 adds an HTTP one.
    pub no_network: bool,
    /// How long to wait for a seed device to appear. `None` means the built-in
    /// default; zero means do not wait at all.
    pub seed_timeout: Option<std::time::Duration>,
    /// `--offline`: bake the seed into `root` instead of provisioning `/`.
    pub offline: bool,
}

impl Args {
    pub fn parse() -> Result<Args, lexopt::Error> {
        Args::from(std::env::args_os().skip(1))
    }

    pub fn from<I>(argv: I) -> Result<Args, lexopt::Error>
    where
        I: IntoIterator,
        I::Item: Into<std::ffi::OsString>,
    {
        let mut mode = Mode::Run;
        let mut root = None;
        let mut seed = SeedSource::default();
        let mut no_network = false;
        let mut seed_timeout = None;
        let mut offline = false;

        // from_args, not from_iter: the latter treats the first element as the
        // program name and drops it.
        let mut parser = lexopt::Parser::from_args(argv);
        while let Some(arg) = parser.next()? {
            match arg {
                Long("dump") => mode = Mode::Dump,
                Long("ordering-probe") => mode = Mode::OrderingProbe,
                Long("run-commands") => mode = Mode::RunCommands,
                Long("root") => root = Some(PathBuf::from(parser.value()?)),
                Long("openstack-config-drive") => {
                    seed.config_drive = Some(parser.value()?.into());
                }
                Short('u') | Long("user-data-file") => {
                    seed.user_data_file = Some(parser.value()?.into());
                }
                Long("openstack-metadata-file") => {
                    seed.metadata_file = Some(parser.value()?.into());
                }
                Long("no-network") => no_network = true,
                Long("offline") => offline = true,
                Long("seed-timeout") => {
                    let secs: u64 = parser.value()?.parse()?;
                    seed_timeout = Some(std::time::Duration::from_secs(secs));
                }
                Short('V') | Long("version") => mode = Mode::Version,
                Short('h') | Long("help") => mode = Mode::Help,
                _ => return Err(arg.unexpected()),
            }
        }

        if offline && !matches!(mode, Mode::Help | Mode::Version) {
            // Like boot-manager --offline: never fall back to the host. No
            // implicit root, and no label search for a seed device.
            if mode != Mode::Run {
                return Err("--offline cannot be combined with another mode".into());
            }
            if root.is_none() {
                return Err("--offline needs --root DIR".into());
            }
            if seed.user_data_file.is_none() && seed.config_drive.is_none() {
                return Err(
                    "--offline needs an explicit seed: -u FILE or --openstack-config-drive PATH"
                        .into(),
                );
            }
        }

        Ok(Args {
            mode,
            root: root.unwrap_or_else(|| PathBuf::from("/")),
            seed,
            no_network,
            seed_timeout,
            offline,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(argv: &[&str]) -> Args {
        Args::from(argv.iter().copied()).expect("parse")
    }

    #[test]
    fn defaults() {
        let a = parse(&[]);
        assert_eq!(a.mode, Mode::Run);
        assert_eq!(a.root, PathBuf::from("/"));
        assert!(!a.no_network);
        assert_eq!(a.seed, SeedSource::default());
    }

    #[test]
    fn short_flags() {
        assert_eq!(parse(&["-V"]).mode, Mode::Version);
        assert_eq!(parse(&["-h"]).mode, Mode::Help);
    }

    #[test]
    fn root_is_recorded() {
        assert_eq!(
            parse(&["--root", "/tmp/stage"]).root,
            PathBuf::from("/tmp/stage")
        );
    }

    /// Both spellings must work. The separate-value form is the one an
    /// operator reaches for first, and it is the one an optional value would
    /// have silently mis-parsed as a stray positional argument.
    #[test]
    fn config_drive_accepts_both_spellings() {
        assert_eq!(
            parse(&["--openstack-config-drive=/dev/sr0"])
                .seed
                .config_drive,
            Some(PathBuf::from("/dev/sr0"))
        );
        assert_eq!(
            parse(&["--openstack-config-drive", "/dev/sr0"])
                .seed
                .config_drive,
            Some(PathBuf::from("/dev/sr0"))
        );
    }

    /// A path is now required, so a bare flag must be an error rather than
    /// quietly consuming whatever follows it.
    #[test]
    fn config_drive_without_a_path_is_an_error() {
        assert!(Args::from(["--openstack-config-drive"]).is_err());
    }

    #[test]
    fn seed_files() {
        let a = parse(&[
            "-u",
            "/seed/user-data",
            "--openstack-metadata-file",
            "/seed/meta_data.json",
        ]);
        assert_eq!(
            a.seed.user_data_file,
            Some(PathBuf::from("/seed/user-data"))
        );
        assert_eq!(
            a.seed.metadata_file,
            Some(PathBuf::from("/seed/meta_data.json"))
        );
    }

    #[test]
    fn seed_timeout_is_parsed_and_zero_is_meaningful() {
        assert_eq!(parse(&[]).seed_timeout, None);
        assert_eq!(
            parse(&["--seed-timeout", "12"]).seed_timeout,
            Some(std::time::Duration::from_secs(12))
        );
        // Zero is "do not wait", not "use the default".
        assert_eq!(
            parse(&["--seed-timeout", "0"]).seed_timeout,
            Some(std::time::Duration::ZERO)
        );
    }

    #[test]
    fn a_non_numeric_seed_timeout_is_an_error() {
        assert!(Args::from(["--seed-timeout", "soon"]).is_err());
    }

    #[test]
    fn offline_takes_a_root_and_an_explicit_seed() {
        let a = parse(&["--offline", "--root", "/mnt", "-u", "/seed/user-data"]);
        assert!(a.offline);
        assert_eq!(a.mode, Mode::Run);
        assert_eq!(a.root, PathBuf::from("/mnt"));
        let a = parse(&[
            "--offline",
            "--root",
            "/mnt",
            "--openstack-config-drive",
            "/d",
        ]);
        assert!(a.offline);
        assert!(!parse(&[]).offline);
    }

    /// No implicit `/`, and no label search on the host: either would bake
    /// the host's state, or the host's seed device, into somebody's disk.
    #[test]
    fn offline_refuses_to_fall_back_to_the_host() {
        assert!(Args::from(["--offline", "-u", "/ud"]).is_err());
        assert!(Args::from(["--offline", "--root", "/mnt"]).is_err());
        assert!(
            Args::from([
                "--offline",
                "--root",
                "/mnt",
                "--openstack-metadata-file",
                "/m"
            ])
            .is_err()
        );
        assert!(Args::from(["--offline", "--root", "/mnt", "-u", "/ud", "--dump"]).is_err());
        assert_eq!(parse(&["--offline", "--help"]).mode, Mode::Help);
    }

    #[test]
    fn unknown_flag_is_an_error() {
        assert!(Args::from(["--nope"]).is_err());
    }

    /// `--fix-disk` is out of scope (PLAN.md 4.3), not merely unimplemented.
    /// Rejecting it is the documented behaviour, so pin it.
    #[test]
    fn fix_disk_is_rejected() {
        assert!(Args::from(["--fix-disk"]).is_err());
    }
}

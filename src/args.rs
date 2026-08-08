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

MODES:
    (default)   Read the seed, write credentials and generated units.
    --dump      Parse the seed and print what would be written. Touches
                nothing. Needs no privileges beyond reading the seed.

SEED SOURCE:
    --openstack-config-drive [PATH]
                Process this config drive rather than searching by filesystem
                label. With no PATH, search as usual.
    -u, --user-data-file FILE
                Read user-data from FILE instead of from a seed device.
    --openstack-metadata-file FILE
                Read meta_data.json from FILE instead of from a seed device.

OPTIONS:
    --root DIR        Write the credential tree under DIR instead of /. The
                      sink takes its root as a parameter so the mapping layer
                      is testable unprivileged; M6 offline mode is the same
                      switch pointed at a staging tree.
    --no-network      Use local datasources only.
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
    Help,
    Version,
}

/// Where the seed documents come from. Explicit files win over a named config
/// drive, which wins over searching by label -- the same precedence `ucd` had,
/// where `--user-data-file` was a testing and image-build affordance rather
/// than a datasource.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SeedSource {
    /// `--openstack-config-drive`. `Some(None)` means the flag was given with
    /// no path, which asks for the normal label search explicitly.
    pub config_drive: Option<Option<PathBuf>>,
    pub user_data_file: Option<PathBuf>,
    pub metadata_file: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Args {
    pub mode: Mode,
    /// Prefix for every path the sink writes. `/` in production.
    pub root: PathBuf,
    /// True when `--root` named it, so tests and offline mode can tell a
    /// deliberate staging tree from the default.
    pub root_explicit: bool,
    pub seed: SeedSource,
    pub no_network: bool,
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

        // from_args, not from_iter: the latter treats the first element as the
        // program name and drops it.
        let mut parser = lexopt::Parser::from_args(argv);
        while let Some(arg) = parser.next()? {
            match arg {
                Long("dump") => mode = Mode::Dump,
                Long("ordering-probe") => mode = Mode::OrderingProbe,
                Long("root") => root = Some(PathBuf::from(parser.value()?)),
                Long("openstack-config-drive") => {
                    seed.config_drive = Some(parser.optional_value().map(PathBuf::from));
                }
                Short('u') | Long("user-data-file") => {
                    seed.user_data_file = Some(parser.value()?.into());
                }
                Long("openstack-metadata-file") => {
                    seed.metadata_file = Some(parser.value()?.into());
                }
                Long("no-network") => no_network = true,
                Short('V') | Long("version") => mode = Mode::Version,
                Short('h') | Long("help") => mode = Mode::Help,
                _ => return Err(arg.unexpected()),
            }
        }

        Ok(Args {
            mode,
            root_explicit: root.is_some(),
            root: root.unwrap_or_else(|| PathBuf::from("/")),
            seed,
            no_network,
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
        assert!(!a.root_explicit);
        assert!(!a.no_network);
        assert_eq!(a.seed, SeedSource::default());
    }

    #[test]
    fn short_flags() {
        assert_eq!(parse(&["-V"]).mode, Mode::Version);
        assert_eq!(parse(&["-h"]).mode, Mode::Help);
    }

    #[test]
    fn root_is_recorded_as_explicit() {
        let a = parse(&["--root", "/tmp/stage"]);
        assert_eq!(a.root, PathBuf::from("/tmp/stage"));
        assert!(a.root_explicit);
    }

    /// `--openstack-config-drive` took an optional path in ucd. Both spellings
    /// have to survive, and the bare form must not swallow the next flag.
    #[test]
    fn config_drive_path_is_optional() {
        assert_eq!(
            parse(&["--openstack-config-drive=/dev/sr0"]).seed.config_drive,
            Some(Some(PathBuf::from("/dev/sr0")))
        );
        let bare = parse(&["--openstack-config-drive", "--no-network"]);
        assert_eq!(bare.seed.config_drive, Some(None));
        assert!(bare.no_network);
    }

    #[test]
    fn seed_files() {
        let a = parse(&[
            "-u",
            "/seed/user-data",
            "--openstack-metadata-file",
            "/seed/meta_data.json",
        ]);
        assert_eq!(a.seed.user_data_file, Some(PathBuf::from("/seed/user-data")));
        assert_eq!(a.seed.metadata_file, Some(PathBuf::from("/seed/meta_data.json")));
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

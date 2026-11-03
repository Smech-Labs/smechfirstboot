//! `instance-setup` reads instance configuration from a cloud config-drive and
//! pours it into systemd credentials.
//!
//! It provisions nothing itself. Every action a cloud-init implementation
//! performs -- creating users, writing files, setting the hostname, running
//! first-boot commands -- is done by a systemd component that already ships in
//! the image and already knows how to do it idempotently and in the right
//! order. This is the translator between a format clouds emit and a format
//! systemd consumes.
//!
//! Seed in, credentials out, no side effects beyond the credential store.
//! See PLAN.md and docs/DESIGN.md.

#![forbid(unsafe_code)]

mod args;
// The lib's copy is cfg(test) there and unreachable here.
#[cfg(test)]
mod testutil;

#[cfg(test)]
use instance_setup::atomic;
use instance_setup::{datasource, fsutil, interpret, map, mount, offline, sink};

use std::io;
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use args::{Args, Mode};
use datasource::{Layout, Seed};

/// Where a seed gets mounted, relative to the sink root. Under `run/` because
/// it is transient by definition and must not survive into the booted system.
///
/// Relative to `--root` rather than absolute, for the same reason the sink is:
/// one code path, pointed at `/` in production and at a staging tree under
/// test and in offline mode.
const MOUNTPOINT: &str = "run/instance-setup/seed";

/// How long to wait for a seed device, and how often to look. The wait
/// counts only time udev has nothing queued: the by-label link is made when
/// udev has probed the device, which on a slow boot medium takes longer
/// than the whole wait; see DESIGN.md section 9. However busy udev stays,
/// the search ends at SEED_WAIT_MAX, inside the unit's TimeoutStartSec.
const SEED_WAIT_DEFAULT: Duration = Duration::from_secs(5);
const SEED_WAIT_MAX: Duration = Duration::from_secs(60);
const SEED_POLL: Duration = Duration::from_millis(100);

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The ordering probe's credential: a stock, unmodified consumer creating the
/// marker proves the whole chain end to end (PLAN.md 5.1).
const PROBE_CREDENTIAL: &str = "tmpfiles.extra";
const PROBE_MARKER: &str = "/run/instance-setup-ordering-probe";

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("<3>instance-setup: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<ExitCode, Box<dyn std::error::Error>> {
    let args = Args::parse()?;

    match args.mode {
        Mode::Help => {
            print!("{}", args::USAGE);
            Ok(ExitCode::SUCCESS)
        }
        Mode::Version => {
            println!("instance-setup {VERSION}");
            Ok(ExitCode::SUCCESS)
        }
        Mode::OrderingProbe => ordering_probe(&args),
        Mode::RunCommands => run_commands(&args),

        Mode::Dump => match acquire_seed(&args)? {
            Some(seed) => {
                print!("{}", seed.summary());
                Ok(ExitCode::SUCCESS)
            }
            None => {
                eprintln!("<5>instance-setup: no seed found");
                Ok(ExitCode::FAILURE)
            }
        },

        Mode::Run if args.offline => bake(&args),
        Mode::Run => provision(&args),
    }
}

/// Report routine progress: a line at info or notice.
///
/// The units send stdout to the journal only and stderr to the journal *and*
/// the console. On a locked-root instance whose provisioning failed, the
/// console is the only window anyone has, so warnings and errors stay on
/// stderr. Routine progress goes to stdout: a console line during boot also
/// ends the kernel's deferred framebuffer console takeover, which wipes the
/// firmware logo, and a clean run is not worth that.
///
/// `--dump` prints its summary on stdout, so there progress stays on stderr.
fn progress(args: &Args, line: std::fmt::Arguments) {
    if args.mode == Mode::Dump {
        eprintln!("{line}");
    } else {
        println!("{line}");
    }
}

/// Locate a seed and read its documents. A mounted seed is unmounted before
/// this returns.
fn acquire_seed(args: &Args) -> io::Result<Option<Seed>> {
    acquire_seed_with(args, datasource::devices_for_labels, host_allows_search, datasource::udev_busy)
}

/// As [`acquire_seed`], with the by-label lookup, the host check and udev's
/// queue injected so all three run under test without a device.
fn acquire_seed_with(
    args: &Args,
    lookup: impl Fn(&[&str]) -> Vec<Option<std::path::PathBuf>>,
    host_allows_search: impl Fn() -> bool,
    udev_busy: impl Fn() -> bool,
) -> io::Result<Option<Seed>> {
    // Explicit files win over a named drive, which wins over searching.
    if args.seed.user_data_file.is_some() {
        return acquire_from_files(args).map(Some);
    }

    if let Some(explicit) = args.seed.config_drive.as_ref() {
        return acquire_from(explicit, &args.root).map(Some);
    }

    // DESIGN.md 11.4: with no hypervisor behind it, a stick labelled cidata
    // must not add accounts to an installed machine.
    if args.root.join(offline::BAKED_MARKER).exists() && !host_allows_search() {
        progress(
            args,
            format_args!(
                "<5>instance-setup: baked root on bare metal, not searching for a seed \
                 (instance-setup.seed=search to override)"
            ),
        );
        return Ok(None);
    }

    let timeout = seed_wait(args);
    let start = Instant::now();
    // When udev was last seen with nothing queued and no label linked: the
    // timeout runs from there, and starts over whenever udev is busy again.
    let mut quiet_since = start;
    let mut waited = false;
    let labels: Vec<&str> = Layout::ALL.iter().map(|l| l.label()).collect();
    loop {
        let devices = lookup(&labels);
        for (layout, device) in Layout::ALL.iter().zip(devices) {
            let Some(device) = device else {
                continue;
            };
            if waited {
                progress(
                    args,
                    format_args!(
                        "<5>instance-setup: {} appeared after {:.1}s",
                        layout.label(),
                        start.elapsed().as_secs_f32()
                    ),
                );
            }
            progress(
                args,
                format_args!(
                    "<6>instance-setup: {} seed on {}",
                    layout.label(),
                    device.display()
                ),
            );
            return acquire_from(&device, &args.root).map(Some);
        }

        if !timeout.is_zero() && udev_busy() {
            quiet_since = Instant::now();
        }
        let capped = start.elapsed() >= SEED_WAIT_MAX;
        if quiet_since.elapsed() >= timeout || capped {
            if !timeout.is_zero() {
                progress(
                    args,
                    format_args!(
                        "<5>instance-setup: no seed device after {:.1}s{}",
                        start.elapsed().as_secs_f32(),
                        if capped { ", udev still busy" } else { "" }
                    ),
                );
            }
            return Ok(None);
        }
        waited = true;
        std::thread::sleep(SEED_POLL);
    }
}

/// How long to look for a seed device. A root baked with `--offline` carries
/// its accounts already, so it looks once instead of paying the wait on every
/// boot: a seed attached from the start is still found, a late one is not.
fn seed_wait(args: &Args) -> Duration {
    match args.seed_timeout {
        Some(t) => t,
        None if args.root.join(offline::BAKED_MARKER).exists() => Duration::ZERO,
        None => SEED_WAIT_DEFAULT,
    }
}

/// A VM, where the hypervisor is behind the seed, or an explicit opt-in on the
/// kernel command line. Failing to run systemd-detect-virt counts as bare
/// metal.
fn host_allows_search() -> bool {
    let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    cmdline_opts_in(&cmdline)
        || std::process::Command::new("systemd-detect-virt")
            .args(["--vm", "--quiet"])
            .status()
            .is_ok_and(|s| s.success())
}

fn cmdline_opts_in(cmdline: &str) -> bool {
    cmdline
        .split_whitespace()
        .any(|w| w == "instance-setup.seed=search")
}

/// Assemble a seed from documents named directly on the command line.
///
/// The layout is reported as NoCloud because it decides nothing here -- it
/// selects document *paths* within a seed tree, and these paths came from the
/// operator.
fn acquire_from_files(args: &Args) -> io::Result<Seed> {
    let user_data = match &args.seed.user_data_file {
        Some(path) => Some(std::fs::read(path).map_err(fsutil::at(path))?),
        None => None,
    };
    Ok(Seed {
        layout: Layout::NoCloud,
        meta_data: None,
        user_data,
        network_config: None,
    })
}

/// Read a seed from `path`, an already-unpacked directory or a block device
/// to mount.
fn acquire_from(path: &Path, root: &Path) -> io::Result<Seed> {
    if path.is_dir() {
        return Seed::detect(path)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: no seed documents found", path.display()),
            )
        });
    }

    if path.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{0}: an image file, not a block device; attach it with \
                 `losetup --find --show --read-only {0}` and pass the loop device",
                path.display()
            ),
        ));
    }

    // Unmounted as soon as the documents are in memory (PLAN.md 9), and a
    // failure to release it is an error, not something Drop swallows.
    let held = mount::Mounted::new(path, &root.join(MOUNTPOINT))?;
    let seed = Seed::detect(held.path());
    let unmounted = held.unmount();
    let seed = seed?;
    unmounted?;
    seed.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: mounted, but carries no seed documents", path.display()),
        )
    })
}

/// Read the seed, map it, write the result.
///
/// "Fail loud, boot anyway" (PLAN.md 9) is expressed in two places: the unit
/// is only `Wants`ed by `sysinit.target` so a non-zero exit here never blocks
/// the boot, and no output is written until the whole document has parsed --
/// so a parse error cannot leave a half-applied user record.
fn provision(args: &Args) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let Some(mut seed) = acquire_seed(args)? else {
        // Not an error. An instance booted with no seed attached is a normal
        // thing, and PLAN.md 5.3 has this running on every boot.
        println!("<5>instance-setup: no seed found, nothing to do");
        return Ok(ExitCode::SUCCESS);
    };

    let user_data = seed.user_data.take();
    if seed.network_config.is_some() {
        eprintln!(
            "<4>instance-setup: network-config present but not applied (not implemented yet, M9)"
        );
    }

    let Some(user_data) = user_data else {
        println!("<5>instance-setup: seed carries no user-data, nothing to map");
        return Ok(ExitCode::SUCCESS);
    };

    // Bytes off an unauthenticated medium are not necessarily UTF-8.
    let text =
        String::from_utf8(user_data).map_err(|_| "user-data is not valid UTF-8".to_string())?;

    if text.starts_with("#!") {
        eprintln!("<4>instance-setup: script user-data lands with M5, skipped");
        return Ok(ExitCode::SUCCESS);
    }

    let cfg = interpret::cloud_config::CloudConfig::parse(&text)?;
    let mapped = map::map(&cfg, &args.root, map::Target::Live);

    for w in &mapped.warnings {
        eprintln!("<4>instance-setup: {w}");
    }

    let written = sink::Sink::new(&args.root).apply(&mapped.outputs)?;
    for p in &written {
        println!("<6>instance-setup: wrote {}", p.display());
    }
    println!(
        "<6>instance-setup: {} file(s) written, {} warning(s)",
        written.len(),
        mapped.warnings.len()
    );
    Ok(ExitCode::SUCCESS)
}

/// `--offline`: bake the seed into the root's persistent state.
///
/// The opposite discipline to [`provision`]: nothing here is "boot anyway".
/// The caller is an installer, and an install that exits 0 without the
/// account it was asked for is the failure this mode exists to remove -- so
/// anything that cannot be baked fails the run, before anything is written.
fn bake(args: &Args) -> Result<ExitCode, Box<dyn std::error::Error>> {
    if !args.root.is_dir() {
        return Err(format!("--root {}: not a directory", args.root.display()).into());
    }
    let mut seed = acquire_seed(args)?.ok_or("no seed found")?;
    let user_data = seed.user_data.take();

    if seed.network_config.is_some() {
        return Err("network-config cannot be baked offline".into());
    }
    let user_data = user_data.ok_or("seed carries no user-data, nothing to bake")?;
    let text =
        String::from_utf8(user_data).map_err(|_| "user-data is not valid UTF-8".to_string())?;
    if text.starts_with("#!") {
        return Err("script user-data needs a boot to run on, cannot bake it".into());
    }

    let cfg = interpret::cloud_config::CloudConfig::parse(&text)?;
    let mapped = map::map(&cfg, &args.root, map::Target::Offline);
    if !mapped.warnings.is_empty() {
        for w in &mapped.warnings {
            eprintln!("instance-setup: {w}");
        }
        return Err(format!(
            "{} part(s) of the seed cannot be baked, nothing written",
            mapped.warnings.len()
        )
        .into());
    }

    let written = offline::Baker::new(&args.root).apply(&mapped.outputs)?;
    for p in &written {
        eprintln!("instance-setup: wrote {}", p.display());
    }
    Ok(ExitCode::SUCCESS)
}

/// Execute the commands a previous `--run` derived from the seed.
///
/// A failing command is logged and the rest still run. PLAN.md 9: fail loud,
/// boot anyway -- and 4.2 says the same for `packages` specifically. A seed
/// asking for something impossible must not cost the operator the instance.
fn run_commands(args: &Args) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let commands = sink::Sink::new(&args.root).read_commands()?;
    if commands.is_empty() {
        return Ok(ExitCode::SUCCESS);
    }

    let failed = run_argv_list(&commands);

    if failed > 0 {
        eprintln!(
            "<4>instance-setup: {failed} of {} seed command(s) failed; continuing",
            commands.len()
        );
    }
    // Success even with failures: the unit failing would be noise on a console
    // that matters, and there is nothing for systemd to retry.
    Ok(ExitCode::SUCCESS)
}

/// Run each argv and return how many failed.
///
/// Split out of [`run_commands`] so the accounting is reachable from a test
/// without a sink: the count only ever reaches a log line, so nothing else
/// pins it.
fn run_argv_list(commands: &[Vec<String>]) -> usize {
    let mut failed = 0;
    for argv in commands {
        let Some((program, rest)) = argv.split_first() else {
            continue;
        };
        // argv, never a shell: every element here came from an unauthenticated
        // seed.
        match std::process::Command::new(program).args(rest).status() {
            Ok(st) if st.success() => println!("<6>instance-setup: ran {program}"),
            Ok(st) => {
                failed += 1;
                eprintln!("<4>instance-setup: {program} exited {st}");
            }
            Err(e) => {
                failed += 1;
                eprintln!("<4>instance-setup: {program} did not start: {e}");
            }
        }
    }
    failed
}

/// Write the probe credential and report where it went.
///
/// Logging carries a syslog priority prefix, which the journal parses into a
/// real priority on either stream. See [`progress`] for which stream a line
/// goes to.
fn ordering_probe(args: &Args) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let sink = sink::Sink::new(&args.root);
    let line = format!("f {PROBE_MARKER} 0644 root root - instance-setup {VERSION}\n");
    let path = sink.write_credential(PROBE_CREDENTIAL, line.as_bytes())?;

    println!("<6>instance-setup: wrote {}", path.display());
    println!(
        "<6>instance-setup: if ordering is correct, {PROBE_MARKER} exists once \
         systemd-tmpfiles-setup.service has run"
    );
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Scratch;

    fn args_at(root: &Path) -> Args {
        Args {
            mode: Mode::Run,
            root: root.to_path_buf(),
            seed: args::SeedSource::default(),
            seed_timeout: None,
            offline: false,
        }
    }

    /// Every element came from an unauthenticated seed, so the list is run as
    /// argv and a failure is counted rather than propagated. PLAN.md 9.
    #[test]
    fn a_failing_command_is_counted_and_the_rest_still_run() {
        assert_eq!(run_argv_list(&[]), 0);
        assert_eq!(run_argv_list(&[vec!["/bin/true".into()]]), 0);
        assert_eq!(run_argv_list(&[vec!["/bin/false".into()]]), 1);

        let mixed = [
            vec!["/bin/true".to_string()],
            vec!["/bin/false".to_string()],
            vec!["/bin/true".to_string()],
        ];
        assert_eq!(run_argv_list(&mixed), 1);
    }

    /// A program that is not there is the same class of failure as one that
    /// exits non-zero: counted, logged, and not fatal.
    #[test]
    fn a_command_that_cannot_start_is_counted_too() {
        let missing = [vec!["/nonexistent/instance-setup-test".to_string()]];
        assert_eq!(run_argv_list(&missing), 1);
    }

    /// An empty argv has no program to run and must not panic on split_first.
    #[test]
    fn an_empty_argv_is_skipped() {
        assert_eq!(run_argv_list(&[Vec::new()]), 0);
        assert_eq!(run_argv_list(&[Vec::new(), vec!["/bin/false".into()]]), 1);
    }

    /// No commands is success with nothing spawned, not an error: a seed that
    /// asked for none is the common case.
    #[test]
    fn run_commands_with_no_commands_is_success() {
        let s = Scratch::new("nocmds");
        let code = run_commands(&args_at(s.dir())).expect("run");
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::SUCCESS));
    }

    /// Commands round-trip through the sink, and a failing one still leaves
    /// the unit successful: a failed unit is console noise and there is
    /// nothing for systemd to retry.
    #[test]
    fn run_commands_reads_the_sink_and_survives_a_failure() {
        let s = Scratch::new("cmds");
        let sink = sink::Sink::new(s.dir());
        let ran = s.dir().join("ran");
        sink.apply(&[
            map::Output::Command(vec!["/bin/false".into()]),
            map::Output::Command(vec!["/bin/touch".into(), ran.display().to_string()]),
        ])
        .expect("apply");

        let code = run_commands(&args_at(s.dir())).expect("run");
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::SUCCESS));
        assert!(ran.exists());
    }

    /// The probe writes a real credential. Without it the mode reports success
    /// having done nothing, which is the failure it exists to detect.
    #[test]
    fn the_ordering_probe_writes_its_credential() {
        let s = Scratch::new("probe");
        ordering_probe(&args_at(s.dir())).expect("probe");

        let body =
            std::fs::read_to_string(sink::Sink::new(s.dir()).credential_path(PROBE_CREDENTIAL))
                .expect("read");
        assert!(body.contains(PROBE_MARKER), "{body}");
        assert!(body.starts_with("f "), "{body}");
    }

    fn offline_args(root: &Path, user_data: std::path::PathBuf) -> Args {
        let mut a = args_at(root);
        a.offline = true;
        a.seed.user_data_file = Some(user_data);
        a
    }

    /// These decide the exit code and whether anything is written for common
    /// seeds; parsing before the #! check would make every script an error.
    #[test]
    fn provision_refuses_or_skips_what_it_cannot_map_and_writes_nothing() {
        let s = Scratch::new("provskip");
        s.write("bad", b"\xff\xfe");
        s.write("script", b"#!/bin/sh\necho hi\n");
        s.write("drive/meta-data", b"instance-id: x\n");
        let run = |f: &dyn Fn(&mut Args)| {
            let mut a = args_at(&s.path("root"));
            f(&mut a);
            provision(&a)
        };

        let e = run(&|a| a.seed.user_data_file = Some(s.path("bad"))).expect_err("utf-8");
        assert!(e.to_string().contains("not valid UTF-8"), "{e}");
        let code = run(&|a| a.seed.user_data_file = Some(s.path("script"))).expect("script");
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::SUCCESS));
        let code = run(&|a| a.seed.config_drive = Some(s.path("drive"))).expect("no user-data");
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::SUCCESS));
        assert!(!s.path("root/run").exists());
    }

    #[test]
    fn bake_refuses_user_data_that_is_not_utf8() {
        let s = Scratch::new("bakeutf8");
        std::fs::create_dir_all(s.path("root")).expect("root");
        s.write("ud", b"\xff\xfe");
        let e = bake(&offline_args(&s.path("root"), s.path("ud"))).expect_err("utf-8");
        assert!(e.to_string().contains("not valid UTF-8"), "{e}");
        assert!(!s.path("root").join(offline::BAKED_MARKER).exists());
    }

    /// An installer reads the exit code, so a seed that cannot be baked in
    /// full is an error, and the root is left as it was.
    #[test]
    fn bake_refuses_what_it_cannot_bake_and_writes_nothing() {
        let s = Scratch::new("bakefail");
        s.write("root/etc/group", b"wheel:x:10:\n");
        for (i, (seed, why)) in [
            (
                "#cloud-config\nusers:\n  - name: op\nruncmd:\n  - [ls]\n",
                "cannot be baked",
            ),
            ("#!/bin/sh\ntrue\n", "needs a boot"),
        ]
        .iter()
        .enumerate()
        {
            let ud = format!("ud{i}");
            s.write(&ud, seed.as_bytes());
            let err = bake(&offline_args(&s.path("root"), s.path(&ud))).expect_err(seed);
            assert!(err.to_string().contains(why), "{err}");
            assert!(!s.path("root/etc/userdb").exists(), "{seed}");
            assert!(!s.path("root").join(offline::BAKED_MARKER).exists());
        }
    }

    /// Live mode ignored it without a word, and the instance came up without
    /// its network and no trace of why.
    #[test]
    fn live_mode_says_it_ignores_network_config_and_still_maps_user_data() {
        let s = Scratch::new("livenet");
        s.write("drive/user-data", b"#cloud-config\nhostname: x\n");
        s.write("drive/meta-data", b"instance-id: x\n");
        s.write("drive/network-config", b"version: 2\n");
        let mut a = args_at(&s.path("root"));
        a.seed.config_drive = Some(s.path("drive"));
        provision(&a).expect("provision");
        assert!(s.path("root/run/credstore/tmpfiles.extra").is_file());
    }

    /// network-config is still unmapped (M9); offline cannot pretend it was
    /// applied.
    #[test]
    fn bake_refuses_a_seed_with_network_config() {
        let s = Scratch::new("bakenet");
        std::fs::create_dir_all(s.path("root")).expect("root");
        s.write("drive/user-data", b"#cloud-config\nhostname: x\n");
        s.write("drive/meta-data", b"instance-id: x\n");
        s.write("drive/network-config", b"version: 2\n");
        let mut a = args_at(&s.path("root"));
        a.offline = true;
        a.seed.config_drive = Some(s.path("drive"));
        assert!(bake(&a).is_err());
    }

    #[test]
    fn bake_refuses_a_root_that_is_not_there() {
        let s = Scratch::new("bakenoroot");
        s.write("ud", b"#cloud-config\n");
        assert!(bake(&offline_args(&s.path("missing"), s.path("ud"))).is_err());
    }

    /// End to end with the real chown, as this process's own ids.
    #[test]
    fn bake_writes_the_account_and_the_marker() {
        let s = Scratch::new("bakeok");
        std::fs::create_dir_all(s.path("root")).expect("root");
        let (uid, gid) = (
            rustix::process::getuid().as_raw(),
            rustix::process::getgid().as_raw(),
        );
        s.write(
            "ud",
            format!("#cloud-config\nusers:\n  - name: op\n    uid: {uid}\n    gid: {gid}\n")
                .as_bytes(),
        );
        let code = bake(&offline_args(&s.path("root"), s.path("ud"))).expect("bake");
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::SUCCESS));
        assert!(s.path("root/etc/userdb/op.user").is_file());
        assert!(s.path("root").join(offline::BAKED_MARKER).is_file());
    }

    #[test]
    fn a_baked_root_does_not_wait_for_a_seed_device() {
        let s = Scratch::new("waitbaked");
        let mut a = args_at(s.dir());
        assert_eq!(seed_wait(&a), SEED_WAIT_DEFAULT);
        s.write(offline::BAKED_MARKER, b"instance-setup\n");
        assert_eq!(seed_wait(&a), Duration::ZERO);
        a.seed_timeout = Some(Duration::from_secs(3));
        assert_eq!(seed_wait(&a), Duration::from_secs(3), "explicit wins");
    }

    /// --user-data-file must be honoured before the label search. It was
    /// parsed, documented in --help and never read, so it fell through to
    /// searching and reported "no seed found": a message describing a real
    /// condition, with no hint the flag was ignored.
    #[test]
    fn an_explicit_user_data_file_wins_over_searching() {
        let s = Scratch::new("udfile");
        s.write("ud", b"#cloud-config\nhostname: from-file\n");

        let mut a = args_at(s.dir());
        a.seed.user_data_file = Some(s.path("ud"));
        a.seed_timeout = Some(Duration::ZERO);

        let seed = acquire_seed(&a).expect("acquire").expect("some seed");
        assert_eq!(
            seed.user_data.as_deref(),
            Some(&b"#cloud-config\nhostname: from-file\n"[..])
        );
    }

    #[test]
    fn a_seed_device_that_appears_late_is_still_found() {
        let s = Scratch::new("late");
        s.write("drive/user-data", b"#cloud-config\n");
        let mut a = args_at(s.dir());
        a.seed_timeout = Some(Duration::from_secs(5));
        let calls = std::cell::Cell::new(0);
        let lookup = |labels: &[&str]| {
            calls.set(calls.get() + 1);
            let mut found = vec![None; labels.len()];
            if calls.get() == 3 {
                found[1] = Some(s.path("drive"));
            }
            found
        };
        let seed = acquire_seed_with(&a, lookup, || true, || false)
            .expect("acquire")
            .expect("found");
        assert_eq!(seed.layout, Layout::NoCloud);
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn the_seed_wait_gives_up_at_its_timeout() {
        let s = Scratch::new("timeout");
        let mut a = args_at(s.dir());
        a.seed_timeout = Some(Duration::from_millis(250));
        let calls = std::cell::Cell::new(0);
        let start = Instant::now();
        let got = acquire_seed_with(
            &a,
            |labels: &[&str]| {
                calls.set(calls.get() + 1);
                vec![None; labels.len()]
            },
            || true,
            || false,
        )
        .expect("acquire");
        assert!(got.is_none());
        assert!(start.elapsed() >= Duration::from_millis(250));
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(calls.get() >= 2, "polled {} time(s)", calls.get());

        a.seed_timeout = Some(Duration::ZERO);
        calls.set(0);
        let got = acquire_seed_with(
            &a,
            |labels: &[&str]| {
                calls.set(calls.get() + 1);
                vec![None; labels.len()]
            },
            || true,
            || false,
        );
        assert!(got.expect("acquire").is_none());
        assert_eq!(calls.get(), 1, "zero still looks once");
    }

    /// seed.slow-medium in ur-test: with the boot disk read at 1 MiB/s, udev
    /// had the CD-ROM queued for longer than the whole wait, and the seed was
    /// missed on about two boots in five. Time udev spends busy is not spent
    /// waiting.
    #[test]
    fn the_seed_wait_does_not_run_while_udev_is_busy() {
        let s = Scratch::new("busy");
        s.write("drive/user-data", b"#cloud-config\n");
        let mut a = args_at(s.dir());
        a.seed_timeout = Some(Duration::from_millis(250));
        let start = Instant::now();
        let busy_for = Duration::from_millis(600);
        let seed = acquire_seed_with(
            &a,
            |labels: &[&str]| {
                let mut found = vec![None; labels.len()];
                if start.elapsed() >= busy_for + Duration::from_millis(100) {
                    found[1] = Some(s.path("drive"));
                }
                found
            },
            || true,
            || start.elapsed() < busy_for,
        )
        .expect("acquire")
        .expect("found once udev had processed it");
        assert_eq!(seed.layout, Layout::NoCloud);

        // Looking once means once, busy or not.
        a.seed_timeout = Some(Duration::ZERO);
        let calls = std::cell::Cell::new(0);
        let got = acquire_seed_with(
            &a,
            |labels: &[&str]| {
                calls.set(calls.get() + 1);
                vec![None; labels.len()]
            },
            || true,
            || true,
        );
        assert!(got.expect("acquire").is_none());
        assert_eq!(calls.get(), 1);
    }

    /// SEC-6: a stick labelled cidata at a later boot of an installed bare
    /// metal machine added an account with sudo.
    #[test]
    fn a_baked_root_on_bare_metal_does_not_search() {
        let s = Scratch::new("baremetal");
        s.write("drive/user-data", b"#cloud-config\n");
        s.write(offline::BAKED_MARKER, b"instance-setup\n");
        let mut a = args_at(s.dir());
        a.seed_timeout = Some(Duration::ZERO);
        let calls = std::cell::Cell::new(0);
        let lookup = |labels: &[&str]| {
            calls.set(calls.get() + 1);
            let mut found = vec![None; labels.len()];
            found[1] = Some(s.path("drive"));
            found
        };

        assert!(
            acquire_seed_with(&a, lookup, || false, || false)
                .expect("acquire")
                .is_none()
        );
        assert_eq!(calls.get(), 0, "the label search ran");
        assert!(
            acquire_seed_with(&a, lookup, || true, || false)
                .expect("acquire")
                .is_some()
        );

        // An explicit seed is the operator's choice, VM or not.
        a.seed.config_drive = Some(s.path("drive"));
        assert!(
            acquire_seed_with(&a, lookup, || false, || false)
                .expect("acquire")
                .is_some()
        );

        // A root that was never baked (live-usb) searches as before.
        std::fs::remove_file(s.path(offline::BAKED_MARKER)).expect("rm");
        a.seed.config_drive = None;
        assert!(
            acquire_seed_with(&a, lookup, || false, || false)
                .expect("acquire")
                .is_some()
        );
    }

    #[test]
    fn the_kernel_command_line_opt_in_is_one_exact_word() {
        assert!(cmdline_opts_in(
            "root=/dev/vda2 instance-setup.seed=search quiet\n"
        ));
        assert!(!cmdline_opts_in("root=/dev/vda2 quiet\n"));
        assert!(!cmdline_opts_in("instance-setup.seed=searchx"));
        assert!(!cmdline_opts_in("xinstance-setup.seed=search"));
    }

    /// The same for a named tree, which is the image-build and debugging path.
    #[test]
    fn an_explicit_config_drive_directory_wins_over_searching() {
        let s = Scratch::new("cdrive");
        s.write("drive/openstack/latest/user_data", b"#cloud-config\n");

        let mut a = args_at(s.dir());
        a.seed.config_drive = Some(s.path("drive"));
        a.seed_timeout = Some(Duration::ZERO);

        let seed = acquire_seed(&a).expect("acquire").expect("some seed");
        assert_eq!(seed.layout, Layout::OpenStack);
    }

    /// mount(2) answered an image file with "Block device required", which
    /// says nothing about what to do instead.
    #[test]
    fn an_image_file_names_the_losetup_step() {
        let s = Scratch::new("imgfile");
        s.write("seed.iso", b"not mounted");
        let mut a = args_at(s.dir());
        a.seed.config_drive = Some(s.path("seed.iso"));
        let e = acquire_seed(&a).expect_err("image file");
        assert!(
            e.to_string().contains("losetup --find --show --read-only"),
            "{e}"
        );
        assert!(!s.path("run").exists(), "tried to mount");
    }

    /// A named tree that carries none of the documents is not a seed, and that
    /// is an error here rather than a silent fall-through to the label search:
    /// the operator named it, so they meant it.
    #[test]
    fn an_explicit_config_drive_that_is_not_a_seed_is_an_error() {
        let s = Scratch::new("notseed");
        s.write("drive/unrelated", b"x");

        let mut a = args_at(s.dir());
        a.seed.config_drive = Some(s.path("drive"));
        a.seed_timeout = Some(Duration::ZERO);

        assert!(acquire_seed(&a).is_err());
    }
}

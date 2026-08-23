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

mod args;
mod atomic;
mod datasource;
mod ids;
mod interpret;
mod map;
mod mount;
mod repos;
mod sink;
mod userdb;

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::process::ExitCode;

use args::{Args, Mode};
use datasource::{Layout, Seed};

/// Where a seed gets mounted, relative to the sink root. Under `run/` because
/// it is transient by definition and must not survive into the booted system.
///
/// Relative to `--root` rather than absolute, for the same reason the sink is:
/// one code path, pointed at `/` in production and at a staging tree under
/// test and in offline mode.
const MOUNTPOINT: &str = "run/instance-setup/seed";

/// How long to wait for a seed device to appear before concluding there is
/// none, and how often to look.
///
/// This unit is `After=local-fs.target`, and `local-fs.target` is *not*
/// ordered after udev finishes coldplug -- observed in a real boot,
/// `systemd-udev-trigger.service` completes after it. So the by-label symlink
/// may not exist yet at the instant we first look.
///
/// The window is worst on an image with no initramfs (urlinux runs `NoInitrd`)
/// whose block driver is a module: nothing autoloads it until udev processes
/// the coldplug event. Making the driver builtin shrinks the window; only
/// waiting closes it. Doing both is the belt and braces this deserves, because
/// the failure mode is a silent no-seed boot on a locked-root instance.
///
/// The cost is paid only when there is genuinely no seed, which is why it is
/// seconds rather than a minute, and why `--seed-timeout 0` exists for images
/// that never carry one.
const SEED_WAIT_DEFAULT: Duration = Duration::from_secs(5);
const SEED_POLL: Duration = Duration::from_millis(100);

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The credential the ordering probe writes: a `tmpfiles.d` line that creates a
/// marker file.
///
/// `tmpfiles.extra` is the right probe because `systemd-tmpfiles-setup.service`
/// already carries `ImportCredential=tmpfiles.*` in stock systemd. So the
/// marker existing after a boot proves the whole chain end to end -- we ran
/// early enough, the credential landed in the store, and an *unmodified*
/// consumer unit picked it up -- which is exactly the property PLAN.md 5.1
/// says must never require patching a unit to obtain.
const PROBE_CREDENTIAL: &str = "tmpfiles.extra";
const PROBE_MARKER: &str = "/run/instance-setup-ordering-probe";

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("instance-setup: {e}");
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
            Some((seed, held)) => {
                print!("{}", seed.summary());
                // Unmount explicitly rather than letting Drop do it silently:
                // a seed left mounted is what PLAN.md 9 says must not outlive
                // the run, so a failure to release it is worth an exit code.
                if let Some(held) = held {
                    held.unmount()?;
                }
                Ok(ExitCode::SUCCESS)
            }
            None => {
                eprintln!("<5>instance-setup: no seed found");
                Ok(ExitCode::FAILURE)
            }
        },

        // The mapping table is M3. Until then the binary refuses rather than
        // exiting 0 having provisioned nothing: a silent success here is
        // indistinguishable, from the outside, from a seed that was read and
        // found empty.
        Mode::Run => provision(&args),
    }
}

/// Locate a seed and read its documents.
///
/// Returns the mount guard alongside the seed so the caller controls when the
/// seed is unmounted. The documents are already read into memory by then, so
/// dropping it immediately would be correct too -- but returning it keeps the
/// lifetime explicit rather than relying on that staying true.
fn acquire_seed(args: &Args) -> io::Result<Option<(Seed, Option<mount::Mounted>)>> {
    // Explicit document files win over everything, including a named config
    // drive: they are the narrowest thing the operator can have meant. Both
    // were parsed and documented in --help from the start and neither was ever
    // read here, so `--user-data-file` silently searched by label and reported
    // "no seed found" -- the worst shape a dead flag can take, since the
    // message describes a real condition and gives no hint the flag was
    // ignored.
    if args.seed.user_data_file.is_some() || args.seed.metadata_file.is_some() {
        return acquire_from_files(args).map(Some);
    }

    // An explicitly named tree or device wins over searching, as it did in ucd:
    // it is the image-build and debugging path, not a datasource.
    if let Some(explicit) = args.seed.config_drive.as_ref() {
        return acquire_from(explicit, &args.root).map(Some);
    }

    let timeout = args.seed_timeout.unwrap_or(SEED_WAIT_DEFAULT);
    let start = Instant::now();
    let mut waited = false;
    loop {
        for layout in Layout::ALL {
            let Some(device) = datasource::device_for_label(layout.label()) else {
                continue;
            };
            if waited {
                eprintln!(
                    "<5>instance-setup: {} appeared after {:.1}s",
                    layout.label(),
                    start.elapsed().as_secs_f32()
                );
            }
            eprintln!(
                "<6>instance-setup: {} seed on {}",
                layout.label(),
                device.display()
            );
            let (seed, held) = acquire_from(&device, &args.root)?;
            return Ok(Some((seed, held)));
        }

        if start.elapsed() >= timeout {
            if !timeout.is_zero() {
                eprintln!(
                    "<5>instance-setup: no seed device after {:.1}s",
                    timeout.as_secs_f32()
                );
            }
            return Ok(None);
        }
        waited = true;
        std::thread::sleep(SEED_POLL);
    }
}

/// Assemble a seed from documents named directly on the command line.
///
/// The layout is reported as NoCloud because it decides nothing here -- it
/// selects document *paths* within a seed tree, and these paths came from the
/// operator. Nothing is mounted, so there is no guard to return.
fn acquire_from_files(args: &Args) -> io::Result<(Seed, Option<mount::Mounted>)> {
    let read = |p: &Option<PathBuf>| -> io::Result<Option<Vec<u8>>> {
        match p {
            Some(path) => std::fs::read(path)
                .map(Some)
                .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
            None => Ok(None),
        }
    };
    Ok((
        Seed {
            layout: Layout::NoCloud,
            meta_data: read(&args.seed.metadata_file)?,
            user_data: read(&args.seed.user_data_file)?,
            network_config: None,
        },
        None,
    ))
}

/// Read a seed from `path`, which may be an already-unpacked directory or a
/// block device / image file to mount.
fn acquire_from(path: &Path, root: &Path) -> io::Result<(Seed, Option<mount::Mounted>)> {
    if path.is_dir() {
        let seed = Seed::detect(path)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: no seed documents found", path.display()),
            )
        })?;
        return Ok((seed, None));
    }

    let held = mount::Mounted::new(path, &root.join(MOUNTPOINT))?;
    let seed = Seed::detect(held.path())?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: mounted, but carries no seed documents", path.display()),
        )
    })?;
    Ok((seed, Some(held)))
}

/// Read the seed, map it, write the result.
///
/// "Fail loud, boot anyway" (PLAN.md 9) is expressed in two places: the unit
/// is only `Wants`ed by `sysinit.target` so a non-zero exit here never blocks
/// the boot, and no output is written until the whole document has parsed --
/// so a parse error cannot leave a half-applied user record.
fn provision(args: &Args) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let Some((seed, held)) = acquire_seed(args)? else {
        // Not an error. An instance booted with no seed attached is a normal
        // thing, and PLAN.md 5.3 has this running on every boot.
        eprintln!("<5>instance-setup: no seed found, nothing to do");
        return Ok(ExitCode::SUCCESS);
    };

    let user_data = seed.user_data.clone();
    // Release the seed before writing anything: the documents are in memory,
    // and PLAN.md 9 wants a hostile filesystem unmounted at the first moment
    // it is no longer needed.
    if let Some(held) = held {
        held.unmount()?;
    }

    let Some(user_data) = user_data else {
        eprintln!("<5>instance-setup: seed carries no user-data, nothing to map");
        return Ok(ExitCode::SUCCESS);
    };

    // Bytes off an unauthenticated medium are not necessarily UTF-8.
    let text = String::from_utf8(user_data)
        .map_err(|_| "user-data is not valid UTF-8".to_string())?;

    if text.starts_with("#!") {
        // M5 gives shell-script user-data a generated oneshot to run in.
        eprintln!("<4>instance-setup: script user-data lands with M5, skipped");
        return Ok(ExitCode::SUCCESS);
    }

    let cfg = interpret::cloud_config::CloudConfig::parse(&text)?;
    let mapped = map::map(&cfg, &args.root);

    for w in &mapped.warnings {
        eprintln!("<4>instance-setup: {w}");
    }

    let written = sink::Sink::new(&args.root).apply(&mapped.outputs)?;
    for p in &written {
        eprintln!("<6>instance-setup: wrote {}", p.display());
    }
    eprintln!(
        "<6>instance-setup: {} file(s) written, {} warning(s)",
        written.len(),
        mapped.warnings.len()
    );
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

    let mut failed = 0;
    for argv in &commands {
        let Some((program, rest)) = argv.split_first() else {
            continue;
        };
        // argv, never a shell: every element here came from an unauthenticated
        // seed.
        match std::process::Command::new(program).args(rest).status() {
            Ok(st) if st.success() => eprintln!("<6>instance-setup: ran {program}"),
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

/// Write the probe credential and report where it went.
///
/// Logging goes to stderr with a syslog priority prefix, which the journal
/// parses into a real priority. The unit sends stderr to journal *and* console:
/// on a locked-root instance whose provisioning failed, the console is the only
/// window anyone has.
fn ordering_probe(args: &Args) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let sink = sink::Sink::new(&args.root);
    let line = format!("f {PROBE_MARKER} 0644 root root - instance-setup {VERSION}\n");
    let path = sink.write_credential(PROBE_CREDENTIAL, line.as_bytes())?;

    eprintln!("<6>instance-setup: wrote {}", path.display());
    eprintln!(
        "<6>instance-setup: if ordering is correct, {PROBE_MARKER} exists once \
         systemd-tmpfiles-setup.service has run"
    );
    Ok(ExitCode::SUCCESS)
}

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
mod mount;
mod sink;

use std::io;
use std::path::Path;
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
        Mode::Run => Err("no mapping table yet; keywords land with M3".into()),
    }
}

/// Locate a seed and read its documents.
///
/// Returns the mount guard alongside the seed so the caller controls when the
/// seed is unmounted. The documents are already read into memory by then, so
/// dropping it immediately would be correct too -- but returning it keeps the
/// lifetime explicit rather than relying on that staying true.
fn acquire_seed(args: &Args) -> io::Result<Option<(Seed, Option<mount::Mounted>)>> {
    // An explicitly named tree or device wins over searching, as it did in ucd:
    // it is the image-build and debugging path, not a datasource.
    if let Some(explicit) = args.seed.config_drive.as_ref() {
        return acquire_from(explicit, &args.root).map(Some);
    }

    for layout in Layout::ALL {
        let Some(device) = datasource::device_for_label(layout.label()) else {
            continue;
        };
        eprintln!(
            "<6>instance-setup: {} seed on {}",
            layout.label(),
            device.display()
        );
        let (seed, held) = acquire_from(&device, &args.root)?;
        return Ok(Some((seed, held)));
    }
    Ok(None)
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

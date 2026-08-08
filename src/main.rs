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
mod sink;

use std::process::ExitCode;

use args::{Args, Mode};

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

        // The datasource layer is M2 and the mapping table is M3. Until then
        // the binary refuses rather than exiting 0 having provisioned nothing:
        // a silent success here is indistinguishable, from the outside, from a
        // seed that was read and found empty.
        Mode::Dump | Mode::Run => {
            Err("no datasource support yet; the seed reader lands with M2".into())
        }
    }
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

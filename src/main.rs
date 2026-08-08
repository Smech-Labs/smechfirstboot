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
// The sink is the first consumer, and it lands with M3. Drop this attribute
// then.
#[allow(dead_code)]
mod atomic;

use std::process::ExitCode;

use args::{Args, Mode};

const VERSION: &str = env!("CARGO_PKG_VERSION");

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
        // The datasource layer is M2 and the mapping table is M3. Until then
        // the binary refuses rather than exiting 0 having provisioned nothing:
        // a silent success here is indistinguishable, from the outside, from a
        // seed that was read and found empty.
        Mode::Dump | Mode::Run => {
            Err("no datasource support yet; this build is the M0 scaffold".into())
        }
    }
}

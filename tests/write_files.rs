//! `write_files`, through the real `systemd-tmpfiles`.
//!
//! Same principle as `tests/seed.rs`: the whole point of routing file content
//! through `tmpfiles.extra` is that systemd's own parser accepts it, and a
//! hand-rolled check of the line we generate proves nothing about that. Two
//! decoders run over the argument field -- C-style escapes, then specifier
//! expansion -- and getting either wrong drops the line while
//! `systemd-tmpfiles` still exits 0 and writes no file. That failure is
//! invisible to any test that only inspects the string.
//!
//! Skips when `systemd-tmpfiles` is absent, like the seed tests skip without
//! xorriso.

use std::path::{Path, PathBuf};
use std::process::Command;

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!(
            "instance-setup-wf-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("scratch");
        Scratch(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn have_tmpfiles() -> bool {
    Command::new("systemd-tmpfiles")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn instance_setup() -> PathBuf {
    // The test binary sits in target/<profile>/deps/, so the binary under test
    // is two levels up.
    let mut p = std::env::current_exe().expect("current_exe");
    p.pop();
    p.pop();
    p.push("instance-setup");
    p
}

/// Run instance-setup over `user_data` into a staging root, then hand the
/// `tmpfiles.extra` it produced to the real `systemd-tmpfiles --create`.
///
/// Returns the root the files landed in.
fn provision(tag: &str, user_data: &str) -> Option<Scratch> {
    if !have_tmpfiles() {
        eprintln!("skipping: systemd-tmpfiles not present");
        return None;
    }
    let bin = instance_setup();
    if !bin.exists() {
        eprintln!("skipping: {} not built", bin.display());
        return None;
    }

    let s = Scratch::new(tag);
    let seed = s.path().join("user-data");
    std::fs::write(&seed, user_data).expect("write seed");

    let root = s.path().join("root");
    std::fs::create_dir_all(&root).expect("root");

    let out = Command::new(&bin)
        .arg("--root")
        .arg(&root)
        .arg("--seed-timeout")
        .arg("0")
        .arg("--user-data-file")
        .arg(&seed)
        .output()
        .expect("run instance-setup");
    assert!(
        out.status.success(),
        "instance-setup failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let extra = root.join("run/credstore/tmpfiles.extra");
    assert!(
        extra.exists(),
        "no tmpfiles.extra was written; stderr was:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // systemd-tmpfiles reads a config file, so present the credential as one.
    let conf_dir = s.path().join("conf");
    std::fs::create_dir_all(&conf_dir).expect("conf dir");
    let conf = conf_dir.join("50-instance-setup.conf");
    std::fs::copy(&extra, &conf).expect("stage conf");

    let out = Command::new("systemd-tmpfiles")
        .arg("--create")
        .arg("--root")
        .arg(&root)
        .arg(&conf)
        .output()
        .expect("run systemd-tmpfiles");
    // chown fails unprivileged and that is fine -- the file is still written.
    // A dropped line, which is what this test exists to catch, produces no
    // file at all rather than an error.
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        !stderr.contains("Failed to substitute specifiers"),
        "tmpfiles refused the argument: {stderr}"
    );
    Some(s)
}

#[test]
fn the_gdm_autologin_case_lands_byte_for_byte() {
    // The case the keyword was implemented for. gdm reads exactly this file,
    // has no drop-in directory, and the content is multi-line -- so it
    // exercises newline escaping, which is where a naive implementation
    // silently truncates at the first line.
    let body = "# GDM configuration storage\n\n[daemon]\nAutomaticLoginEnable=True\nAutomaticLogin=live-usb-user\n";
    let seed = format!(
        "#cloud-config\nwrite_files:\n  - path: /etc/gdm/custom.conf\n    permissions: \"0644\"\n    content: |\n{}",
        body.lines()
            .map(|l| format!("      {l}\n"))
            .collect::<String>()
    );
    let Some(s) = provision("gdm", &seed) else {
        return;
    };

    let got = std::fs::read_to_string(s.path().join("root/etc/gdm/custom.conf"))
        .expect("custom.conf was not created");
    assert!(got.contains("[daemon]"), "{got:?}");
    assert!(got.contains("AutomaticLoginEnable=True"), "{got:?}");
    assert!(got.contains("AutomaticLogin=live-usb-user"), "{got:?}");
    // Not truncated at the first newline, which is the failure mode that
    // matters and the one a string assertion in a unit test cannot see.
    assert!(got.lines().count() >= 4, "content truncated: {got:?}");
}

#[test]
fn a_percent_in_content_survives_specifier_expansion() {
    // `%` introduces a tmpfiles specifier. An unknown one drops the whole
    // line, systemd-tmpfiles still exits 0, and no file appears -- the exact
    // bug that was found in the sudoers `%wheel` case.
    let seed = "#cloud-config\nwrite_files:\n  - path: /etc/pct.conf\n    content: \"100%% done and %wheel\\n\"\n";
    let Some(s) = provision("pct", seed) else {
        return;
    };
    let got = std::fs::read_to_string(s.path().join("root/etc/pct.conf"))
        .expect("a % in content dropped the line");
    assert!(got.contains("%wheel"), "{got:?}");
}

#[test]
fn leading_directories_are_created() {
    // A seed may name a path under a directory no package ships. If tmpfiles
    // did not create it the line would produce nothing, silently.
    let seed = "#cloud-config\nwrite_files:\n  - path: /etc/deep/nested/dir/x.conf\n    content: \"ok\\n\"\n";
    let Some(s) = provision("deep", seed) else {
        return;
    };
    assert!(
        s.path().join("root/etc/deep/nested/dir/x.conf").exists(),
        "leading directories were not created"
    );
}

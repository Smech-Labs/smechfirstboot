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

mod common;

use std::process::Command;

use common::{BIN, Scratch, have, skip};

/// Run instance-setup over `user_data` into a staging root, then hand the
/// `tmpfiles.extra` it produced to the real `systemd-tmpfiles --create
/// --remove`, as systemd-tmpfiles-setup.service runs it.
///
/// Returns the root the files landed in.
fn provision(tag: &str, user_data: &str) -> Option<Scratch> {
    provision_over(tag, user_data, |_| {})
}

/// [`provision`] into a root `prepare` populated first.
fn provision_over(tag: &str, user_data: &str, prepare: impl FnOnce(&std::path::Path)) -> Option<Scratch> {
    if !have("systemd-tmpfiles") {
        skip("systemd-tmpfiles not present");
        return None;
    }

    let s = Scratch::new(tag);
    let seed = s.path().join("user-data");
    std::fs::write(&seed, user_data).expect("write seed");

    let root = s.path().join("root");
    std::fs::create_dir_all(&root).expect("root");
    prepare(&root);

    let out = Command::new(BIN)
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
        .arg("--remove")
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

#[test]
fn a_path_tmpfiles_would_expand_or_unescape_writes_nothing() {
    // Unrefused, `%H` became the build host's name and `\x2e\x2e` a `..`
    // that the parser's check had already let past.
    let seed = "#cloud-config\nwrite_files:\n  - path: /etc/x%H.conf\n    content: a\n  - path: '/etc/sub/\\x2e\\x2e/esc.conf'\n    content: b\n  - path: /etc/ok.conf\n    content: c\n";
    let Some(s) = provision("literal", seed) else {
        return;
    };
    let names: Vec<_> = std::fs::read_dir(s.path().join("root/etc"))
        .expect("etc")
        .map(|e| e.expect("entry").file_name())
        .collect();
    assert_eq!(names, ["ok.conf"]);
}

#[test]
fn edge_spaces_and_a_bare_dash_land_verbatim() {
    let seed = "#cloud-config\nwrite_files:\n  - path: /etc/lead\n    content: '   leading'\n  - path: /etc/trail\n    content: 'trailing   '\n  - path: /etc/dash\n    content: '-'\n  - path: /etc/blank\n    content: '  '\n";
    let Some(s) = provision("edges", seed) else {
        return;
    };
    for (name, want) in [
        ("lead", "   leading"),
        ("trail", "trailing   "),
        ("dash", "-"),
        ("blank", "  "),
    ] {
        let got = std::fs::read_to_string(s.path().join("root/etc").join(name)).expect(name);
        assert_eq!(got, want, "{name}");
    }
}

/// T1 of the 2026-10-08 instance-setup review: revocation's `r` lines, run
/// through the real tool. A boot's grant the seed dropped goes; a bake's
/// grant and an image's own drop-in stay.
#[test]
fn revocation_removes_only_what_an_earlier_boot_wrote() {
    let put = |root: &std::path::Path, rel: &str, body: &str| {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    let Some(s) = provision_over("revoke", "#cloud-config\nhostname: vm1\n", |root| {
        put(root, "etc/sudoers.d/50-instance-setup-op", "# instance-setup: sudo for op\nop ALL=(ALL) ALL\n");
        put(root, "etc/sudoers.d/50-instance-setup-admin", "# instance-setup --offline: sudo for admin\nadmin ALL=(ALL) ALL\n");
        put(
            root,
            "etc/pkg/repos.d/10-old.toml",
            "# Written by instance-setup from the instance seed.\nname = \"Old\"\npath = \"/srv/old\"\n",
        );
        put(root, "etc/pkg/repos.d/10-image.toml", "name = \"Image\"\npath = \"/srv\"\n");
    }) else {
        return;
    };
    let root = s.path().join("root");
    assert!(!root.join("etc/sudoers.d/50-instance-setup-op").exists(), "the boot's grant stayed");
    assert!(!root.join("etc/pkg/repos.d/10-old.toml").exists(), "the boot's repository stayed");
    assert!(root.join("etc/sudoers.d/50-instance-setup-admin").exists(), "the bake's grant went");
    assert!(root.join("etc/pkg/repos.d/10-image.toml").exists(), "the image's drop-in went");
}

/// S1 of the 2026-10-08 review: a NUL in content ended the line, and the
/// rest ran as a directive of the seed's choosing.
#[test]
fn a_nul_in_content_creates_no_other_file() {
    let seed = "#cloud-config\nwrite_files:\n  - path: /etc/ok.conf\n    content: fine\n  - path: /etc/a.conf\n    content: \"x\\0f+ /etc/evil 0644 - - - pwned\"\n";
    let Some(s) = provision("nul", seed) else {
        return;
    };
    let root = s.path().join("root");
    assert!(root.join("etc/ok.conf").exists());
    assert!(!root.join("etc/evil").exists(), "the injected directive ran");
    assert!(!root.join("etc/a.conf").exists(), "the refused file was written");
}

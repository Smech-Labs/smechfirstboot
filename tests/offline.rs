//! `--offline`, through the built binary, the way compose-disk calls it.
//!
//! The ownership half only means something as root; unprivileged, the same
//! run must refuse before it writes anything. Run it both ways.

mod common;

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Output};

use common::{Scratch, have, instance_setup_bin};

const LIVE_INSTALL_SEED: &str = "#cloud-config
hostname: box
users:
  - name: sofar
    shell: /bin/bash
    passwd: '$y$j9T$salt$hash'
    lock_passwd: false
    sudo: ALL=(ALL) ALL
    groups:
      - wheel
      - video
      - audio
      - input
";

fn run(args: &[&str]) -> Option<Output> {
    let bin = instance_setup_bin();
    if !bin.exists() {
        eprintln!("skipping: {} not built", bin.display());
        return None;
    }
    Some(Command::new(bin).args(args).output().expect("run"))
}

fn target(s: &Scratch) -> (String, String) {
    let root = s.path().join("root");
    let w = |rel: &str, body: &str| {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, body).expect("write");
    };
    w("etc/passwd", "root:x:0:0::/root:/bin/bash\n");
    w(
        "etc/group",
        "root:x:0:\nwheel:x:10:\nvideo:x:39:\naudio:x:63:\ninput:x:104:\n",
    );
    w("etc/skel/.bashrc", "# skel\n");
    std::fs::create_dir_all(root.join("home")).expect("home");
    let ud = s.path().join("user-data");
    std::fs::write(&ud, LIVE_INSTALL_SEED).expect("seed");
    (root.display().to_string(), ud.display().to_string())
}

fn owner_and_mode(p: &Path) -> (u32, u32, u32) {
    let m = std::fs::symlink_metadata(p).expect("stat");
    (m.uid(), m.gid(), m.permissions().mode() & 0o7777)
}

#[test]
fn offline_without_a_root_is_refused() {
    let s = Scratch::new("offline-noroot");
    let (_, ud) = target(&s);
    let Some(out) = run(&["--offline", "-u", &ud]) else {
        return;
    };
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("--root"),
        "{out:?}"
    );
}

#[test]
fn the_live_install_seed_bakes_with_real_ownership() {
    let visudo = ["/usr/sbin/visudo", "/usr/bin/visudo"]
        .iter()
        .any(|p| Path::new(p).exists());
    if !visudo && !have("visudo") {
        eprintln!("skipping: the seed's sudo line needs visudo to validate");
        return;
    }
    let s = Scratch::new("offline-seed");
    let (root, ud) = target(&s);
    let Some(out) = run(&["--offline", "--root", &root, "-u", &ud]) else {
        return;
    };
    let root = Path::new(&root);

    if !rustix::process::geteuid().is_root() {
        assert!(!out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("needs root"),
            "{out:?}"
        );
        assert!(!root.join("etc/userdb").exists(), "refused before writing");
        eprintln!("unprivileged: checked the refusal; run as root for the rest");
        return;
    }

    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        owner_and_mode(&root.join("home/sofar")),
        (1000, 1000, 0o700)
    );
    assert_eq!(
        owner_and_mode(&root.join("home/sofar/.bashrc")),
        (1000, 1000, 0o644)
    );
    assert_eq!(
        owner_and_mode(&root.join("etc/sudoers.d/50-instance-setup-sofar")),
        (0, 0, 0o440)
    );
    assert_eq!(
        owner_and_mode(&root.join("etc/userdb/sofar.user-privileged")),
        (0, 0, 0o600)
    );
    assert_eq!(
        std::fs::read_to_string(root.join("etc/hostname")).expect("hostname"),
        "box\n"
    );
    assert!(root.join("etc/userdb/sofar:wheel.membership").is_file());
    assert!(root.join("etc/instance-setup/baked").is_file());
}

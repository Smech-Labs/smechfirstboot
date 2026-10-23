//! Build real seed images and read them back.
//!
//! These make an actual iso9660 and an actual vfat filesystem with the tools a
//! cloud operator would use, because the entire point of the datasource layer
//! is that it works against a real medium. A hand-rolled fake filesystem would
//! prove nothing about that -- PLAN.md section 10 says so explicitly.
//!
//! The tools ship in `xorriso`/`genisoimage` and `dosfstools`; the tests skip
//! when they are absent rather than failing on a machine that lacks them. Skip
//! pattern copied from boot-manager's tests/extract_mounter.rs, which does the
//! same for erofs.
//!
//! Mounting needs privilege, so the tests that mount skip unless they can. The
//! ones that do not mount -- building the image, and reading an unpacked tree --
//! run everywhere, which is the payoff for keeping mount.rs thin.

mod common;

use std::path::Path;
use std::process::Command;

use common::{BIN, Scratch, have, skip, tool};

/// The iso9660 writer to use, whichever is installed.
fn iso_tool() -> Option<&'static str> {
    ["xorrisofs", "genisoimage", "mkisofs"]
        .into_iter()
        .find(|t| have(t))
}

// Document bodies as constants, so the size assertions are derived rather than
// hand-counted -- a wrong hand-counted literal fails for a reason that has
// nothing to do with the code under test.
const OS_META: &[u8] = br#"{"uuid":"deadbeef","hostname":"seed-test"}"#;
const OS_USER: &[u8] = b"#cloud-config\nhostname: seed-test\n";
const NC_META: &[u8] = b"instance-id: i-0123456789\n";
const NC_USER: &[u8] = b"#cloud-config\nusers:\n  - name: op\n";
const NC_NET: &[u8] = b"version: 2\n";

/// Lay out an OpenStack config drive in `dir`.
fn openstack_tree(dir: &Path) {
    let latest = dir.join("openstack/latest");
    std::fs::create_dir_all(&latest).expect("mkdir");
    std::fs::write(latest.join("meta_data.json"), OS_META).expect("write");
    std::fs::write(latest.join("user_data"), OS_USER).expect("write");
}

/// Lay out a NoCloud seed in `dir`.
fn nocloud_tree(dir: &Path) {
    std::fs::write(dir.join("meta-data"), NC_META).expect("write");
    std::fs::write(dir.join("user-data"), NC_USER).expect("write");
    std::fs::write(dir.join("network-config"), NC_NET).expect("write");
}

/// Build an iso9660 image of `src` labelled `label`.
fn build_iso(tool: &str, src: &Path, label: &str, out: &Path) {
    let o = Command::new(tool)
        .args(["-V", label, "-J", "-r", "-o"])
        .arg(out)
        .arg(src)
        .output()
        .expect("run iso tool");
    assert!(
        o.status.success(),
        "{tool}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
}

/// Build a vfat image of `src` labelled `label`.
///
/// mkfs.vfat only makes an empty filesystem; the files go in with `mcopy` from
/// mtools, which needs no privilege. Without mtools this returns false and the
/// caller skips.
fn build_vfat(src: &Path, label: &str, out: &Path) -> bool {
    let (Some(mkfs), true) = (tool("mkfs.vfat"), have("mcopy")) else {
        return false;
    };
    // 1 MiB is comfortably above the minimum vfat size and far above any seed.
    let o = Command::new(mkfs)
        .args(["-C", "-n", label])
        .arg(out)
        .arg("1024")
        .output()
        .expect("run mkfs.vfat");
    assert!(
        o.status.success(),
        "mkfs.vfat: {}",
        String::from_utf8_lossy(&o.stderr)
    );

    // Copy the tree in. -s makes mcopy recurse, -i names the image.
    for entry in std::fs::read_dir(src).expect("readdir") {
        let entry = entry.expect("entry");
        let o = Command::new("mcopy")
            .arg("-s")
            .arg("-i")
            .arg(out)
            .arg(entry.path())
            .arg("::")
            .output()
            .expect("run mcopy");
        assert!(
            o.status.success(),
            "mcopy: {}",
            String::from_utf8_lossy(&o.stderr)
        );
    }
    true
}

/// Run `--dump` against a path and return (success, stdout).
fn dump(path: &Path) -> (bool, String) {
    let out = Command::new(BIN)
        .arg("--dump")
        .arg("--openstack-config-drive")
        .arg(path)
        .output()
        .expect("run instance-setup");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

/// `--dump` of an image under `root`, then assert the seed did not stay
/// mounted: a test that only reads stdout passes with the seed left behind.
/// `--dump --root root` of `image`, which mount(2) only takes as a block
/// device, so it goes on a loop device first.
fn dump_on_loop(root: &Path, image: &Path) -> std::process::Output {
    let lo = Command::new("losetup")
        .args(["--find", "--show", "--read-only"])
        .arg(image)
        .output()
        .expect("run losetup");
    assert!(
        lo.status.success(),
        "losetup: {}",
        String::from_utf8_lossy(&lo.stderr)
    );
    let dev = String::from_utf8_lossy(&lo.stdout).trim().to_string();
    let out = Command::new(BIN)
        .arg("--dump")
        .arg("--root")
        .arg(root)
        .arg("--openstack-config-drive")
        .arg(&dev)
        .output()
        .expect("run instance-setup");
    let _ = Command::new("losetup").arg("--detach").arg(&dev).status();
    out
}

fn dump_image(root: &Path, image: &Path) -> (bool, String) {
    let out = dump_on_loop(root, image);
    if !out.status.success() {
        eprintln!("{}", String::from_utf8_lossy(&out.stderr));
    }
    let mountpoint = root.join("run/instance-setup/seed");
    let dev = |p: &Path| std::os::unix::fs::MetadataExt::dev(&std::fs::metadata(p).expect("stat"));
    assert_eq!(
        dev(&mountpoint),
        dev(mountpoint.parent().expect("parent")),
        "the seed is still mounted"
    );
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

/// Can this process mount?
///
/// Asking the kernel by attempting a bogus mount does not work: it validates
/// paths before capabilities, so an unprivileged caller gets ENOENT and looks
/// capable. Ask for the uid instead. A non-root caller that does hold
/// CAP_SYS_ADMIN will skip these rather than run them, which is the safe way
/// round.
fn can_mount() -> bool {
    rustix::process::geteuid().is_root()
}

#[test]
fn dump_reads_an_openstack_tree() {
    let s = Scratch::new("os-tree");
    openstack_tree(s.path());
    let (ok, out) = dump(s.path());
    assert!(ok, "--dump failed: {out}");
    assert!(out.contains("layout: config-2"), "{out}");
    assert!(
        out.contains(&format!("meta-data: {} bytes", OS_META.len())),
        "{out}"
    );
    assert!(
        out.contains(&format!("user-data: {} bytes", OS_USER.len())),
        "{out}"
    );
}

#[test]
fn dump_reads_a_nocloud_tree() {
    let s = Scratch::new("nc-tree");
    nocloud_tree(s.path());
    let (ok, out) = dump(s.path());
    assert!(ok, "--dump failed: {out}");
    assert!(out.contains("layout: cidata"), "{out}");
    assert!(
        out.contains(&format!("network-config: {} bytes", NC_NET.len())),
        "{out}"
    );
    assert!(
        out.contains(&format!("user-data: {} bytes", NC_USER.len())),
        "{out}"
    );
    assert!(
        out.contains(&format!("meta-data: {} bytes", NC_META.len())),
        "{out}"
    );
}

#[test]
fn dump_rejects_a_tree_that_is_not_a_seed() {
    let s = Scratch::new("not-a-seed");
    std::fs::write(s.path().join("readme.txt"), b"nothing to see").expect("write");
    let (ok, _) = dump(s.path());
    assert!(
        !ok,
        "a directory with no seed documents must not dump clean"
    );
}

#[test]
fn openstack_iso9660_round_trips() {
    let Some(tool) = iso_tool() else {
        skip("no iso9660 writer (xorrisofs/genisoimage/mkisofs)");
        return;
    };
    let s = Scratch::new("os-iso");
    let src = s.path().join("src");
    std::fs::create_dir_all(&src).expect("mkdir");
    openstack_tree(&src);
    let iso = s.path().join("config-2.iso");
    build_iso(tool, &src, "config-2", &iso);
    assert!(iso.metadata().expect("stat").len() > 0);

    if !can_mount() {
        skip("cannot mount unprivileged; image built and verified non-empty");
        return;
    }
    let (ok, out) = dump_image(s.path(), &iso);
    assert!(ok, "--dump on a real iso9660 failed: {out}");
    assert!(out.contains("layout: config-2"), "{out}");
}

#[test]
fn nocloud_vfat_round_trips() {
    if !have("mkfs.vfat") {
        skip("dosfstools not installed");
        return;
    }
    let s = Scratch::new("nc-vfat");
    let src = s.path().join("src");
    std::fs::create_dir_all(&src).expect("mkdir");
    nocloud_tree(&src);
    let img = s.path().join("cidata.img");
    if !build_vfat(&src, "cidata", &img) {
        skip("mtools not installed");
        return;
    }
    assert!(img.metadata().expect("stat").len() > 0);

    if !can_mount() {
        skip("cannot mount unprivileged; image built and verified non-empty");
        return;
    }
    let (ok, out) = dump_image(s.path(), &img);
    assert!(ok, "--dump on a real vfat failed: {out}");
    assert!(out.contains("layout: cidata"), "{out}");
}

/// An image that is neither iso9660 nor vfat must fail naming both attempts,
/// so "not a seed" is distinguishable from "the driver is missing from the
/// kernel" -- the silent-no-seed-boot failure PLAN.md 5.2 warns about.
#[test]
fn an_unrecognisable_image_names_every_filesystem_tried() {
    if !can_mount() {
        skip("cannot mount unprivileged");
        return;
    }
    let s = Scratch::new("garbage");
    let img = s.path().join("garbage.img");
    std::fs::write(&img, vec![0u8; 1024 * 1024]).expect("write");
    let out = dump_on_loop(s.path(), &img);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("iso9660"), "{err}");
    assert!(err.contains("vfat"), "{err}");
}

/// journald stores an unprefixed line at info, so `journalctl -p err` on a
/// locked-root instance whose run failed showed nothing.
#[test]
fn a_failed_run_is_logged_at_err() {
    let s = Scratch::new("fatal");
    let ud = s.path().join("user-data");
    std::fs::write(&ud, "- not\n- a mapping\n").expect("write");
    let out = Command::new(BIN)
        .arg("--root")
        .arg(s.path())
        .arg("-u")
        .arg(&ud)
        .output()
        .expect("run instance-setup");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.starts_with("<3>instance-setup: "), "{stderr}");
}

/// The units send stderr to the console and stdout to the journal only. A
/// console line during boot wipes the firmware logo, so a clean run must put
/// nothing on stderr.
#[test]
fn a_clean_run_keeps_progress_off_stderr() {
    let s = Scratch::new("clean");
    let ud = s.path().join("user-data");
    std::fs::write(&ud, OS_USER).expect("write");
    let out = Command::new(BIN)
        .arg("--root")
        .arg(s.path())
        .arg("-u")
        .arg(&ud)
        .output()
        .expect("run instance-setup");
    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.is_empty(), "{stderr}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("<6>instance-setup: wrote "), "{stdout}");
}

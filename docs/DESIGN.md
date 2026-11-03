# instance-setup -- design

Successor in scope, not in name, to `micro-config-drive` (binary `ucd`), which
Intel archived on 2025-08-07 at commit `537f727`, tag v48. A clone of that final
state is at `~/git/clr-cloud-init` and is the reference for input format and
prior art throughout.

Author: Auke Kok <sofar@foo-projects.org>. GPL-3.0-or-later.

`ucd` carried an OpenSSL linking exception. `instance-setup` links no OpenSSL,
so the exception does not carry over.

PLAN.md is the brief and holds the milestones, the scope boundary and the
maintainer decisions. This document records the decisions taken while building,
with the measurements behind them.


## 1. Shape

Four stages, four modules, each independently testable:

```
  block device labelled config-2 / cidata
              |
      [ datasource ]  find by label, mount read-only, locate documents
              |
      [ interpreter ] YAML cloud-config, or #! shell script
              |
      [ mapping ]     keyword -> credential name + rendered value
              |
      [ sink ]        /run/credstore/*  +  /run/systemd/system/*
              |
  systemd-sysusers, systemd-userdb-load-credentials,
  systemd-firstboot, systemd-tmpfiles, generated oneshots
```

The sink is the only stage that touches the system, and it takes its root as a
parameter (`--root`). So the mapping layer is testable unprivileged against a
temp tree. M6 offline mode shares the datasource, interpreter and mapping, and
has a sink of its own (section 11): the credential store is not a form that
survives into an installed system. Only `mount.rs` needs privilege, which is
why it stays thin.

The keyword-to-credential mapping is data, not code (PLAN.md 4.5). A new
keyword should be a table entry plus a test.

### 1.1 What exists so far

M0 is scaffold. `args.rs` and `atomic.rs` are real; the four stages are not
written yet. `main.rs` refuses `--run`/`--dump` with a message naming the
milestone rather than exiting 0 having provisioned nothing -- from the outside,
a silent success is indistinguishable from a seed that was read and found
empty.

Options are added when the milestone that gives them meaning lands. A flag that
parses and then does nothing is worse than one that is missing. The vocabulary
they are drawn from is `ucd`'s (PLAN.md 2.3); `--fix-disk` is not reserved,
since it is out of scope rather than pending, and `args.rs` has a test pinning
its rejection.


## 2. The YAML reader: `yaml-rust2`, hand-mapped

`serde_yaml` is archived upstream and was never a candidate. Four alternatives
were resolved with cargo 1.95 and cross-referenced against urlinux's 525-entry
`Cargo.lock`, counting what each would actually add to the registry:

| candidate | deps | new `rust-*` recipes | note |
|---|---|---|---|
| `yaml-rust2` 0.11 | 7 (5 without `encoding`) | **3** (2) | all safe Rust, no proc-macro |
| `saphyr` 0.0.11 | 19 | 6 | pulls a `syn` 3.x line; `0.0.x` breaks the planner, see below |
| `serde_yaml_ng` 0.10 | 9 | 2 | pulls `unsafe-libyaml` |
| `serde-saphyr` 1.0.1 | 15 | 8 | parser is a rebranded third-party fork |

`yaml-rust2` wins. Built with `default-features = false` its additions are
`arraydeque` and a `hashlink` 0.11 line beside the tree's 0.12; the default
`encoding` feature only serves `YamlDecoder`, which this crate does not use,
and would add `encoding_rs`. It brings no proc-macro into the closure and
forces no version bump on any crate urlinux already pins.

`saphyr` is the nominal `yaml-rust2` successor and was PLAN.md's first
suggestion. It is rejected on two packaging grounds, both verified in the
urlinux tree:

- Its `thiserror` 2.0.19 pulls `syn` 3.0.3, a second major line of the heaviest
  proc-macro dependency in the distro, beside the `syn` 2.0.117 already there.
  Pinning `thiserror` back to 2.0.18 avoids it, but that is a standing pin
  someone has to keep remembering.
- Its `0.0.x` version scheme breaks the planner's naming.
  `designer/src/rust_lock.rs:223` gives `0.0.x` a compat key of `0.0.<patch>`,
  so every patch release is a separate package line, while `line_suffix()` at
  `:240` truncates to `<maj>_<min>`. saphyr 0.0.12 would mint `rust-saphyr-0_0`
  and 0.0.13 would collide with it. A crate that mints a new recipe on every
  patch release, and then cannot name the third one, is not a dependency to
  take on for a parser.

`serde_yaml_ng` has the smallest closure and derive would write the mapping for
us, but `unsafe-libyaml` is a transliteration of libyaml into raw-pointer Rust.
It passes the letter of the "no C library" rule while putting several thousand
lines of unsafe code on the path that parses attacker-controlled bytes as root,
against PLAN.md sections 9 and 10.

So `interpret/cloud_config.rs` hand-maps the keyword set against a `yaml-rust2`
AST. Hand-mapping also keeps "warn on unknown key and continue" precise rather
than a serde attribute.

Re-run the measurement before adopting any future YAML crate. The numbers, not
the reputation, are the argument.

### 2.1 Report to urlinux, separately

The `0_0` line-suffix collision in `rust_lock.rs` is a real planner bug that any
`0.0.x` crate triggers, not just saphyr: `compat_key` distinguishes `0.0.11`
from `0.0.12` but `line_suffix` renders both as `0_0`. Report it through
designer. Do not fix it in this repo.


## 3. No proc-macro in the closure, and no `serde` derive

PLAN.md section 7 assumed `serde` with `derive` was free because urlinux
already pins it. It is not, at current versions: `serde_derive` 1.0.229 builds
against `syn` 3.0.3, which lands exactly the second `syn` major line that
`saphyr` was rejected for. Verified with `cargo tree -i syn`.

So the dependency is `serde_json` alone, and the documents are hand-mapped from
`serde_json::Value`. This is the same call made for YAML, and it is the right
one twice over here: the systemd user record fails *silently* on a misspelled
field, so those names are worth writing out somewhere a reader can check them
against the spec.

The result is a dependency closure containing **no proc-macro at all**, which
also means no `build.rs` execution and no host-dylib compilation anywhere in
the crate build graph.

### 3.1 The measured closure

`cargo metadata --filter-platform x86_64-unknown-linux-gnu` is what
`designer`'s planner resolves with (`rust_lock.rs:5`), so it -- not
`Cargo.lock` -- is the authoritative closure. The lock retains `serde`,
`serde_derive` and `syn` entries as unenabled optional deps; they are not
reachable and are not planned. Confirmed by walking `resolve.nodes` from the
root: 16 crates, no `syn`.

Against urlinux's tree, those 16 classify as:

| class | count | crates |
|---|---|---|
| new recipe | 3 | `arraydeque`, `lexopt`, `yaml-rust2` |
| new semver line | 1 | `hashlink` 0.11 (tree has 0.12) |
| version-up | 6 | `bitflags`, `libc`, `memchr`, `serde_core`, `serde_json`, `zmij` |
| identical | 6 | `errno`, `foldhash`, `hashbrown`, `itoa`, `linux-raw-sys`, `rustix` |

`lexopt` is a new recipe here, not shared: PLAN.md 7 says ca-trust and flagger
both took it, but neither is in the urlinux workspace lock, so it lands as a
new package. Not a problem -- it is one file with no dependencies -- but the
plan's "adds no recipe" claim covers `serde_json` and `rustix`, not `lexopt`.

The six version-ups are ordinary drift, and each ripples a rebuild of every
urlinux crate linking it. If that is unwelcome at M7 propose time, pin them
down to the tree's versions in `Cargo.lock`; nothing here needs the newer ones.
Do not pin preemptively -- a pin nobody needs is a pin nobody maintains.

Feature collisions need no handling: `rust_lock.rs:276-285` carries a published
crate's features forward and unions rather than replaces, so `rustix` needing
`mount` here widens the registry's `rust-rustix` instead of colliding with a
consumer that only wanted `fs`.


## 4. Atomic writes are load-bearing, not tidy

`atomic.rs` is taken from flagger's, which took it from boot-manager's. Keep
the three in sync by hand.

The reason it matters more here than in either of those is that the reader is a
*different process*. `instance-setup` writes into `/run/credstore/` while
`systemd-userdb-load-credentials`, `systemd-firstboot` and `systemd-tmpfiles`
are ordered to run immediately after. A plain write lets one of them observe a
half-written user record, and the failure mode is a silently partial identity
rather than an error -- which PLAN.md section 9 forbids outright.

`tempfile` is not used: its `persist` does not fsync, and it would pull an RNG
into the closure for a filename that does not need one.


## 5. Unit ordering (M1), as verified

Proven by booting a real VM, not by reading unit files: the Fedora qcow2 from
`urlinux/test-vm-assets` with the binary and unit injected via `virt-customize`
into a qcow2 overlay (the base image is never modified), booted under qemu/KVM
with the serial console captured.

The probe writes `tmpfiles.extra`, because `systemd-tmpfiles-setup.service`
carries `ImportCredential=tmpfiles.*` in *stock* systemd. So a marker file
existing after boot proves the entire chain -- ran early enough, credential
landed, and an unmodified consumer picked it up -- which is the property
PLAN.md 5.1 says must never require patching a unit to obtain.

Observed, second boot (monotonic seconds, real root):

```
4.164  Starting instance-setup-pre-network.service
4.170  instance-setup: wrote /run/credstore/tmpfiles.extra
4.173  Finished instance-setup-pre-network.service
4.178  Starting systemd-tmpfiles-setup.service
4.181  Starting systemd-userdb-load-credentials.service
4.193  Finished systemd-userdb-load-credentials.service
4.282  Finished systemd-tmpfiles-setup.service
       /run/instance-setup-ordering-probe exists, content "instance-setup 0.1.0"
```

Zero ordering cycles. The working ordering is `After=systemd-remount-fs.service
local-fs.target`, `Before=` each of `systemd-userdb-load-credentials.service`,
`systemd-tmpfiles-setup.service`, `systemd-firstboot.service`, `sysinit.target`,
`WantedBy=sysinit.target`.

It works as a normal unit. No systemd generator is needed, and PLAN.md M1's
"stop and report" branch was not taken.

Two things the boot taught that reading unit files had not:

### 5.1 `Before=systemd-sysusers.service` is impossible, and fails silently

The first attempt included it, copying PLAN.md 5.2's consumer list literally.
It closes an ordering cycle:

```
systemd-sysusers -> systemd-tmpfiles-setup-dev -> local-fs-pre
  -> local-fs -> instance-setup-pre-network -> systemd-sysusers
```

systemd broke the cycle by *deleting a job*, and the job it chose was
`systemd-tmpfiles-setup-dev.service` -- "Create Static Device Nodes in /dev".
The instance booted without them, and nothing failed. Exactly the class of
silent damage that only a real boot finds:

```
local-fs-pre.target: Found ordering cycle: systemd-tmpfiles-setup-dev.service/start
  after systemd-sysusers.service/start after instance-setup-pre-network.service/start
  after local-fs.target/start after local-fs-pre.target/start
Job systemd-tmpfiles-setup-dev.service/start deleted to break ordering cycle
```

Nothing can be both after the seed block device and before `sysusers`, because
`sysusers` runs before local storage is even prepared. So **`sysusers.extra` is
not a reachable mapping target**. Users and groups go through
`userdb.user.<name>` and `userdb.group.<name>`, consumed by
`systemd-userdb-load-credentials.service`, which is itself `After=local-fs.target`
and therefore orderable after us. PLAN.md section 3's "or `sysusers.extra`"
alternative for `groups` is struck.

### 5.2 There is an initrd on the test VM, and the guard held

urlinux images run `NoInitrd`, but the Fedora test VM does not, and its initrd
runs `systemd-sysusers` and `systemd-tmpfiles-setup` too. The unit's
`ConditionPathExists=!/etc/initrd-release` kept us out of that phase correctly.
Keep the line: it costs nothing on an image with no initrd and it is load-bearing
on one with.


## 6. `hostname` does not map to a credential (M3 blocker)

PLAN.md section 3 maps `hostname` to "`systemd-firstboot`, via the
`system.hostname` credential". Both halves are wrong, established three ways:

- `systemd-firstboot.service` imports `firstboot.*` and `passwd.*`. There is no
  `firstboot.hostname`, and it does not read `system.hostname`.
- `system.hostname` is documented as "Interpreted by the service manager
  (PID 1)". PID 1 ingests credentials *at startup* -- kernel cmdline, SMBIOS
  type 11, qemu fw_cfg, the ESP, `/usr/lib/credstore`. It does not re-read
  `/run/credstore`, which does not exist yet when PID 1 starts. Grepping every
  unit in a stock image finds no `ImportCredential` for `system.hostname` at
  all: no unit consumes it, so writing it into the credential store reaches
  nobody.
- Tested anyway, twice: the credential was written correctly and the hostname
  did not change, with and without `/etc/hostname` present.

Separately, `systemd-firstboot.service` carries `ConditionFirstBoot=yes` and was
skipped on every boot observed, so it is not a dependable executor for anything
level-triggered (PLAN.md 5.3).

This does not have an answer inside "no side effects beyond the credential
store", which is why it is flagged rather than decided here. The options:

1. **`/etc/hostname` via `tmpfiles.extra`.** Stays purely declarative and needs
   no new machinery -- we are already ordered before
   `systemd-tmpfiles-setup.service`. But PID 1 read the hostname long before,
   so it only takes effect on the *next* boot. A cloud instance that reports
   the wrong hostname for its first boot is a visible wart.
2. **A generated oneshot running `hostnamectl`.** Correct immediately, and
   reuses M5's machinery. It is a side effect beyond the credential store,
   which the mission statement rules out -- but so is `runcmd`, which the plan
   already accepts as a generated unit.
3. **Both:** `tmpfiles.extra` for persistence plus a oneshot to apply it now.

**Decided 2026-08-08: option 3.** 1 alone is wrong on first boot and 2 alone
does not survive a reboot. The side effect is accepted deliberately, with
`runcmd` as the precedent -- that is already a generated unit that runs
commands. The README says so rather than letting the mission statement read as
stricter than the code.


## 7. Datasource and mount (M2)

`datasource.rs` is a function of a directory tree and needs no privilege;
`mount.rs` is the only thing that does, and stays thin for exactly that reason.
The split pays for itself immediately: `--openstack-config-drive` accepts an
already-unpacked directory for free, which is one of the two seed sources M6
offline mode accepts, so it is the same code rather than a second
implementation.

Verified on a booting VM with a real seed attached as a second virtio disk, not
only in the unit tests:

```
config-2 (iso9660)          cidata (vfat)
  /dev/disk/by-label/config-2   /dev/disk/by-label/cidata
  layout: config-2              layout: cidata
  meta-data: 50 bytes           meta-data: 23 bytes
  user-data: 40 bytes           user-data: 34 bytes
                                network-config: 11 bytes
  clean unmount                 clean unmount
```

Both layouts, both filesystems, label discovery, and release of the mount --
`/proc/mounts` carries nothing afterwards, which PLAN.md 9 requires.

### 7.1 No libblkid

`ucd` linked libblkid to find a device by label (`src/disk.c:355`) and to probe
its type (`:391`). Neither is needed. udev has maintained
`/dev/disk/by-label/` since long before that code was archived, and for the
type the kernel is asked directly: attempt each supported filesystem and take
the first that mounts. That is authoritative by construction and adds no
dependency.

The label lookup is case-insensitive. A lowercase label often reaches the
medium uppercased because iso9660 volume identifiers are conventionally upper
case and `mkisofs` will do that silently; matching only the exact string would
be a no-seed boot that looks exactly like no seed being attached.

### 7.2 Attempt order is a hint, not detection

Trying iso9660 first on a vfat seed makes the kernel log `ISOFS: Unable to
identify CD-ROM format` on every boot -- observed in the VM. The unit puts
that on the console, which on a locked-root instance is the operator's only
window, so a spurious error there is worth avoiding.

`attempt_order()` sniffs for the ISO 9660 `CD001` magic at sector 16 and puts
the likely type first. It is deliberately *ordering*, not detection: both
filesystems are always attempted, so a wrong guess costs one extra syscall and
nothing else. Re-verified in the VM: zero ISOFS complaints, same result.

### 7.3 nosuid, which ucd omitted

`ucd` mounted with `MS_NODEV|MS_NOEXEC|MS_RDONLY` (`src/lib.c:409`) and no
`MS_NOSUID`. That reads as an oversight rather than a decision and is not
carried over -- a setuid binary on a hostile vfat image is precisely what
`nosuid` exists to stop, and PLAN.md 9 lists all four.

### 7.4 `--openstack-config-drive` takes a required path

`ucd` made it optional (`--openstack-config-drive [p]`). Not carried over. The
bare form meant "search by label as usual", which is what omitting the flag
already does -- and an optional value cannot be written `--flag value`, only
`--flag=value`, so the spelling an operator reaches for first parsed as a stray
positional argument and failed. Found by the integration tests, which is what
they are for.


## 8. The identity keywords (M3)

`users`, `groups`, `ssh_authorized_keys`, `sudo`, `hostname`. The milestone
PLAN.md says satisfies the original request.

Verified by booting a VM with root locked, no baked account, and a real
`config-2` ISO attached -- then logging in over ssh from the host as the seeded
user:

```
whoami:        clouduser
id:            uid=1001(clouduser) gid=1001(clouduser)
               groups=1001(clouduser),10(wheel),1000(devs)
hostname:      m3-provisioned          (and /etc/hostname matches)
home:          drwx------ clouduser clouduser /home/clouduser
sudoers:       -r--r----- root root 50-instance-setup-clouduser
               "clouduser ALL=(ALL) NOPASSWD:ALL"
root:          root:!  -- still locked
```

Four things the boot found that no amount of reading would have.

### 8.1 `sshAuthorizedKeys` is a flat array

The first attempt keyed it by user name, `{"clouduser": ["ssh-..."]}`, which is
valid JSON and reads plausibly. `userdbctl` rejected it outright:

```
userdb.user.clouduser:10:26: JSON field 'sshAuthorizedKeys' is not an array.
```

Worth noting beyond the fix: **one bad record fails the whole load.** The unit
exits non-zero and *no* user or group from that run is installed. So a
mis-shaped field does not cost one account, it costs all of them -- which is
why `userdb.rs` says to verify field names against a real
`userdbctl user <name> --output=json` rather than from memory.

### 8.2 uid and gid are required, and nothing allocates them

```
JSON user record missing uid field
JSON group record missing gid field
```

systemd does not allocate for static records, and a transient record
(`userdb.transient.user.*`) is rejected the same way -- tested. cloud-config
has no required `uid`, so `ids.rs` allocates: an explicit `uid`/`gid` from the
seed wins, otherwise upward from 1000 in seed order, skipping anything
`/etc/passwd` or `/etc/group` already uses. That is what `useradd` does, and it
makes the assignment a function of the seed plus the image, so the same seed
produces the same uid on every boot -- which matters because `/home` outlives
`/run` and ownership is by number.

Since M6 the allocator also reads the records in `/etc/userdb`, and an account
or group the target already defines by name keeps its id. The two only work
together: counting the drop-ins alone would make the next boot skip the
account's own uid and allocate a fresh one, which load-credentials refuses
("already exists with UID 1000 instead of 1001"); not counting them hands a
new seed account a uid an earlier one owns.

A user also needs the group its gid points at to exist, so a user with no
`primary-group` gets a private group at the same number, as `useradd` does.

Also learned: `userdbctl load-credentials` installs into `/etc/userdb/`, which
is **persistent**, not `/run`. The credential store is volatile but its effects
are not, which is worth remembering against PLAN.md 5.3's level-triggered
model.

### 8.3 A unit generated mid-boot never runs

PLAN.md 3 maps `runcmd` to "a generated oneshot unit". Tried exactly that --
unit written into `/run/systemd/system` plus the `multi-user.target.wants`
symlink a generator would create. The result:

```
instance-setup-commands.service
  Loaded: loaded (/run/systemd/system/...; enabled-runtime; preset: disabled)
  Active: inactive (dead)
```

Loaded, enabled, and never started. `multi-user.target` resolved its
dependencies when it was loaded at the start of the boot, long before the seed
was read. A generator does not help either: generators run before local storage
is up, so there is no seed to read yet.

So the unit is **static and ships in the image**
(`systemd/instance-setup-commands.service`), enabled at install time when
enabling still means something, and the seed supplies only its argument list as
JSON at `/run/instance-setup/commands.json`. `--run-commands` executes them as
argv, never through a shell.

### 8.4 sshd does not consult userdb by default

With everything above fixed, `getent passwd` resolved the account, the home
directory existed, and `userdbctl ssh-authorized-keys clouduser` printed the
seeded key -- and ssh still refused the login. sshd reported:

```
authorizedkeyscommand none
```

By default sshd reads only `~/.ssh/authorized_keys`, and a freshly seeded
account has none. So the `ssh_authorized_keys` mapping is inert without

```
AuthorizedKeysCommand /usr/bin/userdbctl ssh-authorized-keys %u
AuthorizedKeysCommandUser root
```

With those two lines in place, ssh login succeeded five seconds after boot.

This project shipped them for a while, as
`sshd/60-instance-setup-userdb.conf` -- the one file it installed that was
neither its own unit nor its binary. That was wrong, and the drop-in has been
removed: **systemd already ships exactly these two directives**, as
`/usr/lib/systemd/sshd_config.d/20-systemd-userdb.conf`, byte-identical
apart from the comment. Verified on the host, on systemd 257. Ours was a
second copy of a file the dependency already provides, and shipping it made
this package look like it had an opinion about sshd when it does not.

The requirement did not go away, it moved to where it belongs -- **the image**.
It is satisfied when `sshd_config` carries

```
Include /etc/ssh/sshd_config.d/*.conf
```

and the distribution links or copies systemd's drop-in into that directory.
urlinux does both as of the openssh patch that accompanied
`instance-setup-0.1.0-2`. An image that does neither still resolves the
account and still refuses the login, with no error that points at the cause,
so it is worth checking directly rather than assuming: `sshd -T | grep
authorizedkeyscommand` on the composed tree answers it.

### 8.5 `sudo` is validated before it lands

Per PLAN.md 12 decision 1, the rendered drop-in goes past `visudo -c` before it
is written. A body visudo rejects is dropped with the reason logged and the
*user record still written*: losing the escalation is bad, losing the account
is worse. An image with no `visudo` warns and proceeds, since no visudo means
no sudo and the drop-in is inert anyway.

### 8.6 A locked password denies key auth unless sshd uses PAM

The one that cost the most to find, because every visible signal said the
system was healthy. On the first urlinux image built with the packaged
`instance-setup`, provisioning was perfect -- four credentials written, zero
warnings, hostname applied -- and ssh still refused the login. Inside the
guest, every check passed:

```
getent passwd clouduser              -> clouduser:x:1000:1000:...
userdbctl user clouduser             -> Login OK: yes, SSH Pub. Key: 1
userdbctl ssh-authorized-keys ...    -> ssh-ed25519 AAAA... (rc=0)
sshd -T                              -> AuthorizedKeysCommand /usr/bin/userdbctl ...
```

The reason was one line in the journal, visible nowhere else:

```
sshd-session[281]: User clouduser not allowed because account is locked
```

OpenSSH's `allowed_user()` reads the shadow password and refuses the account
outright when it is locked -- **before** any authentication method runs, so a
perfectly good public key never gets a chance. `nss-systemd` renders our
`hashedPassword: ["!"]` as `clouduser:!:::::::`, which is exactly that.

That check is skipped entirely when `UsePAM yes`. It was not set: urlinux's
openssh built `--with-pam` and shipped `/usr/lib/pam.d/sshd`, but never turned
PAM on, and OpenSSH's compiled-in default is `no`. Dropping `UsePAM yes` into
`sshd_config.d` on the running guest and reconnecting gave `Accepted publickey
for clouduser` immediately, so the diagnosis is confirmed rather than inferred.

**This is not a bug here, and the fix does not belong here.** `hashedPassword:
["!"]` is correct and stays: `lock-passwd` defaults to true (PLAN.md 12.1),
`ucd` spelled a locked password the same way, and a cloud account that
authenticates by key must not also carry a usable password. A locked account
reachable by key is the entire shape of a cloud image, and every distribution
makes it work by setting `UsePAM yes`. The fix is in urlinux's openssh recipe.

Two lessons worth keeping, since both cost real time:

- **Symptom and cause were in different subsystems.** "ssh does not work" was
  read as a network fault for two rounds. It was never the network -- the
  virtio NIC bound, networkd ran, DHCP leased, and sshd completed key exchange
  and offered `publickey`. Reaching the auth stage at all had already ruled the
  network out, and that was visible in the very first `ssh -v` transcript.
- **The failure is only in the journal.** With a locked-root image there is no
  console login and the getty on `ttyS0` swallows the console once it starts,
  so nothing about this reaches an outside observer. Diagnosing it needed a
  cmdline-gated debug shell (`systemd.debug_shell=ttyS1`) on a throwaway
  composition -- which is precisely the recovery path SECURITY.md describes,
  used exactly as intended.


## 9. Waiting for the seed device

`instance-setup-pre-network.service` is `After=local-fs.target`, and
`local-fs.target` is **not** ordered after udev finishes coldplug -- observed
directly in a boot log, where `systemd-udev-trigger.service` completes *after*
`local-fs.target` is reached. So the `/dev/disk/by-label/` symlink may not
exist at the instant we first look.

The window is worst on an image with no initramfs -- urlinux runs `NoInitrd` --
whose block driver is a module, because nothing autoloads it until udev
processes the coldplug event. A CD-ROM config drive is the case that matters:
`sr_mod` modular with no initramfs means `/dev/sr0` appears late.

Two independent mitigations, and this project should not rely on either alone:

- **Kernel side:** make the drivers builtin, so the device exists at coldplug
  rather than after a module load. See section 10.
- **Here:** poll for the label for a bounded time (`--seed-timeout`, default 5
  seconds) instead of looking once. Verified both ways in a VM -- a CD-ROM seed
  is found on the first poll, and a boot with no seed at all gives up after
  5.0s and continues.

The cost is real and falls on the *seedless* boot, which pays the full timeout:
boot-to-report went from about 4s to about 9s in the VM. An image that never
carries a seed -- a dogfood VM using SMBIOS credentials, say -- should set
`--seed-timeout 0` in the unit rather than pay it every boot. A root baked by
M6 offline mode gets that without a unit edit: `/etc/instance-setup/baked`
makes the default 0 (section 11.4).

Verified on a real CD-ROM attachment, which matters because every earlier VM
test attached the seed as `if=virtio` and so exercised `virtio_blk`, never
`sr_mod`. A real OpenStack config drive is usually an ISO9660 CD-ROM.

The wait only means something once udevd is running, and `local-fs.target`
does not imply that. `systemd-udevd.service` is `After=systemd-hwdb-update.service`,
which runs whenever `ConditionNeedsUpdate=/etc` holds and the image ships no
`/usr/lib/udev/hwdb.bin` -- every boot of a live ISO, whose `/etc` is a fresh
overlay. Rebuilding the hwdb from a CD took longer than the whole 5 second
budget: a NoCloud seed on the generic ISO was never found, and with the hwdb
update masked it appeared after 3.5s. So the unit is also
`After=systemd-udevd.service`, which starts the clock when udev can act rather
than when it is merely about to. It closes no cycle: udevd is ordered only
after `systemd-sysusers.service` and the hwdb update, both already behind
`local-fs.target`.

Starting the clock when udev can act was still not enough on a slow boot
medium. ur-test's `seed.slow-medium` boots the generic ISO with its disk read
at 1 MiB/s and the seed on an unthrottled CD-ROM, and about two boots in five
came up unseeded. The journal of one, read through the guest agent:
`sr0` existed from early boot, udevd started at 19.98s, coldplug was triggered
only at 21.45s, and at 25.0s the wait ended with "no seed device after 5.0s".
Passing boots found the label 1.1 to 4.4s in. The device was there all along;
what had not happened yet was udev probing it, and every helper that probe
runs is paged in from the slow disk.

So the wait counts only time udev has nothing queued (`/run/udev/queue`
absent, what `udevadm settle` waits on): five seconds of udev idle with no
label is a boot with no seed, however long udev took to get there. The unit
is also `After=systemd-udev-trigger.service`, so the devices present at boot
are queued before the first look and a queue that is empty means they have
been processed. That closes no cycle either: the trigger is ordered only after
udevd's own sockets. A wait that udev keeps busy ends at 60s regardless,
inside the unit's 90s `TimeoutStartSec`. A seedless boot on a fast medium
pays what it did: udev's queue empties in moments.


## 10. Kernel configuration this depends on

Confirmed present as `=y` in linux-kernel-stable 7.1.5-2 (checked by the
maintainer against `/boot/config-7.1.5-stable`), so PLAN.md M1's open item is
closed:

```
CONFIG_ISO9660_FS=y   CONFIG_FAT_FS=y     CONFIG_NLS=y
CONFIG_JOLIET=y       CONFIG_MSDOS_FS=y   CONFIG_NLS_CODEPAGE_437=y
CONFIG_ZISOFS=y       CONFIG_VFAT_FS=y    FAT_DEFAULT_CODEPAGE=437
```

Two things worth stating so a future re-sync does not quietly undo them.

**`CONFIG_JOLIET` is not optional here.** Plain ISO 9660 level 1 truncates
names to 8.3 uppercase, so `openstack/latest/meta_data.json` would not be at
the path `datasource.rs` looks for. Rock Ridge has no separate symbol -- it
comes with `CONFIG_ISO9660_FS` -- but Joliet does, and losing it turns a good
seed into a silent no-seed boot. `mkisofs`/`xorrisofs` are normally invoked
with `-J -r`, and the kernel has to be able to read both.

**The block driver matters as much as the filesystem.** Filesystem support
being builtin does not help if the device node is not there yet. For a CD-ROM
config drive that means `CONFIG_CDROM` and `CONFIG_BLK_DEV_SR` -- *and* the
controller driver underneath them (`CONFIG_ATA`, `CONFIG_ATA_PIIX`,
`CONFIG_SATA_AHCI` for the usual qemu/OpenStack attachment). Promoting
`sr_mod` to builtin while leaving `ata_piix` modular just moves the same
no-initramfs race down one layer. `CONFIG_VIRTIO_BLK` covers the other common
shape, a NoCloud seed attached as a virtio disk, which is what the tests in
this repo have been exercising.

None of these are asserted in `config/config-fragment`; they survive on
`x86_64_defconfig` defaults with nothing to override them. Making them
explicit is inert insurance -- `olddefconfig` yields an identical `.config` --
and it is the only thing that would catch a fragment re-sync carrying
`# CONFIG_ISO9660_FS is not set`.


## 11. Offline mode (M6)

`instance-setup --offline --root DIR -u FILE` (or `--openstack-config-drive`)
bakes a seed into a mounted target root. The case that drove it: the
live-install GUI left a 16 MiB `cidata` partition on every installed disk, and
the account existed only as long as that partition did, re-read from it into
`/run/credstore` on every boot. compose-disk now runs this against the target
instead, and leaves no seed partition.

### 11.1 The persistent form, not the credential tree

PLAN.md M6 said to write the credential tree into the root. That tree is
`/run/credstore`, a tmpfs on the installed system: it would be gone by the
first boot. So offline mode writes what the first boot would have *left
behind* from those credentials, and has its own sink (`offline.rs`) rather
than pointing the live one at a staging directory.

What `userdbctl load-credentials` persists was read from its source
(systemd 261, `src/userdb/userdbctl.c`) and then observed: run in a private
mount namespace over an overlay of `/etc` and a tmpfs `/home`, with a
credential shaped like the live-install seed's.

```
-rw-r--r--  tuser.user              {"userName":..,"uid":1500,..,"memberOf":[..]}
-rw-------  tuser.user-privileged   {"privileged":{"hashedPassword":[..]}}
lrwxrwxrwx  1500.user            -> tuser.user
lrwxrwxrwx  1500.user-privileged -> tuser.user-privileged
-rw-r--r--  tuser.group             {"groupName":"tuser","gid":1500,..}
lrwxrwxrwx  1500.group           -> tuser.group
-rw-r--r--  tuser:wheel.membership  {}     (one per memberOf entry)
drwx------  /home/tuser  1500:1500, /etc/skel copied in, owned the same
```

Offline mode writes the same files with the same modes. The records are the
credential with its `privileged` object moved to the `-privileged` file,
compact JSON plus a newline, as load-credentials formats them; only key order
differs (serde_json sorts). A group record's members get membership files the
same way.

The home directory is load-credentials' too, not a separate decision: for a
`regular` disposition it creates `homeDirectory` (default `/home/<name>`),
parents 0755, the directory 0700, owned by the account, and merges
`skeletonDirectory` (default `/etc/skel`) into it. With no credential on the
installed system there is no load-credentials run to do it, and a home created
at login (pam_mkhomedir) is not something this project can assume of the
image. So offline mode does it at bake time. compose-disk mounts the `@home` subvolume over the target's `/home`
before it runs this, so the directory lands where the booted system finds it.

`sudo` and `hostname` were already persistent: the live path writes them
through `tmpfiles.extra` into `/etc`. Offline writes the same files directly,
which also drops the 4095-byte `tmpfiles.extra` ceiling (PLAN.md 3.4) for this
mode. The `hostnamectl` command only applies the name to a running system and
is not emitted. `visudo -c` still validates the sudoers body; it is looked for
in `/usr/sbin` as well as `PATH`, since an unprivileged `PATH` lacks sbin and
every check had been reporting "not validated" from such shells.

### 11.2 Membership in `/etc/group` groups works through userdb

`wheel`, `video`, `audio` and `input` are defined in `/etc/group`, not in
userdb. A `<user>:wheel.membership` record still takes effect:
`_nss_systemd_initgroups_dyn` resolves each membership's group name with NSS
included ("The group might be defined via traditional NSS only"), so the gid
comes from `/etc/group`. Verified, not assumed: in the namespace above, with
the userdb multiplexer bypassed so the in-process drop-in reader was used,
`setpriv --init-groups id` as the new account gave
`groups=1500(tuser),10(wheel),39(video),63(audio),104(input)`, and the same
for a root baked by `--offline` itself. Section 8's first real boot had shown
the same for `wheel`.

A membership naming a group nothing defines is dropped by that same code
without a word, so offline mode refuses it: the group must be in the target's
`/etc/group`, `/etc/userdb`, the seed, or a `sysusers.d` `g`/`u` line (created
on the first boot, before any login).

### 11.3 Refuse rather than skip

The live path is "fail loud, boot anyway": a warning and a skip, and the rest
of the seed still lands. Offline mode's caller is an installer reading an exit
code, and an install that exits 0 without the account it was asked for is the
failure it exists to remove. So every mapping warning is fatal, and so is
anything with no persistent form: an unimplemented keyword, `runcmd` and the
other first-boot commands, script user-data, `network-config`, and the user
keys live mode accepts without effect (`no_create_home` and the rest). So is an
account already in the target's `/etc/passwd` -- nss-files answers first, and
the record with its password would never be read -- and an owner that cannot
be set because the run is not root. All of it is checked before the first
write, so a refusal leaves the root as it was.

It never falls back to the host, as `boot-manager --offline` does not: `--root`
is required, the seed must be named explicitly, ids come from the target's
`/etc/passwd`, `/etc/group` and `/etc/userdb` only, and a path that crosses a
symlink in the target is refused, since an absolute link resolves against the
host.

### 11.4 No seed wait on a baked root

The pre-network unit still runs on every boot of the installed system, and
with the default `--seed-timeout` it would spend five seconds looking for a
seed partition that was deliberately not left behind (section 9). Offline mode
writes `/etc/instance-setup/baked` last, and a run with no explicit
`--seed-timeout` takes it to mean 0: one look under `/dev/disk/by-label`. A
seed attached from the start is still found and used; one that appears late is
missed, which is the trade `--seed-timeout 0` already makes.

That one look happens only in a VM, or when the kernel command line carries
`instance-setup.seed=search`. On bare metal an installed machine has no
hypervisor behind the seed, so without the gate any stick labelled `cidata`
left in at boot would add a persistent account with sudo (review 2026-09-28
SEC-6). The opt-in needs the sd-boot editor, which already gives console root,
so it grants nothing physical access at boot did not. A root that was never
baked -- live-usb, whose `cidata` partition is on the medium it booted from --
searches as before. VM detection is `systemd-detect-virt --vm`; a failure to
run it counts as bare metal. A marker the
binary reads, rather than a unit drop-in written by offline mode, because a
drop-in would have to restate `ExecStart=` and would go stale the day the
packaged unit's command line changes.

A seed that one look does find is applied, but it revokes only what an
earlier boot wrote. The bake writes a different first line into its sudoers
and repos.d drop-ins (`# instance-setup --offline: ...`), and revocation reads
it; a bake from before that line existed is told by its files being no newer
than the marker. A cloud's user-data or the install medium's `cidata` left
attached would otherwise remove the baked admin's sudo grant, on a locked-root
install the only escalation there is.


## 12. Open

- **Kernel:** `CONFIG_ISO9660_FS`/`CONFIG_VFAT_FS` are confirmed `=y` (section
  10). Still worth doing: promote `CONFIG_CDROM`/`CONFIG_BLK_DEV_SR` and their
  controller drivers to builtin, and assert all of them explicitly in the
  fragment.
- **M5:** `pkg`'s exit-code contract -- what it returns for "package does not
  exist" versus "repo unreachable". PLAN.md 4.2 requires both to be non-fatal
  to the boot, but they deserve different log lines.

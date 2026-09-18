# instance-setup -- implementation plan

Status: implementing. M0 through M3 are done and proven on a real boot; M7's
docs are done. M4 is partially done: `repos` landed 2026-08-13, the rest of
the tranche has not. M6 is implemented (2026-09-17) and awaits its real boot. See STATUS.toml for the current position and section 8
for what each milestone means.

This document began as the brief for the agent that builds it, and parts of it
still read that way. Where it disagrees with the code, **the code is right**:
this file is maintained behind the implementation, not ahead of it. Section
12's open questions were decided 2026-08-08 and that section now records the
answers; nothing in it is still a question.

```
PROJECT = instance-setup
BINARY  = instance-setup
REPO    = ~/git/instance-setup
```

Successor in scope, not in name, to `micro-config-drive` (binary `ucd`), which
Intel archived on 2025-08-07. Named for the job rather than the transport,
because `ucd` was named `config-drive` and then grew `ucd-aws.c`. Smaller than
its predecessor: systemd now performs every action `ucd` had to implement
itself.

---

## 1. Mission, in one paragraph

`instance-setup` reads instance configuration from a cloud config-drive and pours it into
systemd credentials. It does not provision anything itself. Every action a
cloud-init implementation performs -- creating users, writing files, setting
the hostname, running first-boot commands -- is done by a systemd component
that already ships in the image and already knows how to do it idempotently
and in the right order. `instance-setup` is the translator between a format clouds emit
and a format systemd consumes.

The sentence to hold onto while building: **seed in, credentials out, no side
effects beyond the credential store.**

---

## 2. Why this exists

urlinux images are moving to a posture where root is locked and no local user
can escalate privilege. That is only safe if an administrator can be injected
at instance creation. cloud-init is the standard answer and is rejected here:
it is Python, and a Python runtime is roughly 100MB of image for one boot-time
task. This is the same call Clear Linux made in 2015, and the reasoning is
preserved verbatim in `~/git/clr-cloud-init/README`.

`micro-config-drive` was scoped deliberately and it worked. It stopped moving
because its author was reassigned. Its scope is the scope to reuse.

### 2.1 Read the prior art first

A clone of the final state is at `~/git/clr-cloud-init`, archived at commit
`537f727`, tag v48. Read these before writing code:

- `src/ccmodules/` -- twelve implemented keywords, one file each
- `src/datasources/openstack.c` -- the config-2 reader
- `src/interpreters/` -- `cloud_config.c` (YAML), `shell_script.c` (`#!`)
- `src/ucd-aws.c` -- AWS IMDS in a plain socket, no HTTP library. See 4.4.
- `src/ucd-data-fetch.c` -- the generic fetch helper
- `src/disk.c` -- what `--fix-disk` did
- `src/default_user.h` -- see 2.2
- `examples/*.yaml` -- one worked example per keyword; the closest thing to a
  specification of the input format. These become test fixtures.
- `docs/cloud-config.5.md`, `docs/network-config.md`, `docs/ucd.1.md`
- `data/*.service*` -- the unit layout. See 5.2, it answers a real question.

### 2.2 The posture is already written down

`src/default_user.h` encodes exactly the target state:

```c
#define DEFAULT_USER_PASSWORD  "!"                              /* locked */
#define DEFAULT_USER_GROUPS    "wheel"
#define DEFAULT_USER_SUDO      DEFAULT_USER_USERNAME " ALL=(ALL) NOPASSWD:ALL"
```

A locked password, a wheel member, sudo without a password. `instance-setup` reproduces
the first two as a systemd user record rather than as `/etc/shadow` edits.

**The `DEFAULT_USER_SUDO` line does not carry over.** Decided 2026-08-08, see
section 12 decision 1. The seeded user gets a locked password and `wheel` membership and
nothing else; escalation exists only when the seed asks for it by name through
the per-user `sudo:` key, which `ucd` already had
(`src/ccmodules/users.c:75`, `docs/cloud-config.5.md:185`).

### 2.3 The CLI precedent

`ucd`'s options, from `src/main.c`. Do not invent a new vocabulary where this
one fits:

```
-u, --user-data-file [file]        custom user data file
    --openstack-metadata-file      an OpenStack metadata file
    --openstack-config-drive [p]   a config drive to process (iso9660 or vfat)
    --user-data                    get and process user data from data sources
    --user-data-once               only on first boot
    --metadata                     get and process metadata from data sources
    --fix-disk                     fix disk and filesystem if needed
    --first-boot-setup             set up the instance on its first boot
    --no-network                   use local datasources only
```

---

## 3. What changed since 2015, and why this is smaller

`ucd` implemented the actions itself because nothing else would. That is no
longer true. systemd 261.2 is in the Base repo today; its built artifacts were
checked and every one of `ucd`'s modules now has a systemd executor.

| ucd ccmodule | executed today by |
|---|---|
| `users` | `systemd-userdb-load-credentials.service`, via `userdb.user.<name>` |
| `groups` | same, via `userdb.group.<name>`. NOT `sysusers.extra`, see 3.1 |
| `ssh_authorized_keys` | the `sshAuthorizedKeys` field inside the userdb record |
| `hostname` | `/etc/hostname` via `tmpfiles.extra`, plus a oneshot to apply it now. See 3.2 |
| `runcmd` | a generated oneshot unit |
| `fbootcmd` | a generated oneshot unit, guarded on instance-id |
| `envar` | an `/etc/environment.d/` drop-in, written via `tmpfiles.extra` |
| `service` | enable/disable symlinks |
| `wait-for-network` | `systemd-networkd-wait-online.target` ordering |
| `packages` | a generated oneshot running `pkg install`, post-network. See 4.2 |
| `package_upgrade` | a generated oneshot running `pkg upgrade`, post-network |
| `sudo` (per-user) | a sudoers drop-in via `tmpfiles.extra`, `visudo -c` checked |
| `repos` | `pkg` drop-ins under `/etc/pkg/` via `tmpfiles.extra`. See 4.6 |
| ssh login | needs the sshd `AuthorizedKeysCommand` drop-in this ships. See 3.3 |

`repos` is the one keyword here with no `ucd` ancestor: `ucd` ran on an image
whose package manager was configured at bake time. See 4.6.

Plus `--fix-disk`, which `systemd-repart` and `systemd-growfs` now do
declaratively and better.

So `instance-setup` needs `ucd`'s front half -- find the volume, mount it, parse the seed
-- and a mapping table. It needs none of the back half. Expect a materially
smaller program doing the same job.

Verified present in `Base/pkgs/systemd` at 261.2-6:

```
/usr/bin/systemd-creds              /usr/lib/systemd/systemd-growfs
/usr/bin/systemd-firstboot          /usr/lib/systemd/systemd-network-generator
/usr/bin/systemd-repart             /usr/lib/systemd/systemd-ssh-proxy
/usr/bin/systemd-sysusers           .../system-generators/systemd-ssh-generator
/usr/lib/credstore                  .../system/systemd-userdb-load-credentials.service
```

There is no separate `systemd-import-credentials` binary in this version. PID 1
ingests credentials itself from the kernel cmdline, SMBIOS type 11 OEM strings,
qemu fw_cfg, the ESP `/loader/credentials/`, and `/usr/lib/credstore`.

**That list is exhaustive, and it does not include `/run/credstore`.** Anything
PID 1 interprets itself is therefore unreachable from this tool, which writes
`/run/credstore` after PID 1 has started. See 3.2.

### 3.1 `sysusers.extra` is not reachable -- M1 finding

Established by a real boot, recorded in `docs/DESIGN.md` section 5.1.

`systemd-sysusers.service` runs before local storage is prepared. Ordering
`instance-setup` before it, while also ordering it after the seed block device,
closes a cycle -- and systemd resolves a cycle by *deleting a job*. In the
observed boot it deleted `systemd-tmpfiles-setup-dev.service`, so the instance
came up with no static device nodes in `/dev` and nothing reported an error.

Nothing can be both after the seed device and before `sysusers`. Users and
groups go through `userdb.user.<name>` and `userdb.group.<name>` only.

### 3.3 Three more M3 findings

All from real boots, all in `docs/DESIGN.md` section 8.

- **`runcmd` cannot be a generated unit.** A unit written into
  `/run/systemd/system` mid-boot loads and never starts: `multi-user.target`
  resolved its dependencies at the start of the boot. A generator cannot help
  either -- generators run before local storage. So the command unit is static
  and ships in the image, and the seed supplies only its argument list.
- **userdb records need `uid`/`gid`.** systemd allocates for neither static nor
  transient records, and one malformed record fails the entire load -- every
  other user in the seed with it. `src/ids.rs` allocates.
- **sshd does not consult userdb by default**, so `ssh_authorized_keys` is
  inert without an `AuthorizedKeysCommand` drop-in. systemd already ships one
  (`/usr/lib/systemd/sshd_config.d/20-systemd-userdb.conf`), so this project
  ships none -- the requirement is on the image, which must Include that
  directory from `sshd_config`.

### 3.4 The `tmpfiles.extra` sink has two hard limits -- M4 finding

Measured against systemd 258 on 2026-08-13, while building `repos`. Both apply
to every keyword that produces a file rather than a credential, so they bound
`sudo` and `hostname` retroactively, not just the keyword that found them.

- **`%` is a specifier.** `systemd-tmpfiles` runs the argument field through
  specifier expansion after decoding C escapes. An unrecognised specifier does
  not warn: the line is dropped, no file appears, and `systemd-tmpfiles` still
  exits 0. `%wheel` is entirely ordinary sudoers syntax, so this was reachable
  from `sudo` from M3 onward and nobody would have seen it fail. `escape_tmpfiles`
  now emits `%%`.
- **The argument caps at 4095 bytes**, after escaping, because expansion uses a
  `PATH_MAX` buffer. 4095 is written; 4096 fails the whole line with "Failed to
  substitute specifiers in argument: File name too long". A TUF root with one
  key measures under 1KB, so real trust anchors fit -- but a seed can supply
  anything, so oversized content is refused with a warning rather than handed
  to tmpfiles to drop silently.

The general lesson is the one worth carrying into M4's remaining keywords:
**this sink fails quiet.** A malformed `tmpfiles.d` line is not an error the
boot surfaces, it is a file that never appears. Anything routed through
`tmpfiles.extra` has to be validated here, before it is written, exactly as
the sudoers drop-in is validated with `visudo -c`.

That is also the argument against `write_files` accepting arbitrary content
uncritically when it lands: a 4KB ceiling and a `%`-escaping rule are fine for
a repository drop-in and awkward for a general "write this file" keyword. If
`write_files` needs to carry more than that, it needs a sink that is not
`tmpfiles.extra`, and that is a decision, not an implementation detail.

### 3.2 `hostname` has no credential path -- decided 2026-08-08

Also `docs/DESIGN.md`, section 6. `system.hostname` is interpreted by PID 1,
which never reads `/run/credstore`; no unit in a stock image imports it; and
`systemd-firstboot` neither reads it nor runs at all after first boot
(`ConditionFirstBoot=yes`). Tested: the credential lands correctly and the
hostname does not change.

**Decision: `/etc/hostname` via `tmpfiles.extra` for persistence, plus a
generated oneshot running `hostnamectl` to apply it on this boot.** Neither
half is sufficient alone -- the file is read by PID 1 long before we run, and
the oneshot alone leaves nothing behind for the next boot.

This is the first place the mission statement's "no side effects beyond the
credential store" binds, and the decision is to accept the side effect here.
The precedent is `runcmd`, which is already a generated unit that runs
commands. Say so plainly in the README rather than letting the mission
statement read as stricter than the code.

---

### 3.5 `network-config` has no credential path either, found 2026-09-09

Same shape as 3.2, and it invalidates the passthrough half of 4.3.

`systemd-network-generator` does import credentials: `network.conf.*`,
`network.link.*`, `network.netdev.*` and `network.network.*`, confirmed in the
binary and in `ImportCredential=` on its unit. Two things stop that being a
sink here.

- **It does not read `network-config`.** The generator translates `ip=` from
  the kernel command line and nothing else. Handing it a cloud-init network
  document, as 4.3 says to, is a no-op: there is no code in it that parses one.
  The credentials it imports must already be `.network`/`.link`/`.netdev`
  files, so something still has to write those.
- **It runs too early to be fed.** Its unit is `DefaultDependencies=no` with
  `Before=network-pre.target systemd-udevd.service`. udev precedes
  `local-fs.target`, which this unit is `After=`, so the generator has already
  run by the time the seed is mounted. A credential written here lands for the
  next boot, not this one. Exactly the trap 3.2 records for `system.hostname`.

What is reachable: `systemd-networkd` searches `/run/systemd/network` (it is in
its search paths beside `/etc` and `/usr`), and its unit is
`After=systemd-udevd.service network-pre.target systemd-sysusers.service
systemd-sysctl.service` with nothing ordering it before `local-fs.target`. So
`Before=systemd-networkd.service` can be added to the pre-network unit without
closing a cycle, and a `.network` file written into `/run/systemd/network/` is
read on the boot that wrote it. That is the same class of sink as the generated
units in `/run/systemd/system/`, not a new kind of side effect.

The cost of that ordering edge is that `systemd-networkd` now waits on this
unit, bounded by its `TimeoutStartSec=90s`. Acceptable, and the failure mode is
the designed one: the unit fails, the boot continues, networkd starts with
whatever the image ships.

One thing stays out regardless of scope: **`set-name` interface renaming cannot
work from here.** `.link` files are consumed by udev when the device appears,
which is before `local-fs.target` by the same argument as above. There is no
ordering position that is both after the seed device and before udev names the
NICs, which is 3.1's finding wearing a different hat. Renaming belongs in the
image.

## 4. Scope

### 4.1 In scope

- Datasources by filesystem label:
  - `config-2` -- OpenStack. `openstack/latest/meta_data.json` and
    `openstack/latest/user_data`.
  - `cidata` -- NoCloud. `meta-data`, `user-data`, optional `network-config`.
- Filesystems: iso9660 and vfat, as `ucd` did.
- Interpreters: cloud-config YAML, and `#!`-prefixed shell script user-data.
- Every keyword in the table above, including `repos` (4.6), which has no
  `ucd` ancestor.
- Emitting credentials, and generating units for the command keywords.
- An offline mode so the composition layer can bake a seed at image build time
  (M6, `--offline`).

### 4.2 `packages` and `package_upgrade` -- in scope, via `pkg`

Decided 2026-08-08. An earlier draft called these meaningless on an immutable
image; urlinux ships `pkg` as the package installer, so they are not. They map
to a **generated oneshot unit** running `pkg install <names>` / `pkg upgrade`,
which is the same machinery `runcmd` needs, built in M5.

Three constraints fall out of that and are not optional:

- The unit is ordered from the **post-network** `instance-setup.service`, not
  the pre-network one. This is the reason section 5.2's two-unit split exists;
  do not collapse it.
- It is **instance-id guarded**, per 5.3. Not because `pkg install` is
  unsafe to repeat, but because an unguarded version reaches the network on
  every boot forever.
- **A failed install must not fail the boot.** A package that does not resolve
  logs its name and leaves the instance reachable, per section 9's fail-loud
  rule. This is not `runcmd`, where the operator asked for a command to run;
  it is a declarative wish that may not be satisfiable in this repo.

Package names in a seed are attacker-supplied like everything else in it. Pass
them to `pkg` as argv, never through a shell.

### 4.6 `repos` -- in scope, first-class. Decided 2026-08-13

An instance whose `pkg` has no repository in its chain cannot install
anything, and `packages` (4.2) is worth nothing without one. The image bake
can write `/etc/pkg` and today does not, so the seed is the path that exists.

**`repos` is a first-class keyword, not sugar over `write_files`.** The
alternative was considered and rejected. The drop-in format is
`pkg-repos.d(5)`, and every one of its constraints -- `url` requires
`tuf_root`, `url` and `path` are mutually exclusive, unknown keys are an
error, names are unique, `consumes` edges must resolve -- is a **load-time**
error in `pkg`. A load-time error is not scoped to the drop-in that causes it:
it refuses every later `pkg` command, for every repository. So a seed that
hand-writes a drop-in through `write_files` and gets one key wrong does not
lose that repository, it loses the package manager. A keyword that knows the
schema can refuse the bad entry and keep the rest, which is what it does.

This is the same reasoning as the `visudo -c` check in decision 1, applied to
a different subsystem, and it is the reason 4.5's "a keyword is a table entry"
rule does not settle the question by itself. 4.5 is about not growing modules
for keywords that are pure data. A keyword whose target format has
whole-subsystem failure modes is not pure data.

Two consequences worth stating:

- `tuf_root` in a seed is the anchor's **content**; in a drop-in it is a
  **path**. The seed cannot name a file that does not exist on the target yet.
  `repos.rs` writes `/etc/pkg/<name>.root.json` and puts that path in the TOML.
  A config drive is out-of-band with respect to the repository URL, which is
  exactly what `pkg-repos.d(5)`'s TRUST ANCHORS section requires of an anchor.
- The repository **name becomes a filename**, and the seed is unauthenticated.
  It is restricted to `[A-Za-z0-9._-]` and may not start with a dot. This is
  the one field in the keyword that could otherwise write an arbitrary file as
  root, and it is tested as such.

`repos` needs no network, so it runs from the pre-network unit and lands
during sysinit, well before anything post-network could run `pkg install`.
Repos-then-packages needs no new ordering work; 5.2's split already provides it.

#### Why not shell out to `pkg repo add`?

It exists, it writes exactly these two files, and it is better at it than this
tool is. Asked and answered 2026-08-13; the answer is "not from here", and the
reasons are about *where this code runs*, not about the command.

- **It needs the network, and more than the network.** `pkg repo add` fetches
  the anchor from `<base>/metadata/1.root.json` and then runs a full TUF
  refresh against the live repository -- timestamp, snapshot, targets -- before
  it writes anything (`pkg-repo(1)`, `pkg repo add`, steps 2 and 3). This runs
  in the sysinit phase. Using the command would move `repos` behind the
  post-network unit, which is still a stub until M5.
- **It would make provisioning depend on the repository being up.** An anchor
  that does not verify against the live repository is refused and nothing is
  written. A transient network fault at first boot would then leave the
  instance with *no* repositories rather than with repositories that do not
  work yet. On a locked-root instance, inert-but-present beats absent.
- **M6 offline mode cannot run it.** `compose-disk` baking a seed at image
  build time stages files into a `--root` tree. There is no booted target to
  run a command against. A file writer works in both modes; a CLI call works
  in one.
- **The seed carries better material than the command accepts.** `pkg repo add
  --fingerprint` is genuinely non-interactive -- plain `--yes` will not satisfy
  the TOFU prompt, by design -- but it takes a *fingerprint* and fetches the
  *anchor* from the server. The seed carries the anchor bytes, which never
  touch the server at all. `pkg-repos.d(5)` TRUST ANCHORS asks for exactly
  that: an anchor arriving "with the installer, on removable media, baked into
  a release image". A config drive is removable media. There is no `pkg repo
  add` mode that accepts anchor bytes, so switching to the command would mean
  a weaker seed format, not merely a different one.

**What this costs, stated plainly**, because it is a real cost and not a
rhetorical concession:

- **Schema drift.** The TOML schema and its validation rules are duplicated in
  `repos.rs`. If `pkg-repos.d(5)` grows a key, this writer falls behind and
  nothing here notices. It is the same class of drift as the compose-disk gap
  in section 12's "Still open".
- **No chain validation.** `pkg repo add` proves the anchor verifies the
  repository before writing it. This writes an anchor it never checks, so a
  wrong or stale one surfaces at the first `pkg install` rather than at
  provisioning time.
- Auto-derived priority, and `consumes` taken from the repository's own
  attested edge rather than from what the seed guessed.

**The mitigation, for M5.** `pkg repo list --all` is documented as the cheap
whole-directory validator: "a dangling edge, a cycle, a duplicate name, a
missing `tuf_root`, or an unknown key fails here, naming the file"
(`pkg-repo(1)`). When the post-network unit is finished, run it once before
`packages` and log the result. That catches both costs above -- drift and a
bad anchor -- without making provisioning depend on `pkg` or on the network,
because by then the failure is a log line rather than a missing repository.
Write the files early because that is the only thing that works pre-network
and offline; let `pkg` confirm the result once it can.

### 4.7 `network-config`: in scope, narrowly. Decided 2026-09-09

4.3 said not to exceed `ucd`'s reach without a decision. This is the decision.

Today the document is read into the seed, printed by `--dump`, and then
dropped. That is the worst of the options available: the operator's seed is
accepted and silently does nothing.

**In scope: a translator from NoCloud `network-config` to `.network` files in
`/run/systemd/network/`, covering the addressing keys and nothing else.**

- v2 `ethernets`: `match.macaddress`, `addresses`, `gateway4`, `gateway6`,
  `dhcp4`, `dhcp6`, `mtu`, `routes` (`to`/`via`), `nameservers.addresses`,
  `nameservers.search`.
- v1 `physical` with `subnets` (`static`, `dhcp`, `dhcp4`, `dhcp6`), and
  `nameserver` entries.
- Filename `10-instance-setup-<iface>.network`. The numeric prefix is what puts
  the seed ahead of an image default such as `80-dhcp.network`: networkd
  applies the first lexical match per link. M9 tests that rather than trusting
  it.

**Out of scope, and these are the parts of the reference implementation not to
copy:** VLANs, bonds, bridges, `set-name` renaming (3.5), rewriting
`/etc/resolv.conf`, and deleting files this tool did not write. DNS goes into
the `.network` file as `DNS=` and `Domains=`, where networkd and resolved
already know what to do with it.

**Deferred: OpenStack `network_data.json`.** `config-2` carries a third schema,
neither v1 nor v2, and `datasource.rs` already points at it. A seed carrying
one gets the warn-and-skip every unimplemented keyword gets, until there is a
reason to write a second translator.

This does not reopen the rest of 4.3. There is still no netplan translator
here, and no ambition toward the ~90 modules.

### 4.3 Out of scope, and say so in the README

- **`--fix-disk`.** `systemd-repart` and `x-systemd.growfs` are declared in the
  image. Do not reimplement.
- **The wider cloud-config surface.** No Ansible, Chef, Puppet, apt, snap, disk
  partitioning, none of the ~90 modules cloud-init grew. Unknown keyword means
  warn and skip.
- **Network config beyond addressing.** Superseded in part by 4.7, decided
  2026-09-09: the passthrough this bullet described does not exist, per the 3.5
  finding. Addressing is translated; VLANs, bonds, bridges, interface renaming
  and `/etc/resolv.conf` stay out. Do not grow a netplan translator.
  `~/git/clr-cloud-init/docs/network-config.md` records how far `ucd` went.

### 4.4 IMDS -- deferred, but do not over-scope the deferral

I previously called HTTP metadata a separate project. `src/ucd-aws.c` shows
otherwise: two `GET` requests to 169.254.169.254 over a plain socket, no HTTP
library, no TLS.

```c
#define AWS_IP "169.254.169.254"
#define AWS_REQUEST_SSHKEY   "GET /latest/meta-data/public-keys/0/openssh-key HTTP/1.0\r\n..."
#define AWS_REQUEST_USERDATA "GET /latest/user-data HTTP/1.0\r\n..."
```

That is a small, dependency-free amount of code. So IMDS is **deferred to M8,
not rejected** -- and when it lands it must land the same way: `std::net::TcpStream`,
two hardcoded requests, no `reqwest`, no async, no TLS. If an implementation
needs an HTTP crate, it has drifted and should be rejected in review.

The project name already accommodates this. `ucd` was named after one transport
and then had to grow another; `instance-setup` names the job, so adding IMDS is
a milestone rather than an argument about the name.

### 4.5 The rule for future keywords

The keyword-to-credential mapping is **data, not code**. A twelfth keyword
should be a table entry plus a test, never a new module and a release. Design
it that way from the first commit. This is the thing that keeps scope where the
maintainer set it.

---

## 5. Architecture

```
  block device labelled config-2 / cidata
              |
              v
      [ datasource ]  find by label, mount read-only, locate documents
              |
              v
      [ interpreter ] YAML cloud-config, or #! shell script
              |
              v
      [ mapping ]     keyword -> credential name + rendered value
              |
              v
      [ sink ]        /run/credstore/*  +  /run/systemd/system/*
              |
              v
  systemd-sysusers, systemd-userdb-load-credentials,
  systemd-firstboot, systemd-tmpfiles, generated oneshots
```

Four stages, four modules, each independently testable. The sink is the only
part that touches the system, and it takes its root as a parameter so tests and
offline mode point it at a temp tree.

### 5.1 The credential store is the interface

`instance-setup` writes files into `/run/credstore/`. Stock systemd units already carry
matching `ImportCredential=` lines, so no unit in the image needs modifying to
consume what `instance-setup` produces. Protect that property: if a milestone requires
patching a systemd unit, stop and reconsider the mapping.

For secrets, `/run/credstore.encrypted/` and `systemd-creds`. systemd here is
built `-Dtpm2=disabled`, so encryption is host-key only
(`/var/lib/systemd/credential.secret`) -- adequate for config, not for secrets
that must be sealed to the platform. State this in SECURITY.md.

### 5.2 Ordering -- and how ucd already solved it

`instance-setup` must run after the seed device exists and before every consumer:

```
systemd-sysusers.service
systemd-userdb-load-credentials.service
systemd-firstboot.service
systemd-tmpfiles-setup.service
```

`ucd` shipped four unit files, and the split is the answer to the hard part:

```
data/cloud-init-pre-network.service    local datasources, early
data/cloud-init.service                after network, for IMDS
                                       (here: also `packages`, see 4.2)
data/ucd.service.in
data/ucd@.service.in                   templated, per-device
```

Local seed handling early, network-dependent work late. Adopt the same split
rather than trying to make one unit satisfy both orderings. Read those four
files before writing `systemd/instance-setup*.service`.

`CONFIG_ISO9660_FS` and `CONFIG_VFAT_FS` must be in the kernel config. The
config is curated in this project; a missing driver here is a silent no-seed
boot. Verify before assuming.

There is no initrd in these images (boot-manager runs `NoInitrd`), so `instance-setup`
runs in the real root.

### 5.3 Level-triggered, not stamped

`/run/credstore` is volatile, so `instance-setup` runs every boot and re-derives
everything. That is desired: consumers are idempotent and there is no
stale-stamp failure mode.

The exception is `runcmd`/`fbootcmd`, which are not idempotent -- `ucd` covered
this with `--user-data-once` and `--first-boot-setup`. Guard on the instance-id
from the seed, persisted under `/var/lib/instance-setup/`. Same instance-id as last boot
means it already ran.

`packages` and `package_upgrade` take the same guard for a different reason
(4.2): repeating them is harmless but reaching the network on every boot
forever is not.

---

## 6. Repository layout

Match the siblings. `~/git/flagger` is the closest model -- single crate, flat
`src/`, Makefile alongside cargo. `~/git/boot-manager` is the model for
`docs/DESIGN.md` and trait seams. Copy conventions from those trees.

```
instance-setup/
  Cargo.toml              package name instance-setup, [[bin]] name instance-setup
  Cargo.lock
  COPYING                 GPL-3.0-or-later, matching ucd and flagger
  README.md               what it does, and the explicit "does not" list
  SECURITY.md             trust model, section 9
  Makefile                copy flagger's; adjust NAME/MANPAGES, rest verbatim
  STATUS.toml             boot-manager's shape: progress, notes, blockers
  docs/DESIGN.md
  man/instance-setup.8.md            + committed roff, per flagger's man convention
  man/cloud-config.5.md   the input format. Start from ucd's cloud-config.5.md
                          and delete what is out of scope.
  systemd/instance-setup-pre-network.service
  systemd/instance-setup.service
  src/
    main.rs               lexopt parsing, wiring only
    args.rs
    datasource.rs         label lookup, mount, document location
    mount.rs              mount/umount, RAII guard
    interpret/
      cloud_config.rs     YAML -> internal document type
      shell_script.rs     #! detection and passthrough
    map.rs                THE TABLE. keyword -> credential.
    sink.rs               credstore writes, unit generation, atomic rename
    userdb.rs             JSON user record construction
    atomic.rs             copy flagger's: renameat + fsync of file and parent
  tests/
    fixtures/             the twelve examples/*.yaml from clr-cloud-init
    integration.rs
    seed.rs               builds real iso9660/vfat seed images
```

---

## 7. Dependencies

Follow sibling precedent: few, pinned, each justified in a comment the way
`flagger/Cargo.toml` does. Every crate here becomes a recipe in the urlinux
tree and a member of a rust lock closure. The bar is high.

Settled:

- `lexopt` -- arg parsing. The call ca-trust and flagger both made.
- `serde` + `serde_json` -- `meta_data.json` in, userdb records out. Both
  already pinned in the urlinux tree, so neither adds a recipe.
- `rustix` -- mount(2), renameat, fsync. Features `fs`, `mount`. Siblings use
  rustix directly rather than `tempfile`, whose `persist` does not fsync.

### 7.1 The YAML reader -- settled: `yaml-rust2`, hand-mapped

Decided 2026-08-08. `serde_yaml` is archived upstream and was never a
candidate. Four alternatives were resolved with cargo 1.95 and cross-referenced
against urlinux's 525-entry `Cargo.lock` to count what each would actually add
to the registry:

| candidate | deps | new `rust-*` recipes | note |
|---|---|---|---|
| `yaml-rust2` 0.11 | 7 | **3** | all safe Rust, zero proc-macros |
| `saphyr` 0.0.11 | 19 | 6 | drags a `syn` 3.x line; see below |
| `serde_yaml_ng` 0.10 | 9 | 2 | drags `unsafe-libyaml` |
| `serde-saphyr` 1.0.1 | 15 | 8 | parser is a rebranded third-party fork |

**`yaml-rust2` wins.** Its three additions are `arraydeque`, `encoding_rs`, and
a `hashlink` 0.11 line beside the tree's 0.12. It introduces no proc-macro into
the closure at all, and forces no version bump on any crate urlinux already
pins -- so it lands as three isolated new recipes and ripples nothing.

`saphyr` is the nominal `yaml-rust2` successor and was the draft's first
suggestion. It is rejected on packaging grounds, both verified in the tree:

- Its `thiserror` 2.0.19 pulls `syn` 3.0.3, a second major line of the heaviest
  proc-macro dependency in the distro, beside the `syn` 2.0.117 already there.
  Pinning `thiserror` back to 2.0.18 avoids it, but that is a standing pin
  someone has to keep remembering.
- **Its `0.0.x` version scheme breaks the planner's naming.**
  `designer/src/rust_lock.rs:223` gives `0.0.x` a compat key of `0.0.<patch>`,
  so every patch release is a separate package line, while `line_suffix()` at
  `:240` truncates to `<maj>_<min>`. saphyr 0.0.12 would mint
  `rust-saphyr-0_0` and 0.0.13 would collide with it. A crate that mints a new
  recipe on every patch bump, and then cannot name the third one, is not a
  dependency to take on for a parser.

`serde_yaml_ng` has the smallest closure and derive would write the mapping
for us, but `unsafe-libyaml` is a transliteration of libyaml into raw-pointer
Rust. It passes the letter of the "no C library" rule while putting several
thousand lines of unsafe code on the path that parses attacker-controlled bytes
as root -- against sections 9 and 10. Rejected.

So `interpret/cloud_config.rs` hand-maps the keyword set against a
`yaml-rust2` AST. That was the draft's recommendation and the measurements
support it; the only change is *which* AST crate. Hand-mapping also keeps
"warn on unknown key and continue" (4.5) precise rather than a serde attribute.

Record this table in `docs/DESIGN.md` at M0. Re-run the measurement before
adopting any future YAML crate; the numbers, not the reputation, are the
argument.

**One finding to hand back to urlinux, separately from this project:** the
`0.0.x` line-suffix collision in `rust_lock.rs` is a real planner bug that any
`0.0.x` crate triggers, not just saphyr. Report it through designer; do not fix
it here.

### 7.2 Feature sets are already handled

Worth knowing before worrying about it: `rust_lock.rs:276-285` carries a
published crate's `[rust] features` forward and unions rather than replaces, so
`rustix` needing `mount` here widens the registry's `rust-rustix` instead of
colliding with a consumer that only wanted `fs`. No action needed.

Forbidden: no HTTP client crate (see 4.4), no async runtime, no clap, no YAML
crate that pulls a C library.

---

## 8. Milestones

Each ends in a commit and a demonstrable result. Do not start one before the
previous is proven.

### M0 -- scaffold

Scaffold section 6. `git init`. Take `yaml-rust2` per 7.1 -- the decision is
made, so this is `cargo add` plus transcribing 7.1's table and reasoning into
`docs/DESIGN.md`, not a spike. Confirm the resolved lock matches the measured
closure (7 deps, 3 crates absent from urlinux's lock) and report it if it does
not. `cargo build` and `cargo test` green on an empty suite. `make help` works.

Deliverable: buildable skeleton, dependency decision written down in DESIGN.md.

### M1 -- the ordering spike

The riskiest unknown, isolated. Read `~/git/clr-cloud-init/data/*.service*`
first. Write `instance-setup-pre-network.service` and a stub binary that writes one known
credential into `/run/credstore/` and logs. Order it after the seed device and
before `systemd-sysusers.service`. Attach a config drive to the dogfood VM and
prove a consumer unit sees the credential.

Confirm first: `CONFIG_ISO9660_FS` and `CONFIG_VFAT_FS` in the kernel config.

Deliverable: a boot log showing the credential written before sysusers ran, and
the working ordering recorded in DESIGN.md.

**If this cannot work as a normal unit, stop and report before falling back to
a systemd generator.**

### M2 -- datasource and mount

Find a device by label, mount read-only, locate documents for both `config-2`
and `cidata`, unmount on all paths including error. RAII mount guard. Fixtures
built by `tests/seed.rs` with `mkfs.vfat` and an iso9660 tool, skipping when
the tool is absent -- copy the skip pattern from
`~/git/boot-manager/boot-manager/tests/extract_mounter.rs`, which does exactly
this for erofs.

Deliverable: `instance-setup --dump` prints parsed documents from a real seed image; tests
cover both layouts and both filesystems.

### M3 -- mapping table, tranche one

The identity keywords, which are what unlocks the locked-root posture:
`users`, `groups`, `ssh_authorized_keys`, `hostname`, and the per-user `sudo`.

`users` renders a JSON user record to `/run/credstore/userdb.user.<name>` with
`sshAuthorizedKeys` inside it. Read the systemd user record format carefully;
wrong field names fail silently. Mirror `default_user.h` semantics from 2.2 --
locked password and `wheel`, and **no sudoers drop-in unless the seed asks**.

`sudo` is in this tranche and not M4, which is a consequence of section 12
decision 1: with the NOPASSWD default gone, a seed that does not use `sudo:`
produces a user who cannot administer the instance, and section 2's promise is
that provisioning injects an *administrator*. So M3 is not done without it.

That pulls the `tmpfiles.extra` sink forward from M4, since a sudoers drop-in
is a file and there is no credential for `/etc/sudoers.d/`. Build the sink here
and let M4 reuse it rather than duplicating it.

Rendered drop-ins are checked with `visudo -c` before they land (section 12
decision 1). A
drop-in that fails the check is dropped with its filename and the failing line
number logged, never its content, and the boot continues -- a malformed sudoers
file that does land breaks `sudo` for every account on the system, which is a
worse outcome than the escalation not appearing.

Deliverable: a VM boots from a config drive with root locked and no baked user;
the operator logs in over ssh as the seeded user and, when the seed asked for
it, escalates. **This milestone satisfies the original request.** Everything
after is completeness.

### M4 -- mapping table, tranche two

`repos` -> `pkg` drop-ins (**done**, 2026-08-13). `write_files` ->
`tmpfiles.extra` (**done**, 2026-08-23). `envar` -> environment.d drop-in.
`service` -> enable/disable. `wait-for-network` -> ordering.

`repos` was taken first and out of the listed order, because it is what an
instance needs before `packages` in M5 can mean anything, and because the
image bake does not write `/etc/pkg` today. Design and rationale: 4.6. It
found the two `tmpfiles.extra` limits recorded in 3.4, one of which was a live
bug in M3's `sudo`.

**The 3.4 ceiling question is answered: the keyword documents the limit and
refuses larger files.** Deliberately, not by accident. A file over 4095 bytes
after escaping is reported and skipped; the others in the same seed are still
written. The alternative -- moving file content off `tmpfiles.extra` -- is a
new sink with its own ordering story against `systemd-tmpfiles-setup`, and
nothing yet needs it: the case that drove the keyword is a 130-byte
`/etc/gdm/custom.conf`. Revisit when a real seed hits the ceiling, which will
show up as the warning this emits rather than as a silent truncation.

Two smaller decisions made with it. `encoding`, `append` and `defer` are
**refused rather than ignored**: each changes what ends up in the file, so
honouring the entry while dropping the key writes something the seed did not
ask for, which is worse than writing nothing. And an absolute path with no
`..` component is enforced at parse time, because `f+` follows the path as
given and a seed is untrusted input.

`service` is now known to be more than unimplemented -- it cannot do the
obvious thing. Enabling a unit from a seed cannot affect the boot the seed is
read on: the transaction for `default.target` is resolved at the start of the
boot, long before this runs in the sysinit phase, so a `.wants` symlink
written here takes effect on the NEXT boot. Same constraint as `runcmd`, and
it means unit enablement belongs in the image. Recorded here so M4 does not
implement it and call it done.

### M5 -- commands, packages, and instance-id

`runcmd`, `fbootcmd`, `#!` script user-data. Generated oneshot units in
`/run/systemd/system/`. Instance-id persistence in `/var/lib/instance-setup/` and the
same-instance-id skip, both branches tested. This is `ucd`'s `--user-data-once`
and `--first-boot-setup`.

`packages` and `package_upgrade` land here too, per 4.2 -- they are the same
generated-oneshot-plus-instance-id-guard machinery pointed at `pkg`, and
splitting them into their own milestone would only duplicate it. They are the
first thing that must run from the **post-network** unit, so this is where the
5.2 split stops being theoretical; if M1 left the post-network unit as a stub,
finish it here.

Tests: argv construction never goes through a shell; a package that does not
resolve logs its name and leaves the unit non-fatal to the boot; the
instance-id guard suppresses the second boot's install.

Also here, per 4.6: run `pkg repo list --all` once from the post-network unit
before `packages`, and log the outcome. It is the documented validator for the
whole of `repos.d`, and it is the answer to the two things writing the
drop-ins directly gives up -- schema drift and an unverified anchor. Log it;
do not fail the boot on it.

### M6 -- offline mode

**Implemented 2026-09-17; not yet proven on a real boot.** Design and findings:
`docs/DESIGN.md` section 11.

`--offline` / `--root <dir>`: read a seed, write the credential tree into a
directory instead of the live `/run`, so `compose-disk` can bake a seed at
image build time. `boot-manager`'s `--offline`/`--usr` are the model, including
the discipline that offline mode refuses to fall back to host state.

**Corrected in the implementation:** "write the credential tree" was wrong.
The tree is `/run/credstore`, a tmpfs on the installed system, lost at its first
boot. Offline mode writes the persistent end state instead -- the
`/etc/userdb` drop-ins, memberships and home directory
`userdbctl load-credentials` would have left, the sudoers drop-in,
`/etc/hostname` -- and refuses any seed that carries something with no
persistent form, rather than skipping it. The interface compose-disk calls is
`instance-setup --offline --root <dir> -u <user-data>`; exit 0 means all of the
seed was baked. A baked root carries `/etc/instance-setup/baked`, which turns
the per-boot seed wait off.

Deliverable: a composed image booting provisioned with no seed device attached.
Still owed: that boot, with a live-install seed, logging in as the account and
escalating with `sudo`.

### M7 -- docs, man pages, packaging

README with the 4.3 list. SECURITY.md per section 9. `man/instance-setup.8` authored in
markdown with roff committed, `make man-check` green. `man/cloud-config.5`
derived from `ucd`'s. STATUS.toml. `make distcheck` green.

Only then propose the recipe into urlinux, through designer, per `recipe-work`.
Not before.

### M8 -- IMDS, only if a public cloud becomes real

Per 4.4: raw `TcpStream`, the two AWS endpoints, no HTTP crate. Runs from the
post-network unit. Do not start this without the maintainer saying a cloud
target is real.

### M9: `network-config`

Per 4.7, on the 3.5 finding. Independent of M5 and M6; it needs nothing from
either.

1. `Output::File { path, mode, content }` in `map.rs`, written by `sink.rs`
   relative to the sink root, atomically, the way credentials already are. This
   is the first output that is neither a credential nor a `tmpfiles.extra`
   line, and it is what makes `/run/systemd/network/` reachable under `--root`
   in a test.
2. `interpret/network_config.rs`: v2 `ethernets` first, then v1. Hand-mapped
   against the YAML AST like `cloud_config.rs`, same warn-and-skip discipline,
   same rule that a malformed entry costs its own interface and nothing else.
3. Rendering: `[Match]` on `Name=` or `MACAddress=`; `[Network]` for `DHCP=`,
   `Address=`, `Gateway=`, `DNS=`, `Domains=`; a `[Route]` section per static
   route; `[Link]` for `MTUBytes=`.
4. `Before=systemd-networkd.service` in `instance-setup-pre-network.service`,
   carrying 3.5's reasoning in the comment, in the style the rest of that file
   is commented.

Validation at parse time, not render time, because every field is seed text: an
interface name that is not a usable name, an address that is not CIDR, a
gateway that is not an address, a route destination that is neither CIDR nor
`default`. A bad value drops its own line, a bad interface drops its own file,
neither costs the rest of the seed. The `.network` format has no escaping to
get wrong the way `tmpfiles.extra` does (3.4), but it shares the property that
a rejected line is silent, which is what the validation is for.

Tests: fixtures from real hypervisor output rather than hand-written YAML, per
section 10's rule about mocks. Proxmox single-NIC and multi-NIC, a static v1
and a DHCP v1. Assert 4.7's first-lexical-match precedence claim against a real
networkd rather than restating it. And prove the ordering edge on a real boot
before calling this done, the way M1 proved the sysusers cycle: a seed with a
static address, `networkctl` showing it applied on the first boot and not the
second.

### M10: the small batch

`timezone`, the `/etc/hosts` entry, `encoding: b64`, unit hardening, and the
disable marker. Independent of M9 and of each other. None of them needs a new
sink, and none is large enough to be its own milestone.

**`timezone`.** Not `firstboot.timezone`. That credential exists (it is in the
`systemd-firstboot` binary beside `firstboot.hostname`) and it is dead for the
reason 3.2 records: `ConditionFirstBoot=yes`. Use the `hostname` shape, which
is already the decided precedent for this exact situation: an `L+` line on
`tmpfiles.extra` for persistence, plus a `timedatectl set-timezone` command for
this boot.

```
L+ /etc/localtime - - - - ../usr/share/zoneinfo/Europe/Berlin
```

Verified against the real `systemd-tmpfiles` on 2026-09-09: exit 0, correct
symlink. The zone name is seed text that becomes a path, so it is validated as
a relative path with no `..` and confirmed to exist under
`/usr/share/zoneinfo` before the line is written. An unknown zone is a warning
and a skip, not a dangling symlink over `/etc/localtime`.

**The `/etc/hosts` loopback entry.** `hostname -f` and sudo's host lookup both
want it, and the seed already carries the FQDN. `w+` appends without touching
what the image shipped, verified the same way and on the same day:

```
w+ /etc/hosts - - - - 127.0.1.1 host.example.com host
```

Only when `fqdn`, or a dotted `hostname`, is present. `w+` appends on every
run, so this needs a guard against a second application or it grows the file by
a line per boot. That guard is M5's instance-id persistence, so this half waits
for M5 even though the rest of M10 does not.

**`write_files` with `encoding: b64`.** M4 refused `encoding` wholesale. That
call was right for `gz` and stays right. `b64` is different: it is what nearly
every seed generator emits for content containing a quote or a newline, so
refusing it reads as the keyword being broken rather than as a documented
limit. Decode at parse time, so 3.4's escaping and 4095-byte ceiling then apply
to the decoded bytes, which is the correct order. Hand-rolled, no crate:
base64 decoding is thirty lines and section 7 does not spend a dependency on
it. `gz`, `gz+b64`, `append` and `defer` stay refused, on M4's reasoning
unchanged.

**Unit hardening.** Both units. This process parses attacker-supplied YAML as
root before sysusers, which is the position that earns it. `ProtectSystem=strict`
with `ReadWritePaths=` naming only `/run/credstore`, `/run/systemd/system`,
`/run/instance-setup`, and `/run/systemd/network` once M9 lands; an explicit
`CapabilityBoundingSet` of what mounting and writing actually need;
`NoNewPrivileges`, `RestrictSUIDSGID`, `MemoryDenyWriteExecute`,
`RestrictNamespaces`, `RestrictRealtime`, `LockPersonality`, and the
`ProtectKernel*` set. `PrivateNetwork=yes` with `IPAddressDeny=any` on the
pre-network unit only: the post-network unit is the one that reaches `pkg`, and
IMDS if M8 ever becomes real.

Confirm the seed still mounts under the sandbox on a real boot before
committing it. Block device access and the `PrivateDevices` family are in
tension, and finding that out in the dogfood VM is cheaper than reasoning about
it. `systemd-analyze security` on both units afterwards, as the record.

**`/etc/cloud/cloud-init.disabled`.** `ConditionPathExists=!` on both units. One
line, no code, and it is the disable gesture every operator arriving from
cloud-init already has in their fingers. Document it in `instance-setup.8`
beside the seed sources.

---

## 9. Security posture -- write it down in SECURITY.md

- **A config drive is unauthenticated.** Anything that can attach a block
  device controls the instance. Same trust level as SMBIOS credentials and the
  hypervisor generally, so it is acceptable -- but state it. Consequence: never
  mount a seed found by label after boot completes. `instance-setup` runs early, once, and
  does not watch for new devices.
- **Mount hostile input defensively:** `nodev,nosuid,noexec,ro`. In a
  multi-tenant cloud the seed is attacker-supplied by definition.
- **Locked root is a brick risk, and `instance-setup` does not solve it.**
  Decided 2026-08-08: no break-glass mechanism is built here -- no cmdline-gated
  debug shell, no fallback account, no emergency credential. Recovery is
  systemd's existing `rescue.target` / `emergency.target` plus the hypervisor
  console, all reached from the kernel cmdline, which already implies
  hypervisor access. SECURITY.md states that path explicitly so the absence is
  a documented decision rather than an oversight. A milestone that proposes
  adding a recovery path to `instance-setup` is reopening this, not
  implementing it.
- **Fail loud, boot anyway.** A malformed seed logs clearly and leaves the
  system reachable by whatever other means exist. A parse error must never
  leave a half-applied user record.
- **No secrets in the journal.** Hashed passwords and keys pass through here.
  Log key names, never values.
- **IMDS is plaintext HTTP to a link-local address.** When M8 lands, say so
  explicitly. It is the accepted industry posture, not a secure channel.

---

## 10. Testing

Discipline is in `~/git/urlinux/docs/design/testing.md`: effective full
coverage, measured, `>=90%`. This is boot-critical root-privileged code, so
treat that as a floor.

- The twelve `~/git/clr-cloud-init/examples/*.yaml` become fixtures. Anything
  `ucd` accepted, `instance-setup` accepts or explicitly and testably rejects.
- Real seed images built with real tools, skipped when absent. No hand-rolled
  fake filesystem: the point of the datasource layer is that it works against a
  real iso9660, and a mock proves nothing about that.
- The sink takes its root as a parameter, so the whole mapping layer is
  testable unprivileged against a temp tree. Only `mount.rs` needs privilege --
  keep it thin for exactly that reason.
- Property-test the parser against malformed input. It consumes
  attacker-controlled bytes as root.
- `cargo clippy --all-targets -- -D warnings` clean, per the sibling Makefiles.

---

## 11. Conventions the agent must follow

- **ASCII only.** `--`, `->`, `>=`, straight quotes. Code, comments, docs,
  commit messages, log output.
- **No `Co-Authored-By:` trailer.**
- **Never `git push`.** Stop after `git commit`. The maintainer pushes.
- **Never `git add -A` / `.` / `--all`.** Stage explicit paths.
- Author identity: `Auke Kok <sofar@foo-projects.org>`.
- **Default to no comments.** Non-obvious WHY only. The dependency comments in
  `flagger/Cargo.toml` are the house style for justifying a choice.
- `STATUS.toml` writes are atomic-rename only: write `STATUS.toml.tmp`, `mv`.
- Standalone repo, not a urlinux workspace member. Do not edit anything under
  `~/git/urlinux` or `/data` while building it. The M7 recipe proposal is the
  only point of contact, and it goes through designer.
- `ucd` is GPLv3-or-later with an OpenSSL linking exception. `instance-setup` links no
  OpenSSL, so the exception does not carry over. Plain GPL-3.0-or-later.

---

## 12. Decisions

All settled 2026-08-08. These are maintainer decisions, not defaults an agent
may revisit; reopening one is a conversation, not a commit.

1. **The default user gets no sudo privileges.** `ucd`'s `DEFAULT_USER_SUDO`
   does not carry over. A seeded user is a locked password plus `wheel`
   membership. Escalation exists only where the seed asks for it through the
   per-user `sudo:` key, which takes `NOPASSWD:ALL` or `PASSWD:ALL`.

   `sudo:` keeps `ucd`'s input surface -- raw sudoers lines, per
   `docs/cloud-config.5.md:185` -- but the rendered drop-in is validated with
   `visudo -c` before it lands, and a failing check drops the file loudly
   rather than shipping it. See M3.

2. **No break-glass in `instance-setup`.** Recovery is systemd's existing
   rescue and emergency targets plus the hypervisor console. Documented in
   SECURITY.md, section 9.

3. **Both datasources from M2.** `config-2` and `cidata` together. `ucd` did
   config-2 only; `cidata` is what local libvirt tooling emits, and it is cheap
   now and awkward to retrofit.

4. **Milestone order stands.** The dogfood VM does get a seed device: prove the
   unit ordering (M1) and the real iso9660/vfat datasource (M2) against an
   attached config drive before offline mode. SMBIOS and fw_cfg credentials
   would make the local case work sooner, but they would not exercise the path
   a real cloud uses, which is the path most likely to be wrong.

5. **`packages` and `package_upgrade` are in scope**, via `pkg`, as generated
   post-network oneshots. Section 4.2. This reverses the draft's out-of-scope
   call, which assumed an image with no package installer.

6. **YAML reader is `yaml-rust2`, hand-mapped.** Section 7.1 has the measured
   comparison and the reasons `saphyr` and `serde_yaml_ng` were rejected.

7. **`repos` is a first-class keyword**, not sugar over `write_files`, and it
   validates against `pkg-repos.d(5)` before writing. Decided 2026-08-13,
   section 4.6. The deciding fact is that `pkg`'s drop-in errors are load-time
   and unscoped: one bad drop-in refuses every later `pkg` command, for every
   repository.

8. **`network-config` is translated, not passed through.** Decided
   2026-09-09, section 4.7, on the 3.5 finding that there is nothing to pass it
   to: `systemd-network-generator` reads `ip=` and not cloud-init documents,
   and runs before this unit could feed it in any case. Scope is addressing
   only. VLANs, bonds and bridges stay out pending a reason; interface renaming
   stays out permanently, because no ordering position reaches udev in time.

9. **`encoding: b64` is accepted; M4's other refusals stand.** Decided
   2026-09-09, M10. This narrows M4 rather than reversing it. `b64` is a
   transport encoding for the same bytes, where `gz`, `append` and `defer` each
   change what ends up in the file, which was M4's actual argument.

### Still open

Settled by M1's real boot: `CONFIG_ISO9660_FS` and `CONFIG_VFAT_FS` are
present in the curated kernel config, and the config-2 seed was read.

Still to settle, each before the milestone that needs it:

- **M4:** whether `write_files` lives with the 4095-byte `tmpfiles.extra`
  ceiling (3.4) and documents it, or file content moves to a different sink.
  `repos` lives with it because a trust anchor is under 1KB. A general
  file-writing keyword has no such bound.
- **M5:** the exact `pkg` invocation and its exit-code contract -- what `pkg`
  returns for "package does not exist" versus "repo unreachable", since 4.2
  requires both to be non-fatal but they deserve different log lines.
- **M6 / compose:** `pkg-repos.d(5)` says the `/etc/pkg` layout "matches what
  an image bake writes", and `compose-disk` writes no `/etc/pkg` at all. The
  seed path now covers the runtime case, but that documented behaviour is
  still not implemented anywhere, and offline mode is the point where this
  project would be able to bake it. Not this project's bug to fix unilaterally
  -- it is a urlinux decision -- but it should not be discovered a third time.

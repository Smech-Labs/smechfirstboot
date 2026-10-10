# Security posture

`instance-setup` runs as root, early in boot, on bytes it did not author. This
is what it assumes, what it refuses to do, and where the sharp edges are.

## The seed is unauthenticated

A config drive carries no signature and `instance-setup` verifies none.
**Anything that can attach a block device to the instance controls the
instance.**

That is the same trust level as SMBIOS credentials, qemu `fw_cfg`, and the
hypervisor generally, so it is accepted rather than mitigated -- but it is
stated here because it is easy to assume otherwise from the fact that the
tool writes into a *credential* store.

On bare metal there is no hypervisor, and a USB stick labelled `cidata` is
cheap. An image that carries its seed on its own medium (live-usb) trusts the
medium it booted from, which is no new trust. An installed root, baked with
`--offline`, does not search for a seed at all on bare metal unless the kernel
command line says `instance-setup.seed=search`; adding that needs the sd-boot
editor, which already gives console root (see below), so a stick grants
nothing physical access at boot did not.

Two consequences follow, and both are implemented:

- **The seed is never picked up after boot.** `instance-setup` runs once, early,
  from `instance-setup-pre-network.service`. It does not watch for new devices,
  and nothing re-runs it when one appears. A config drive attached to a running
  instance does nothing.
- **The seed is mounted defensively:** `nodev,nosuid,noexec,ro`, and unmounted
  as soon as the documents are in memory -- before anything is written.

`ucd` mounted with `MS_NODEV|MS_NOEXEC|MS_RDONLY` and no `MS_NOSUID`
(`src/lib.c:409`). That looks like an oversight rather than a decision and is
not carried over: a setuid binary on a hostile vfat image is precisely what
`nosuid` exists to stop.

## Locked root is a brick risk, and this tool does not solve it

urlinux images lock root. If provisioning fails there is no local login.
`instance-setup` deliberately ships **no break-glass mechanism** -- no
cmdline-gated debug shell, no fallback account, no emergency credential.

Recovery is the boot loader's cmdline editor plus the hypervisor console:
interrupt the sd-boot menu, append `systemd.unit=rescue.target` or
`systemd.unit=emergency.target`. That path exists because sd-boot's `editor`
defaults to enabled and the images this composes do not disable it.

The reasoning: cmdline access already implies hypervisor access, so a recovery
path gated on it grants nothing an attacker did not already have. An image
that disables the sd-boot editor removes this path and must provide another
one before locking root.

## Fail loud, boot anyway

A malformed seed logs clearly and leaves the instance running. Specifically:

- The unit is only `Wants=`ed by `sysinit.target`, so a non-zero exit never
  blocks the boot.
- `TimeoutStartSec=90s` rather than `ucd`'s `TimeoutSec=0`: an unbounded
  timeout on a unit ordered before `sysinit.target` means a wedged seed device
  hangs the boot forever, which on a locked-root instance is a brick.
- Nothing is written until the whole document has parsed, so a parse error
  cannot leave a half-applied user record.
- A failing seed command is logged and the remaining ones still run.

## No secrets in the journal

Password hashes and ssh keys pass through this tool. It logs key *names*,
credential *paths* and byte *counts* -- never values. The `--dump` summary
reports document sizes for the same reason.

Credential files are written `0400`, and the credential store `0700`, so a
hash written for `systemd-userdb-load-credentials` is not readable by local
users. Records put `hashedPassword` and `sshAuthorizedKeys` inside the
`privileged` sub-object, which is the systemd-defined place for fields that
must not be world-readable -- putting them at the top level parses fine and
exposes the hash through the userdb query interface.

## Credentials are not encrypted

Everything lands in `/run/credstore/`, unencrypted. `systemd-creds` and
`/run/credstore.encrypted/` exist, but systemd here is built `-Dtpm2=disabled`,
so encryption would be host-key only (`/var/lib/systemd/credential.secret`) --
adequate for configuration, not for secrets that must be sealed to the
platform. Nothing is gained by encrypting a seed that arrived in the clear on
an unauthenticated medium.

## Seed-supplied text reaches privileged interfaces

Three places take strings from the seed and hand them somewhere that cares:

- **Credential names.** A user name becomes `userdb.user.<name>`, a filename in
  a flat directory. `sink.rs` rejects any name that is empty, `.`, `..`,
  contains `/` or NUL, or is not printable ASCII -- so a name cannot escape the
  store.
- **sudoers lines.** `sudo:` takes raw sudoers text, as `ucd` did. The rendered
  drop-in is checked with `visudo -c` before it is written; a body that fails
  is dropped with the reason logged and the *user record still written*, since
  losing the escalation is better than losing the account. A malformed drop-in
  that landed would break `sudo` for every account on the system. A grant a
  later seed drops, or whose new body visudo refuses, is removed on that boot;
  with no seed present nothing is revoked, so pulling the seed does not. Only
  what an earlier *boot* wrote is revoked: a grant `--offline` baked at install
  time is marked as such and stays, whatever seed a later boot finds. On a
  locked-root install it is the admin's only way back in.
- **Commands.** `runcmd`, `fbootcmd` and `packages` are executed as argv,
  never through a shell, and are stored as a JSON array of argv arrays so that
  property is structural rather than remembered.

## The parser is the attack surface

`interpret/cloud_config.rs` consumes attacker-controlled bytes as root. It is
hand-written against a YAML AST rather than derived, partly so that unknown
keys warn and skip rather than failing a boot, and partly so the mapping is
readable. It is total: no input produces a panic, and malformed input produces
a warning and a skip.

The YAML crate was chosen with this in mind. `serde_yaml_ng` has the smallest
dependency closure but pulls `unsafe-libyaml`, a transliteration of libyaml
into raw-pointer Rust -- several thousand lines of unsafe code on exactly this
path. `yaml-rust2` is safe Rust throughout. See `docs/DESIGN.md` section 2.

## A seed cannot choose how much memory we allocate

Seed documents are read with a 4 MiB per-document ceiling, and a document over
it is refused with the size in the message rather than read. The documents come
off a mounted, attacker-supplied filesystem and this runs in sysinit with the
rest of the boot serialized behind it, so an unbounded read lets whoever wrote
the medium decide how much memory an instance allocates before swap exists.
Real cloud-config is single-digit KB, and each `write_files` entry is already
bounded by the 4095-byte tmpfiles argument it maps to, so no legitimate seed
comes near the ceiling.

YAML aliases are refused outright. The loader copies the anchored node at
every alias, so a few hundred bytes of nested aliases expand exponentially and
the byte ceiling says nothing about the result. cloud-config has no use for
them.

## Reporting

This is pre-release software with no deployed users. Report anything found to
the maintainer directly: Auke Kok <sofar@foo-projects.org>.

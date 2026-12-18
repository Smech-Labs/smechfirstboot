> **Archived.** SSINCL is closed as a standalone project and this repository is read-only. It is not deleted. Please read [ARCHIVED.md](ARCHIVED.md).

# instance-setup

Reads instance configuration from a cloud config-drive and pours it into
systemd credentials.

**Seed in, credentials out, no side effects beyond the credential store.**

`instance-setup` does not provision anything itself. Every action a cloud-init
implementation performs -- creating users, writing files, setting the hostname,
running first-boot commands -- is done by a systemd component that already
ships in the image and already knows how to do it idempotently and in the right
order. This is the translator between a format clouds emit and a format systemd
consumes.

```
  block device labelled config-2 / cidata
              |
      [ datasource ]  find by label, mount read-only, locate documents
              |
      [ interpreter ] YAML cloud-config, or #! shell script
              |
      [ mapping ]     keyword -> credential name + rendered value
              |
      [ sink ]        /run/credstore/*  +  /run/instance-setup/commands.json
              |
  systemd-sysusers, systemd-userdb-load-credentials,
  systemd-firstboot, systemd-tmpfiles, instance-setup-commands.service
```

## Why

urlinux images are moving to a posture where root is locked and no local user
can escalate privilege. That is only safe if an administrator can be injected
at instance creation.

cloud-init is the standard answer and is rejected here: it is Python, and a
Python runtime is roughly 100MB of image for one boot-time task. This is the
same call Clear Linux made in 2015.

This is a successor in scope, not in name, to `micro-config-drive` (binary
`ucd`), archived by Intel on 2025-08-07. It is materially smaller than its
predecessor, because systemd now performs every action `ucd` had to implement
itself.

## What it does

Implemented today:

| cloud-config keyword | executed by |
|---|---|
| `users`, `groups` | `systemd-userdb-load-credentials`, via `userdb.user.<name>` |
| `ssh_authorized_keys` | the `sshAuthorizedKeys` field of the userdb record |
| `sudo` (per user) | a sudoers drop-in via `tmpfiles.extra`, `visudo -c` checked |
| `hostname`, `fqdn` | `/etc/hostname` via `tmpfiles.extra`, plus a command to apply it now |
| `repos` | `pkg` drop-ins under `/etc/pkg/` via `tmpfiles.extra`, per `pkg-repos.d`(5) |
| `write_files` | `systemd-tmpfiles`, via `tmpfiles.extra` |

Recognised, in scope, and not implemented yet -- a seed using one is reported,
not rejected:

| cloud-config keyword | will be executed by |
|---|---|
| `envar` | an `/etc/environment.d/` drop-in |
| `service` | enable/disable symlinks |
| `runcmd`, `fbootcmd` | a static oneshot unit fed an argv list |
| `packages`, `package_upgrade` | a oneshot running `pkg`, post-network |
| `wait-for-network` | `systemd-networkd-wait-online.target` ordering |

`hostname` does not go through the `system.hostname` credential, which would be
the obvious route: PID 1 interprets that one itself and never reads
`/run/credstore`, so it lands and does nothing. See `docs/DESIGN.md` section 6.

Datasources are found by filesystem label: `config-2` (OpenStack) and `cidata`
(NoCloud), on iso9660 or vfat. User-data is cloud-config YAML or a `#!`-prefixed
shell script.

## What it does not do

Deliberately, and not by omission:

- **No disk fixing.** `systemd-repart` and `x-systemd.growfs` are declared in
  the image and do it better. `ucd`'s `--fix-disk` is not reimplemented, and
  the flag is rejected rather than ignored.
- **No wider cloud-config surface.** No Ansible, Chef, Puppet, apt, snap, disk
  partitioning -- none of the roughly 90 modules cloud-init grew. An unknown
  keyword is a warning and a skip, never a failed boot.
- **No network configuration, yet.** A `network-config` document is currently
  ignored, with a warning; offline mode refuses it. M9 will translate
  addressing only (v2 ethernets, v1 physical) into a `.network` file. There is
  no netplan translator here and there is not going to be one.
- **No HTTP metadata service, yet.** IMDS is deferred, not rejected. If it
  lands it lands as two hardcoded requests over a plain `TcpStream` -- no HTTP
  crate, no async runtime, no TLS.
- **No break-glass mechanism.** Recovery on a locked-root instance whose seed
  failed is systemd's existing rescue and emergency targets plus the hypervisor
  console. See SECURITY.md.

## Status

Early. See `STATUS.toml` for the current phase, `PLAN.md` for the milestones
and the decisions behind them, and `docs/DESIGN.md` for the design and the
measurements that settled the dependency choices.

The binary finds a seed by filesystem label or by an explicitly named path,
reads its documents, and writes the credentials, `tmpfiles.extra` lines and
command list for the keywords in the first table above. A keyword in the second
table is reported and skipped, as is an entry this tool would otherwise have to
guess about. `--offline` bakes a seed into an installer's target root instead:
userdb drop-ins, home directory, sudoers and hostname, all or nothing.

## Build

```
make build      # cargo build --release
make test       # cargo test
make clippy     # lint, warnings as errors
make help       # every target
```

## License

GPL-3.0-or-later. See COPYING.

`ucd` carried an OpenSSL linking exception; `instance-setup` links no OpenSSL,
so the exception does not carry over.

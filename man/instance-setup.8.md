% INSTANCE-SETUP(8)
% Auke Kok `<sofar@foo-projects.org>`

# instance-setup

Read instance configuration from a cloud config-drive into systemd credentials.

## SYNOPSIS

`instance-setup` \[`--root` *DIR*] \[`--no-network`] \[`--seed-timeout` *N*]

`instance-setup --dump` \[`--openstack-config-drive` *PATH*]

`instance-setup --run-commands` \[`--root` *DIR*]

`instance-setup --ordering-probe` \[`--root` *DIR*]

## DESCRIPTION

`instance-setup` finds a cloud config-drive, parses the cloud-config document
on it, and writes the result into the systemd credential store at
`/run/credstore/`. It provisions nothing itself.

Every action a cloud-init implementation performs -- creating users, writing
files, setting the hostname, running first-boot commands -- is performed here
by a systemd component that already ships in the image and already knows how
to do it idempotently and in the right order. `instance-setup` is the
translator between a format clouds emit and a format systemd consumes:
**seed in, credentials out, no side effects beyond the credential store.**

Stock systemd units already carry the matching `ImportCredential=` lines, so
no unit in the image needs modifying to consume what this writes.

It runs from `instance-setup-pre-network.service`, early in boot, ordered
before every consumer of what it writes. `/run/credstore` is volatile, so it
runs on every boot and re-derives everything; consumers are idempotent and
there is no stale-stamp failure mode to manage.

## DATASOURCES

A seed is found by filesystem label, on iso9660 or vfat:

`config-2`
:   OpenStack. Documents at `openstack/latest/meta_data.json`,
    `openstack/latest/user_data` and `openstack/latest/network_data.json`.

`cidata`
:   NoCloud, which is what local libvirt tooling emits. Documents at
    `meta-data`, `user-data` and `network-config`.

The label search is case-insensitive: a lowercase label often reaches the
medium uppercased, because iso9660 volume identifiers are conventionally upper
case.

The seed is mounted `nodev,nosuid,noexec,ro` and unmounted as soon as the
documents are in memory. See **security**(7) considerations in `SECURITY.md`.

## OPTIONS

`--dump`
:   Parse the seed and print what was found -- layout and document sizes,
    never contents. Writes nothing. Needs no privileges beyond reading the
    seed.

`--openstack-config-drive` *PATH*
:   Process this config drive rather than searching by label. *PATH* may be a
    block device, an image file, or an already-unpacked directory. The
    directory form needs no privileges and is how the composition layer reads
    a seed at image build time.

`-u`, `--user-data-file` *FILE*
:   Read user-data from *FILE* instead of from a seed device.

`--openstack-metadata-file` *FILE*
:   Read `meta_data.json` from *FILE* instead of from a seed device.

`--root` *DIR*
:   Write the credential tree under *DIR* instead of `/`. The sink takes its
    root as a parameter, so the whole mapping layer is exercisable
    unprivileged against a temporary tree.

`--no-network`
:   Use local datasources only.

`--seed-timeout` *N*
:   Seconds to wait for a seed device to appear, default 5. This unit is
    ordered after `local-fs.target`, which is *not* ordered after udev
    finishes coldplug, so a seed on a slow-to-appear device can otherwise be
    missed. `0` disables the wait, which is right for an image that never
    carries a seed.

`--run-commands`
:   Execute the commands a previous run derived from the seed. Invoked by
    `instance-setup-commands.service`; not useful by hand.

`--ordering-probe`
:   Write one probe credential and exit, reading no seed. Answers "is this
    unit early enough that a stock systemd consumer still sees what it
    writes", which is the question that recurs whenever the unit graph around
    it changes.

`-V`, `--version`
:   Print version and exit.

`-h`, `--help`
:   Show usage.

## KEYWORDS

The cloud-config keywords understood, and what executes each. See
**cloud-config**(5) for the input format.

| keyword | executed by |
|---|---|
| `users` | `systemd-userdb-load-credentials`, via `userdb.user.<name>` |
| `groups` | same, via `userdb.group.<name>` |
| `ssh_authorized_keys` | the `sshAuthorizedKeys` field inside the userdb record |
| `sudo` (per user) | a sudoers drop-in via `tmpfiles.extra`, `visudo -c` checked |
| `hostname`, `fqdn` | `/etc/hostname` via `tmpfiles.extra`, plus a command to apply it now |

An unknown keyword is a warning and a skip, never a failed boot.

## EXIT STATUS

Exits 0 when it provisioned, and also when it found no seed -- an instance
booted without one is a normal thing. It exits non-zero on a malformed seed.

A non-zero exit never blocks the boot: `sysinit.target` only `Wants` this
unit, so the instance comes up regardless and the failure is in the journal
and on the console.

## FILES

`/run/credstore/`
:   Where credentials are written, mode `0700`, each file `0400`.

`/run/instance-setup/commands.json`
:   Commands derived from the seed, as an array of argv arrays, executed by
    `instance-setup-commands.service`. Never a shell script: the contents come
    from an unauthenticated medium.

`/etc/ssh/sshd_config.d/60-instance-setup-userdb.conf`
:   Points sshd's `AuthorizedKeysCommand` at `userdbctl`. Without it a seeded
    user's `sshAuthorizedKeys` is inert -- the record loads, the account
    resolves, and sshd still refuses the login.

## SEE ALSO

`cloud-config`(5), `systemd.system-credentials`(7), `systemd-userdbd`(8),
`systemd-tmpfiles`(8), `userdbctl`(1)

## NOTES

Successor in scope, not in name, to `micro-config-drive` (binary `ucd`),
archived by Intel on 2025-08-07. Materially smaller than its predecessor,
because systemd now performs every action that tool had to implement itself.

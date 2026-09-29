% INSTANCE-SETUP(8)
% Auke Kok `<sofar@foo-projects.org>`

# instance-setup

Read instance configuration from a cloud config-drive into systemd credentials.

## SYNOPSIS

`instance-setup` \[`--root` *DIR*] \[`--no-network`] \[`--seed-timeout` *N*]

`instance-setup --dump` \[`--openstack-config-drive` *PATH*]

`instance-setup --run-commands` \[`--root` *DIR*]

`instance-setup --ordering-probe` \[`--root` *DIR*]

`instance-setup --offline --root` *DIR* `-u` *FILE*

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

`network-config` and `network_data.json` are read but not yet applied: a
seed carrying one is warned about and its user-data still processed.

The label search is case-insensitive: a lowercase label often reaches the
medium uppercased, because iso9660 volume identifiers are conventionally upper
case.

The seed is mounted `nodev,nosuid,noexec,ro` and unmounted as soon as the
documents are in memory. See **security**(7) considerations in `SECURITY.md`.

## OFFLINE MODE

`--offline` bakes a seed into a root that is not booted -- an installer's
target, mounted -- instead of provisioning the running system. The credential
store is a tmpfs on the installed system, so offline mode writes what the
first boot would have persisted from it instead:

- userdb drop-ins under `/etc/userdb/`, split the way
  `userdbctl load-credentials` splits them: `<name>.user` without the
  `privileged` section, `<name>.user-privileged` holding it, the
  `<uid>.user` symlinks, `<name>.group` for each group the seed creates, and a
  `<user>:<group>.membership` record per supplementary group;
- the home directory of each regular account, `0700`, owned by it, with
  `/etc/skel` copied in;
- `/etc/sudoers.d/50-instance-setup-<name>` for a per-user `sudo`, still
  checked with `visudo -c`;
- `/etc/hostname`;
- `/etc/instance-setup/baked`, last.

uids and gids are allocated from the target alone -- its `/etc/passwd`,
`/etc/group` and `/etc/userdb` -- upward from 1000. An account the target
already has in `/etc/userdb` keeps its ids, so baking the same seed twice
writes the same records.

Offline mode never falls back to the host: it needs `--root` and an explicit
seed (`-u` or `--openstack-config-drive`), never searches for a seed device,
and never reads the host's accounts. It refuses rather than skips. A seed that
carries anything it cannot bake -- a keyword not implemented, a command for
the first boot such as `runcmd`, script user-data, `network-config`, a user
key live mode ignores -- fails the run, and so does an account already in the
target's `/etc/passwd`, a supplementary group the target does not define in
`/etc/group`, `/etc/userdb` or `sysusers.d`, or an owner it cannot set without
root. All of that is checked before anything is written.

## OPTIONS

`--offline`
:   Bake the seed into the root given by `--root`. See **OFFLINE MODE**.

`--dump`
:   Parse the seed and print what was found -- layout and document sizes,
    never contents. Writes nothing. Needs no privileges beyond reading the
    seed.

`--openstack-config-drive` *PATH*
:   Process this config drive rather than searching by label. *PATH* may be a
    block device or an already-unpacked directory. The directory form needs
    no privileges and is how the composition layer reads a seed at image
    build time. An image file is not mounted directly, since **mount**(2)
    takes a block device; attach it first with
    `losetup --find --show --read-only` *FILE* and pass the loop device.

`-u`, `--user-data-file` *FILE*
:   Read user-data from *FILE* instead of from a seed device.

`--root` *DIR*
:   Write under *DIR* instead of `/`. The sink takes its root as a parameter,
    so the whole mapping layer is exercisable unprivileged against a temporary
    tree. With `--offline`, the root to bake into; required there.

`--no-network`
:   Use local datasources only. Accepted and currently a no-op: every
    datasource there is today is local, so the restriction already holds.
    **instance-setup-pre-network.service** passes it so that stays true if an
    HTTP metadata service is ever added, rather than the unit needing an edit
    then.

`--seed-timeout` *N*
:   Seconds to wait for a seed device to appear, default 5. This unit is
    ordered after `local-fs.target`, which is *not* ordered after udev
    finishes coldplug, so a seed on a slow-to-appear device can otherwise be
    missed. `0` disables the wait, which is right for an image that never
    carries a seed. A root baked with `--offline` defaults to `0`: it looks
    once, so a seed attached from the start is still used -- in a VM, or with
    `instance-setup.seed=search` on the kernel command line. See KERNEL
    COMMAND LINE.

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

`users`
:   `systemd-userdb-load-credentials`, via `userdb.user.<name>`

`groups`
:   same, via `userdb.group.<name>`

`ssh_authorized_keys`
:   the `sshAuthorizedKeys` field inside the userdb record

`sudo` (per user)
:   a sudoers drop-in via `tmpfiles.extra`, `visudo -c` checked

`hostname`, `fqdn`
:   `/etc/hostname` via `tmpfiles.extra`, plus a command to apply it now

`repos`
:   `pkg` drop-ins under `/etc/pkg/` via `tmpfiles.extra`. See **pkg-repos.d**(5)

`write_files`
:   `systemd-tmpfiles`, via `tmpfiles.extra`

An unknown keyword is a warning and a skip, never a failed boot.

## EXIT STATUS

Exits 0 when it provisioned, and also when it found no seed -- an instance
booted without one is a normal thing. It exits non-zero on a malformed seed.

A non-zero exit never blocks the boot: `sysinit.target` only `Wants` this
unit, so the instance comes up regardless and the failure is in the journal
and on the console.

With `--offline` it exits 0 only when everything in the seed was baked, and
non-zero with the reason on standard error otherwise.

## FILES

`/run/credstore/`
:   Where credentials are written, mode `0700`, each file `0400`.

`/run/instance-setup/commands.json`
:   Commands derived from the seed, as an array of argv arrays, executed by
    `instance-setup-commands.service`. Never a shell script: the contents come
    from an unauthenticated medium.

`/etc/pkg/repos.d/<priority>-<name>.toml`, `/etc/pkg/<name>.root.json`
:   Repository drop-ins and trust anchors written from the seed's `repos`
    keyword, through `tmpfiles.extra`. Format: **pkg-repos.d**(5).

`/etc/userdb/`
:   Where `systemd-userdb-load-credentials` persists the records it loads,
    and where `--offline` writes them.

`/etc/instance-setup/baked`
:   Written by `--offline`. Its presence makes the seed wait default to `0`,
    and on bare metal turns the seed search off.

## KERNEL COMMAND LINE

`instance-setup.seed=search`
:   On a root baked with `--offline` and not running in a VM, search for a
    seed device by label anyway. Without it such a machine never looks, so a
    stick labelled `cidata` or `config-2` left in at boot provisions nothing.
    VMs, roots that were never baked, and an explicitly named seed are
    unaffected.

## SEE ALSO

`cloud-config`(5), `pkg-repos.d`(5), `systemd.system-credentials`(7),
`systemd-userdbd`(8), `systemd-tmpfiles`(8), `userdbctl`(1)

## NOTES

Successor in scope, not in name, to `micro-config-drive` (binary `ucd`),
archived by Intel on 2025-08-07. Materially smaller than its predecessor,
because systemd now performs every action that tool had to implement itself.

### The tmpfiles argument limit

Every keyword that produces a *file* rather than a credential does it by
writing a `tmpfiles.d` line into the `tmpfiles.extra` credential, with the
file's whole content as that line's final argument. `systemd-tmpfiles` runs
that argument through specifier expansion using a `PATH_MAX`-sized buffer, so
content over **4095 bytes**, counted after escaping, cannot be carried. This
bounds `sudo` drop-ins, `/etc/hostname` and `repos` trust anchors alike.

A TUF root with one key measures well under 1KB, so real anchors fit. Content
that does not is reported and the file is skipped, because the alternative is
worse than a warning: `systemd-tmpfiles` drops an over-long line, writes no
file, and still exits 0.

For the same reason a literal `%` in file content is escaped to `%%` before it
is written. An unrecognised specifier is not a warning either -- the line is
dropped silently. Ordinary sudoers syntax such as `%wheel` is the obvious way
to hit this.

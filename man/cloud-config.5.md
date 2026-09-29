% CLOUD-CONFIG(5)
% Auke Kok `<sofar@foo-projects.org>`

# cloud-config

Instance configuration format read by instance-setup(8).

## DESCRIPTION

A cloud-config document is a YAML mapping, conventionally beginning with the
line `#cloud-config`. It arrives as the `user_data` document on a config
drive.

This page documents the keywords **instance-setup**(8) implements. It is
derived from `micro-config-drive`'s `cloud-config.5`, with everything out of
scope removed -- the surface here is deliberately a fraction of the roughly
ninety modules cloud-init grew, and it is not meant to grow much.

An unrecognised keyword produces a warning and is skipped. A malformed value
for a recognised keyword produces a warning and is skipped. Neither fails the
boot: an operator's tooling emitting a key out of habit must not cost them the
instance.

User-data beginning with `#!` is treated as a shell script rather than as
cloud-config.

## KEYWORDS

### users

A list of user definitions. Each entry is a mapping:

`name`
:   Account name. Required; an entry without one is skipped. It must be 32
    characters or fewer of `[A-Za-z0-9._-]` and may not begin with a dot or a
    dash: the name becomes a credential filename and a path under
    `/etc/sudoers.d/`, and the seed is unauthenticated. A name outside that set
    is reported and the account is skipped; the rest of the seed still lands.
    A `primary-group` or `groups` entry outside it is reported and dropped,
    leaving the account itself intact: systemd rejects a record over such a
    name, and one rejected record fails every other record in the same load.

`gecos`
:   Real name, the `realName` field of the resulting user record.

`homedir`
:   Home directory path.

`shell`
:   Login shell.

`primary-group`
:   Group name. When the document also defines that group under `groups`, the
    account takes its gid; otherwise the account gets a private group at the
    same number as its uid, which is what `useradd` does.

`groups`
:   Supplementary groups, as a list or a comma-separated string.

`uid`, `gid`
:   Explicit numeric ids. Rarely needed: ids are otherwise allocated upward
    from 1000 in the order accounts appear, skipping anything `/etc/passwd`
    and `/etc/group` already use. That makes the assignment a function of the
    seed plus the image, so the same seed produces the same uid on every boot
    -- which matters, because `/home` outlives `/run` and ownership is by
    number. An integer or a numeric string; anything else, or a value outside
    0 to 4294967294, refuses the account rather than allocating another id.

`passwd`
:   A password *hash*, never a plaintext password.

`lock-passwd`
:   Boolean, default true. As in `system`, `yes`/`no`/`on`/`off` are read as
    cloud-init reads them, and any other non-boolean refuses the account. A locked account has no usable password. An account
    gets the supplied hash only when this is false.

`ssh-authorized-keys`
:   A list of public key lines, or one line. A single line is never split on
    commas, which key options such as `no-pty,from="a,b"` use as syntax.

`sudo`
:   A list of sudoers lines, or one line, never split on commas: a sudoers
    command list uses them. The account name is prepended
    automatically, so `ALL=(ALL) NOPASSWD:ALL` becomes
    `<name> ALL=(ALL) NOPASSWD:ALL`.

    **There is no default.** An account gets no sudo access unless the seed
    asks for it here. `micro-config-drive` granted `NOPASSWD:ALL` to its
    default user; that is not carried over, because it is a deliberate
    weakening of the "no local user can escalate" posture and should be
    chosen rather than inherited.

    The rendered drop-in is validated with `visudo -c` before it is written.
    A body that fails validation is dropped, with the reason logged and the
    account still created: losing the escalation is better than losing the
    account, and a malformed sudoers file breaks `sudo` for everyone.

    A grant is revoked when a later seed drops it: any
    `/etc/sudoers.d/50-instance-setup-*` the current seed does not produce,
    including one whose new body visudo refused, is removed on that boot. A
    boot with no seed at all changes nothing.

`system`
:   Boolean. Makes the account a system account.

The keys `no-create-home`, `no-user-group`, `no-log-init`, `inactive`,
`expiredate`, `ssh-import-id` and `selinux-user` are accepted and ignored --
they are valid cloud-config with no systemd user-record equivalent.

The literal entry `default` is reported and skipped: there is no baked default
user here to refer to.

```yaml
#cloud-config
users:
  - name: operator
    gecos: Cloud Operator
    groups: wheel
    shell: /bin/bash
    sudo: ALL=(ALL) NOPASSWD:ALL
    ssh-authorized-keys:
      - ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAA... operator@example
```

### groups

A list of group names, or of single-key mappings from a group name to its
members. Group names and member names carry the same restriction as `name`
under **users**, for the same reason, and one outside it is reported and
skipped. Both spellings are accepted:

```yaml
groups:
  - admins
  - devs: [alice, bob]
```

### ssh_authorized_keys

A list of public key lines, or one line, applied to the *first* account in
`users`. With no
accounts to attach them to they are reported rather than silently dropped.

### hostname, fqdn

A string. Both spellings mean the same thing here; the first valid one wins.
A valid name is at most 64 bytes of dot-separated labels of letters, digits
and `-`, no label empty or starting or ending with `-`; anything else is
reported and skipped, since PID 1 would refuse it in `/etc/hostname`.

The hostname is written to `/etc/hostname` and also applied to the running
system, because neither alone is right: the kernel and PID 1 read
`/etc/hostname` long before this runs, so the file alone takes effect only on
the next boot, and applying it live alone leaves nothing behind.

### repos

A list of `pkg` repositories to configure on the instance. Each entry becomes
a drop-in under `/etc/pkg/repos.d/`, and a remote repository's trust anchor
becomes a file beside it in `/etc/pkg/`. The drop-in format, its keys and its
naming convention are **pkg-repos.d**(5); the keys below are that page's keys,
with one deliberate difference noted under `tuf_root`.

`name`
:   Required. The repository name, as the chain and other drop-ins' `consumes`
    refer to it. Restricted here to letters, digits, `.`, `_` and `-`, and it
    may not begin with a dot: the name becomes part of a filename, and the seed
    is unauthenticated. A name outside that set is reported and the repository
    is skipped.

`url`
:   Base URL of a remote repository. Requires `tuf_root`. Mutually exclusive
    with `path`.

`path`
:   Filesystem path to a local repository root. Mutually exclusive with `url`.
    No trust anchor is involved.

`tuf_root`
:   The TUF trust anchor's **content**, not its path. This is the one place
    this page departs from **pkg-repos.d**(5), where `tuf_root` is a path: a
    seed cannot name a file that does not exist on the target yet, so it
    carries the bytes and **instance-setup**(8) writes them to
    `/etc/pkg/<name>.root.json` and puts that path in the drop-in. Required
    with `url`, and an error with `path`.

    A config drive is an out-of-band channel with respect to the repository
    URL, which is what an anchor requires -- see the TRUST ANCHORS section of
    **pkg-repos.d**(5) for why an anchor fetched over the URL it authenticates
    is worthless.

`priority`
:   Integer chain priority, default 0. Higher sorts earlier. Also selects the
    drop-in's filename, which is `/etc/pkg/repos.d/<priority>-<name>.toml`
    with the priority zero-padded to two digits and the name lowercased. A
    repository the target already configures under the same name at another
    filename is refused while both are enabled: `pkg` would load two of it.

`enabled`
:   Boolean, default true. A disabled repository keeps its URL, anchor,
    priority and edges.

`consumes`
:   A list of repository names this one sits on top of. Every name must be
    an enabled repository, either elsewhere in the same document or already
    present in `/etc/pkg/repos.d/` on the target -- an image bake writes
    `Base`, and a seed adding `Common` above it is the ordinary case. A
    repository whose provider is itself refused is refused too, and so is
    every member of a `consumes` cycle.

Unknown keys are an error, as they are in the drop-in format itself.

```yaml
repos:
  - name: Base
    url: http://repo.example:8082/Base
    priority: 10
    tuf_root: |
      {"signed": { ... }, "signatures": [ ... ]}
  - name: Common
    url: http://repo.example:8082/Common
    priority: 20
    consumes: [Base]
    tuf_root: |
      {"signed": { ... }, "signatures": [ ... ]}
```

A repository that would be refused by `pkg` is reported and skipped rather
than written. This is not tidiness: every one of `pkg`'s drop-in errors -- a
duplicate name, a dangling `consumes` edge, `url` without `tuf_root`, both or
neither of `url` and `path`, an unknown key -- is a *load-time* error, and a
load-time error is not scoped to the drop-in that causes it. It refuses every
later `pkg` command, for every repository. Writing one through would cost the
operator the repositories that were correct.

A drop-in an earlier boot's seed wrote and the current one no longer produces
is removed, as `sudo` grants are. Drop-ins not written by
**instance-setup**(8) are never touched.

A trust anchor larger than 4095 bytes cannot be carried, and is reported. See
the NOTES section of **instance-setup**(8).

### write_files

A list of files to place on the instance. For configuration that has no record
type and no keyword of its own -- the case it was implemented for is pointing
**gdm**(8) at an autologin account, since gdm reads exactly
`/etc/gdm/custom.conf` and has no drop-in directory.

```
#cloud-config
write_files:
  - path: /etc/gdm/custom.conf
    permissions: "0644"
    owner: root:root
    content: |
      [daemon]
      AutomaticLoginEnable=True
      AutomaticLogin=live-usb-user
```

`path` is required and must be absolute. A relative path, or one containing a
`..` component, is refused rather than resolved: this content comes from a
seed, and a seed is not entitled to name a file outside the tree it was
pointed at. A path containing whitespace or a control character is refused
too, and that one is not cosmetic: the file is written through a `tmpfiles.d`
line whose leading fields are whitespace-separated and have no escaping at
all, so a space shifts every later field along by one and a newline ends the
line and leaves the rest of the value standing as a directive of its own:
any file, mode and owner the seed chose, created as root. For the same reason
a path may not contain `%`, `\`, `"` or `'`: tmpfiles expands specifiers and
decodes quotes and escapes in that field, so the file would land somewhere
other than the path named.

`permissions` defaults to `0644` and must be a quoted string of three or four
octal digits. An unquoted `0600` is refused: YAML 1.2 reads it as the decimal
integer 600, and guessing what was meant could leave a secret world-readable.
`owner` defaults to `root:root`; a bare name means that user and a group of
the same name. Both halves must be account names in the sense **users**
describes, for the reason the paragraph above gives: they are fields of the
same line.

Leading directories are created, so a path under a directory no package ships
still works.

Files are written through `tmpfiles.extra`, so the 4095-byte limit in the
NOTES section of **instance-setup**(8) applies to each file's contents. A file
too large to carry is reported and skipped; the others are still written.

`encoding`, `append` and `defer` are **refused**, not ignored. Each of them
changes what ends up in the file, so honouring an entry while dropping the key
would write something the seed did not ask for -- worse than writing nothing.
An entry using one is reported and skipped.

An existing file is truncated and rewritten. The seed is the source of truth
on every boot, so a stale file from a previous instance would otherwise
survive forever.

### Recognised but not yet implemented

`envar`, `service`, `runcmd`, `fbootcmd`, `packages`, `package_upgrade` and
`wait-for-network` are recognised and reported as not implemented. They are in
scope and land in later releases; a seed using them is not rejected.

`service` deserves a note, because it looks like the obvious way to enable a
unit from a seed and cannot be. Units are pulled in by the boot transaction
for `default.target`, which systemd resolves at the *start* of the boot --
long before this runs in the sysinit phase. A `.wants` symlink written here
therefore takes effect on the *next* boot, not this one. That is the same
constraint documented for `runcmd` in the sources, and it means unit
enablement belongs in the image, not the seed.

Note that `packages` is not yet implemented, so `repos` configures
repositories without installing anything from them. That is still the useful
half on an instance whose `pkg` has no repository in its chain, and the two
are independent: repositories are configured in the sysinit phase, and package
installation will run after the network is up.

## NOT SUPPORTED

Deliberately absent, and not planned: Ansible, Chef, Puppet, apt, snap, disk
partitioning, and the rest of cloud-init's module surface. Disk resizing is
`systemd-repart` and `x-systemd.growfs`, declared in the image. A
`network-config` document is currently ignored, with a warning, and refused
by offline mode; it will be translated for addressing only. Anything beyond
that is out of scope; there is no netplan translator here.

## SEE ALSO

`instance-setup`(8)

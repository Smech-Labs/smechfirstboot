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
:   Account name. Required; an entry without one is skipped.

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
    number.

`passwd`
:   A password *hash*, never a plaintext password.

`lock-passwd`
:   Boolean, default true. A locked account has no usable password. An account
    gets the supplied hash only when this is false.

`ssh-authorized-keys`
:   A list of public key lines.

`sudo`
:   A list of sudoers lines, or one line. The account name is prepended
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
members. Both spellings are accepted:

```yaml
groups:
  - admins
  - devs: [alice, bob]
```

### ssh_authorized_keys

A list of public key lines, applied to the *first* account in `users`. With no
accounts to attach them to they are reported rather than silently dropped.

### hostname, fqdn

A string. Both spellings mean the same thing here; the first one present wins.

The hostname is written to `/etc/hostname` and also applied to the running
system, because neither alone is right: the kernel and PID 1 read
`/etc/hostname` long before this runs, so the file alone takes effect only on
the next boot, and applying it live alone leaves nothing behind.

### Recognised but not yet implemented

`write_files`, `envar`, `service`, `runcmd`, `fbootcmd`, `packages`,
`package_upgrade` and `wait-for-network` are recognised and reported as not
implemented. They are in scope and land in later releases; a seed using them
is not rejected.

## NOT SUPPORTED

Deliberately absent, and not planned: Ansible, Chef, Puppet, apt, snap, disk
partitioning, and the rest of cloud-init's module surface. Disk resizing is
`systemd-repart` and `x-systemd.growfs`, declared in the image. Network
configuration beyond handing `network-config` to `systemd-network-generator`
is out of scope; there is no netplan translator here.

## SEE ALSO

`instance-setup`(8)

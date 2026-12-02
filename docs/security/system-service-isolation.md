# System-service isolation

**Status:** partially implemented (V0.6, sub-phase S1). This document
describes the privilege boundary around `sovereign service
install|remove|restart`, and what is *not* yet enforced.

## What the command does

`sovereign service install nginx` runs, on the operator's host:

* `apt-get install -y nginx` (or `apt-get remove --purge`),
* `systemctl enable --now nginx`,
* and, for some services, writes a config file under `/etc`.

The command is a **host-mutating** operation. It installs system
software and manages systemd units. It is the most privileged thing
the CLI does — more privileged than a deploy, which only touches
containers.

## The privilege boundary

Today the boundary is the **Unix account the operator runs the
binary as**. `apt-get install` needs root; `systemctl` needs root.
There is no capability check, no sandbox, and no per-service
authorization beyond the RBAC gate.

### What the RBAC gate does

`sovereign service install|remove|restart` requires the
`service.install` / `service.remove` / `service.restart` action
respectively. The actor is resolved from `--token` / `SOVEREIGN_TOKEN`
via `sovereign_auth::actor::resolve_actor`.

> **This gate was missing entirely.** The service command had no
> authorization check at all, so any token — or no token at all — could
> install system software. See [`rbac-model.md`](./rbac-model.md).

The read-only subcommands (`status`, `validate`, `list`) are not
gated: they observe the host, they do not change it.

### What the RBAC gate does not do

It does **not** check *which* service may be installed. There is no
allow-list: a `developer` who can restart a service can also install
one. If a fleet has a service that must never be touched, there is
no way to express that.

## The capabilities idea (not implemented)

The intended design is that the `sovereign` binary does not run as
root. Instead it carries a narrow capability set:

```
cap_dac_read_search,cap_dac_override,cap_chown
```

so it can read and write the specific directories it needs without
being able to, say, read `/etc/shadow`.

**This is not implemented.** There is no capability audit, no
`getpcaps` check, and no refusal when the binary carries more
capabilities than it needs. The `install.sh` script does not set
capabilities either.

The intended rule was: the binary must carry *at most* the three
capabilities above, and must refuse to run with more — so an
operator who added `CAP_SYS_ADMIN` "to make it work" finds out that
the thing they were protecting is now unprotected.

## The distro gate (not implemented)

System services are packaged for **Ubuntu 22.04 LTS only**. The
intent was:

* `sovereign service install` refuses on a non-Ubuntu host with a
  clear message, and
* `sovereign doctor` emits a `Fail` for a non-Ubuntu host.

**Neither exists yet.** The adapters use `apt-get` and `dpkg-query`
directly, so on a non-Debian host they fail with whatever error the
missing binary produces — not with a clear explanation. The doctor
has no distro check.

## The config-file writes

Some adapters write configuration:

| Service | Writes |
|---------|--------|
| nginx | a config file under `/etc/nginx` |
| vsftpd | a vsftpd config |
| phpMyAdmin | a config (the vhost writer is S5 work) |

The phpMyAdmin adapter's `status()` probes
`/etc/nginx/sites-enabled/phpmyadmin.conf` — a path **nothing in the
codebase writes**. So phpMyAdmin always reports `active=false` after
an install. The vhost writer is S5 work and has not been done.

## The audit trail

Every install, remove, and restart writes an audit event of kind
`service.change`, with the **resolved actor** (not the literal
string `cli`) and a payload with the event name and the service
kind.

The spec asked for more: the `exit_code` of the underlying command,
a SHA-256 of the post-state config, and the duration. The payload
carries the event and the version, but not those three.

The audit write is **best-effort**: the mutation already happened in
apt/systemd, so a failed audit write is a warning rather than a
failed command.

## What is not enforced (yet)

* No capability audit — the binary may carry any capabilities.
* No distro gate — a non-Ubuntu host gets a confusing error.
* No per-service allow-list.
* The audit payload lacks the exit code, the config hash, and the
  duration.
* The phpMyAdmin vhost is never written, so the service can never
  report as active.
* There are no security tests for this surface (the spec asks for
  two).

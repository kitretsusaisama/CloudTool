# The RBAC model

**Status:** implemented (V0.6). This document describes what the code
does, not what it should do.

## The roles

A user has exactly one role. The role determines the *baseline* set of
actions; a token's scopes can add to it.

| Role | Grants |
|------|--------|
| `owner` | everything |
| `admin` | everything except minting a new `owner` |
| `developer` | deploy, rollback, secrets (read/set/rotate), restart services, backups, chatops |
| `readonly` | read-only: list, read secret *keys*, read backups, bind chatops |

The role set is defined in `crates/sovereign-core/src/rbac.rs`
(`role_scope_set`).

## The check

Every use case that mutates something calls `rbac::check(&actor, action)`
before it does anything. The check is the **only** authorization
point; there is no second gate downstream.

```rust
rbac::check(&actor, Action::AppDeploy)?;
```

An `Action` is one of 24 verbs: `app.deploy`, `app.rollback`,
`secret.set`, `service.install`, `user.add`, `token.create`,
`backup.create`, `chatops.exec`, and so on. The full list is in
`Action::ALL`.

## The actor

An actor is one of three things:

| Actor | Meaning |
|-------|---------|
| `System` | an internal call (the auto-rollback prober, the daemon) |
| `Operator` | the V0 single-tenant operator — full owner scope |
| `User { id, role, scopes }` | a bound user |

### How an actor is derived

The use cases take `actor: &str` and re-derive the actor from it
(`Actor::from_str_loose`). Three forms are recognised:

| String | Actor |
|--------|-------|
| `system`, `system:*` | `System` |
| `actor:<id>:<role>` | `User { id, role, scopes: {} }` |
| anything else | `Operator` |

**The `actor:<id>:<role>` form is the important one.** A caller that
has already resolved a user's real role must be able to hand that
role on, because the use case will re-derive the actor from the
string it is given. `Actor::to_actor_string` produces the form and
`from_str_loose` parses it back.

> **This is a trap that has already been sprung once.** The chatops
> path used to pass the flat string `"chatops:user"`, which parsed as
> `Operator` — the single-tenant operator with the **owner's** full
> scope. A *Readonly* Telegram user could therefore deploy, roll back
> and back up: the chatops RBAC check passed (the user does have
> `chatops.exec`), and then the use case saw the operator and
> granted everything. Any new caller that acts on behalf of a user
> must pass `actor.to_actor_string()`, never a flat label.

### Where a real role comes from

* **CLI with a token** — `sovereign_auth::actor::resolve_actor(token, store)`
  hashes the token, finds the matching `api_token` row, reads the
  owning user's role from the `user` table, and parses the token's
  CSV scopes. The result is an `Actor::User`.
* **CLI without a token** — `Actor::System` (the V0 single-tenant
  bootstrap).
* **Telegram (chatops)** — the bound chat gives a user id, the
  `user` row gives the role, and the resolved actor is passed to the
  use cases.

## Scopes

A token carries a CSV of scopes (`app.deploy,secret.read`). The
scopes are parsed with `rbac::parse_scopes`, which **fails** on an
unknown scope — a typo in `app.deplyo` must not silently produce an
under-privileged token.

Scopes are **additive**: the effective set is the role's set plus the
token's scopes. They cannot subtract from the role.

## Which commands are gated

| Command | Gate |
|---------|------|
| `sovereign deploy` | `app.deploy` |
| `sovereign rollback` | `app.rollback` |
| `sovereign secret set/rotate/delete` | `secret.set` |
| `sovereign backup create/prune` | `backup.create` |
| `sovereign service install` | `service.install` |
| `sovereign service remove` | `service.remove` |
| `sovereign service restart` | `service.restart` |
| `sovereign user add/disable/enable` | `user.add` / `user.disable` |
| `sovereign token create/revoke` | `token.create` / `token.revoke` |
| chatops mutating commands | `chatops.exec` |

Read-only commands (`status`, `logs`, `list`, `doctor`, `verify`) are
not gated: there is nothing to authorize.

## The bootstrap admin

The first `sovereign user add` on an empty install becomes the
**owner** and is recorded in the `bootstrap_state` table. Creating a
*second* owner requires the current actor to be an owner
(`sovereign_auth::actor::require_owner`).

## What is not enforced (yet)

* The `user` and `token` CLI commands ignore `--token` — they are
  single-tenant by construction today.
* `OIDC` is not implemented, so there is no way for a user to
  authenticate other than with a local password or a token.
* There is no per-app ownership check: a `developer` can deploy *any*
  app, not just the ones they own. The role is fleet-wide.

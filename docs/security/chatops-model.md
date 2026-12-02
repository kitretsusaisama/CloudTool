# The chatops trust model

**Status:** implemented (V0.6). The Telegram bot can deploy, roll back
and back up on the operator's behalf. This document describes the
trust boundaries, because a bot that can mutate production is a
remote-control with an authentication problem.

## The threat model

The bot is a **remote control for the operator's VPS**, reachable
from any Telegram account that completes the binding flow. The
questions that matter are:

1. Who is allowed to press the buttons?
2. What does a press actually do?
3. What stops a press from doing something the operator never saw?

## 1. Binding: proving a Telegram account is the operator's

Binding is a two-sided handshake between the operator and the person
with the phone.

```
operator                                user (phone)
--------                                -----------
sovereign chatops init --user alice@x
  -> generates a 6-digit code
  -> stores it in `chatops_binding_code`
  -> prints https://t.me/<bot>?start=482913
                                         clicks the link
                                         sends /start 482913
  -> the bot looks the code up
  -> the code is consumed (deleted)
  -> chat_id is bound to the user's id
```

Properties:

* **The code is 6 digits and expires in 5 minutes.** It is stored
  with a creation timestamp and deleted on consumption *and* on
  expiry. A code can be used **once**.
* **The code is bound to a user that must already exist.** `sovereign
  chatops init` refuses a user that is not in the `user` table, and
  it stores the user's **UUID** — not their email. The bound id is
  parsed as a `UserId` to look up the role for the RBAC check, so an
  email there would fail the parse and the actor resolution would
  fail closed.
* **The 6-digit space is small (10^6).** The 5-minute TTL is the
  mitigation, not the entropy. A determined attacker who learns that
  a code was issued has a 5-minute window; the code is also bound to
  the user it was issued for, so guessing it grants that user's
  privileges, not the attacker's.
* **Revocation is `sovereign chatops revoke --user <email>`**, which
  deletes the bindings. The binding lives in the `chatops_binding`
  table, so one Telegram account can be bound to a user without
  touching the `user` row.

> **The code must be persisted before it is printed.** It used to be
> generated, printed, and discarded — so `/start <code>` could never
> match it and every binding attempt answered "Invalid or expired
> code". The whole flow was non-functional.

## 2. What a press does

A mutating chatops command never executes directly. It proposes:

```
/deploy api
  -> the bot replies with an Approve / Cancel inline keyboard
  -> the action is stored as a *pending confirmation* for that chat
  -> the operator (or whoever holds the bound phone) presses Approve
  -> the action runs
```

The pending confirmation lives in memory with a **5-minute TTL**
(`ChatStateManager`, `CONFIRMATION_TTL`).

## 3. What stops an unauthorised press

Three independent gates, in order:

1. **The chat must be bound.** An unbound chat gets "Not bound" and
   the command is not dispatched.
2. **The actor must be resolved and authorized.** The bound chat
   gives a user id; the `user` row gives the role; the role must
   have `chatops.exec`. A storage error or a missing user fails
   **closed** — the bot says "Unauthorized: cannot resolve your
   role" and does nothing.
3. **There must be a pending confirmation for that exact action.**
   This is the gate that matters most, and it used to be missing.

### The confirmation gate

> **This was a hole.** When a callback query arrived with no pending
> confirmation, the poller built the action straight from the
> attacker-supplied `callback_data` and executed it. Anyone able to
> send a Telegram callback with `callback_data =
> "deploy:confirm:api"` could deploy without the operator ever being
> asked. The confirmation keyboard was decorative.
>
> The fix: an action is taken **only** when a matching pending
> confirmation exists, and the callback data must agree with it. A
> stale button from another message is refused rather than acted on.

The pending state is the authority on *what* runs; the callback data
says *which button* was pressed. When they disagree, the press is
refused.

## 4. Rate limiting

Mutating commands are limited to **10 per chat per hour**
(`ChatRateLimiter`, in-memory, sliding window). The limit is keyed
by **chat id**, not by user id — so a user with two bound phones
gets two budgets. That is a known limitation, not a design choice.

The limit is in-memory: it resets when the daemon restarts.

## 5. The audit trail

Every mutating action writes an audit event with the actor. The
actor string is the resolved actor, so the trail says *who* acted.

## What is not enforced (yet)

* The rate limit is per chat, not per user, and is not persisted.
* There is no per-app scoping: a `developer` can act on any app.
* The pending confirmation is in-memory, so a daemon restart drops
  every outstanding confirmation.
* There is no way to see *which* Telegram account performed an
  action beyond the chat id.
* The 6-digit code has no attempt counter. The 5-minute TTL is the
  only brake on brute force.

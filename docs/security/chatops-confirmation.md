# The chatops confirmation step

**Status:** implemented (V0.6). This is the narrow companion to
[`chatops-model.md`](./chatops-model.md): it describes the
confirmation gate on its own, because it is the gate that protects
every mutating chatops command.

## The rule

> A mutating chatops action is executed **only** when a pending
> confirmation exists for that chat **and** the callback data that
> carried the press agrees with it.

Both halves matter.

## Why the pending state is the authority

The pending state is created when the bot *proposes* an action, and
it records:

* the action (`PendingAction::Deploy { app_name }` / `Rollback` /
  `Backup`),
* when it was created,
* the id of the message that carried the keyboard.

Its existence is the **only** evidence that the operator was shown
an "Approve / Cancel" prompt for that action. The callback data
alone is not evidence of anything: it is a string the client sends,
and a client can send any string it likes.

## The two failure modes

### 1. Executing without a pending state

The bug this gate closes: the poller used to fall back to
constructing the action from the callback data when there was no
pending state.

```rust
// Before — the confirmation was optional.
let effective_action = pending.unwrap_or_else(|| match action {
    "deploy" => PendingAction::Deploy { app_name: app_name.to_string() },
    ...
});
```

Any Telegram client that could send a `callback_query` with
`callback_data = "deploy:confirm:api"` could deploy the operator's
apps, roll them back, or back them up — with no prompt shown to
anyone. The inline keyboard looked like a safety mechanism and was
not one.

Now a missing pending state is a refusal:

```rust
let effective_action = match resolve_confirmed_action(pending, action, app_name) {
    Ok(a) => a,
    Err(reason) => {
        // answer the callback with an alert, edit the message
        return;
    }
};
```

### 2. Executing the wrong action

A button carries the action in its `callback_data`. If the pending
state says "deploy `api`" and the callback data says
`rollback:other-app`, the press does not match the offer.

The check compares both the verb and the app name:

```rust
fn resolve_confirmed_action(
    pending: Option<PendingAction>,
    callback_action: &str,
    callback_app: &str,
) -> Result<PendingAction, &'static str> {
    let Some(action) = pending else {
        return Err("Nothing to confirm — this request has expired");
    };
    if action.action_name() != callback_action || action.app_name() != callback_app {
        return Err("Action mismatch — refusing");
    }
    Ok(action)
}
```

This matters because a stale button can outlive the message it was
attached to: the operator starts a `/deploy api`, walks away, and
minutes later presses an old button on a *different* app's prompt.
Without the match, that press would run the wrong action.

## The timeout

A pending confirmation expires after **5 minutes**
(`CONFIRMATION_TTL` in `crates/sovereign-chatops/src/state.rs`). The
expiry is enforced in two places:

* `ChatStateManager::resolve_confirmation` returns `None` for an
  expired entry — the confirmation is gone, so the press is refused.
* `Prober`-style background cleanup is not needed; the check is
  lazy.

The 5-minute window is the same order as the binding code's TTL,
and for the same reason: the operator is expected to be present.

## The full path of a mutating command

```
/deploy api
   |
   |-- chat bound?          -- no  -> "Not bound"; stop
   |-- actor resolved?      -- no  -> "Unauthorized"; stop
   |-- chatops.exec?        -- no  -> "Unauthorized"; stop
   |-- rate limit?          -- no  -> "slow down"; stop
   |
   v
store a pending confirmation, reply with Approve / Cancel
   |
   |-- the operator presses Approve
   |      |
   |      |-- pending confirmation exists?   -- no  -> refuse
   |      |-- callback data matches it?      -- no  -> refuse
   |      |-- re-resolve the actor           -- no  -> refuse
   |      v
   |    execute the action, write the audit event
   |
   `-- the operator presses Cancel
          -> drop the pending state, reply "cancelled"
```

## The text path

A text reply ("yes", "do it") is treated the same as a button press:
it resolves the pending confirmation, and it goes through the same
match. The pending state is what authorises the action, not the
reply's wording.

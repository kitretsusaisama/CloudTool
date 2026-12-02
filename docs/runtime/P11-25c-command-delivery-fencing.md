# P11.25c — Job-fenced agent command delivery

**Slice:** 23  
**Scope:** SQLite command dispatch authorization only  
**Status:** Implemented at source level; Rust qualification pending

## Problem

Agent acknowledgements were already rejected when their command fence no longer
matched the current job fence. However, `claim_agent_commands()` selected due
commands using only server identity, delivery state and delivery lease. A
pending command from an older job attempt could therefore be delivered to the
agent after the job had been reclaimed. Rejecting the acknowledgement after
the external side effect was too late.

## Change

The command claim transaction now requires both:

1. `job.fencing_token = agent_command.fencing_token`; and
2. `job.state IN ('running','inspecting')`; and
3. `job.lease_expires_at > now`.

The complete predicate is applied twice:

- while selecting candidate command IDs; and
- in the conditional `UPDATE` that acquires the delivery lease.

Both checks occur in the same SQLite write transaction as the agent-session
lease reservation. A concurrently expired job cannot dispatch new work even
before its sweeper reclaim; a concurrent job reclaim cannot interleave between the
candidate selection and row claim because both operations serialize through
the database write lock; the update still repeats the ownership condition as a
local compare-and-set guard.

Stale commands are retained as pending historical rows rather than silently
rewritten or deleted. They are inert because they cannot pass the dispatch
predicate. A new job attempt gets its own fence-derived command ID and can be
delivered normally.

## Regression coverage

- An old-fence command is inserted while the job is queued.
- The job is claimed, advancing its fence.
- The old command remains pending and is excluded from the delivery batch.
- A command using the current fence is selected and claimed.
- The SQLite verifier executes the production SQL predicates against both
  stale and current rows.

## Limits

This does not cancel an effect that an agent has already started before the
control plane advances the job fence. It also does not solve cross-attempt
reconciliation of a command whose delivery/effect outcome is ambiguous. The
remote deployment saga still has an immutable spec fence that must be
reconciled with the lease fence before control-plane dispatch is enabled.

No Rust compiler/test/clippy or live-agent runtime test was run in this
container because the Rust toolchain is not installed. Do not interpret source
contracts or the focused SQLite exercise as Rust compilation or G3 evidence.

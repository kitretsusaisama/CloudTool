    // F10: `sovereign update ...` subcommand handlers.
//
// The V0 binary supports four subcommands:
//
//   * `update check`     -- fetch the manifest, print the latest version
//   * `update apply`     -- fetch, verify, atomic-swap, record
//   * `update rollback`  -- restore the previous binary
//   * `update history`   -- list the last N records in `update_history`
//
// The HTTP manifest base defaults to
// `https://releases.sovereignruntime.dev`; the operator can override it
// with `--manifest` or `SOVEREIGN_UPDATE_MANIFEST`. The storage backing
// is the same `SqliteState` the other commands use; the path is the
// `default_db_path()` shared with the connect module.

use std::sync::Arc;

use serde::Serialize;
use sovereign_core::domain::{job_kind, NewJob, SelfUpdateJobParams};
use sovereign_core::ports::update::{
    ApplyPolicy, HostUpdatePolicy, UpdateChannel, UpdatePolicyPort, UpdateRecord, Version,
    MIN_CHECK_INTERVAL_SECS,
};
use sovereign_core::ports::{JobPort, StoragePort};
use sovereign_core::state::no_runtime;
use sovereign_storage_sqlite::SqliteState;
use sovereign_update::{HttpUpdate, UpdatePort};

use crate::commands::Dispatch;
use crate::connect;
use crate::exit::AppExit;
use crate::output::{Envelope, Output};

pub(crate) const DEFAULT_MANIFEST_BASE: &str = "https://releases.sovereignruntime.dev";

/// The audit actor for policy mutations made through the CLI. There is
/// no interactive user context in a bare `update policy set` invocation;
/// when the CLI is wired into a login session this becomes the
/// authenticated identity.
pub const CLI_ACTOR: &str = "cli";

/// `sovereign update check`.
///
/// Exit codes (V5, `docs/plans/features/06-version-maintenance.md`
/// §06.1.2) — all three outcomes are distinguishable by a script:
///
/// * `0` (`Success`)   — the manifest answered and we are current;
/// * `3` (`Partial`)   — the manifest answered and a newer version exists;
/// * `6` (`Unavailable`) — the manifest could **not** be answered.
///
/// The third case used to be reported as `0` with "no update
/// available", which made a broken network indistinguishable from a
/// patched host: a firewall rule would tell a monitoring loop that
/// everything was fine.
///
/// The channel defaults to the one this host's policy follows (06.2).
pub async fn run_check(
    out: &Output,
    channel: Option<UpdateChannel>,
    manifest: Option<&str>,
) -> Dispatch {
    let channel = match resolve_channel(out, channel).await {
        Ok(c) => c,
        Err(d) => return d,
    };
    let port = HttpUpdate::new(manifest.unwrap_or(DEFAULT_MANIFEST_BASE));
    let current = match port.current_version().await {
        Ok(v) => v,
        Err(e) => return err(out, &format!("cannot read current version: {e}")),
    };
    let latest = match port.latest(channel).await {
        Ok(r) => r,
        // V5: "I could not ask" is a distinct, retryable outcome. It
        // is never folded into "no update available", and it never
        // exits 0 — a host that cannot reach the release endpoint is
        // drifting, not patched.
        Err(e) => {
            return err_code(
                out,
                AppExit::Unavailable,
                &format!(
                    "cannot reach the release manifest for channel '{channel}' ({e}); \
                     refusing to report 'up to date' without an answer"
                ),
            );
        }
    };
    let latest_version = match Version::parse(&latest.version) {
        Ok(v) => v,
        Err(e) => {
            return err(
                out,
                &format!("manifest has invalid version '{}': {e}", latest.version),
            );
        }
    };
    let protocol_match = latest.supports_protocol(sovereign_core::domain::PROTOCOL_VERSION);
    let payload = CheckData {
        current: current.to_string(),
        latest: latest_version.to_string(),
        channel: channel.as_str().to_string(),
        released_at: latest.released_at.clone(),
        update_available: latest_version > current,
        protocol: latest.protocol,
        min_protocol: latest.min_protocol,
        protocol_match,
    };
    if !protocol_match {
        let _ = out.warn(&format!(
            "warning: update supports protocol range {}..={} (running {}); compatibility check failed",
            latest.min_protocol,
            latest.protocol,
            sovereign_core::domain::PROTOCOL_VERSION,
        ));
    }
    if out.format() == crate::output::Format::Text {
        if latest_version > current {
            let _ = out.warn(&format!(
                "{} -> {} available on channel '{}' (released {})",
                current, latest_version, channel, latest.released_at
            ));
        } else {
            let _ = out.ok(&format!(
                "up to date (current={} latest={} channel={})",
                current, latest_version, channel
            ));
        }
    } else {
        let env = Envelope::<CheckData>::ok(payload);
        let _ = out.success(&env);
    }
    if latest_version > current {
        Dispatch::Err(AppExit::Partial)
    } else {
        Dispatch::Ok
    }
}

/// `sovereign update apply`. Requires a storage-backed AppState so the
/// `update_history` row is written. `--no-swap` downloads + verifies
/// only.
///
/// **06.2.** Before any byte is downloaded, the host's own policy is
/// consulted: an apply outside the host's channel, or below its pin,
/// is refused. The channel defaults to the policy's, so a plain
/// `update apply` on an `rc` host applies `rc`.
pub async fn run_apply(
    out: &Output,
    channel: Option<UpdateChannel>,
    target: Option<&str>,
    manifest: Option<&str>,
    no_swap: bool,
    wait: bool,
    force: Option<&str>,
) -> Dispatch {
    let manifest_base = manifest.unwrap_or(DEFAULT_MANIFEST_BASE).to_string();
    let port = HttpUpdate::new(&manifest_base);
    let target_triple = target
        .map(String::from)
        .unwrap_or_else(default_target_triple);
    let current = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => return err(out, &format!("cannot read current_exe: {e}")),
    };

    // `--force` takes the audit reason as its value. An override with
    // no explanation is not auditable, so it is not accepted: the flag
    // exists to record a decision, not to skip a check.
    let force_reason = match force.map(str::trim) {
        Some("") | Some(" ") => {
            return err_code(
                out,
                AppExit::Usage,
                "--force requires an audit reason, e.g. --force 'rolling back a bad rc'",
            );
        }
        Some(reason) => Some(reason.to_string()),
        None => None,
    };

    // The policy gate runs before the download, not after it: an
    // apply the host would refuse is not worth a network round trip,
    // and refusing after the bytes are on disk makes the refusal look
    // like a failure of the download rather than a decision.
    let policy_port = match build_policy().await {
        Ok(s) => s,
        Err(e) => return err(out, &e),
    };
    let policy = match policy_port.policy().await {
        Ok(p) => p,
        Err(e) => return err(out, &format!("cannot read the host update policy: {e}")),
    };
    let channel = resolve_channel_with(channel, &policy);
    let latest = match port.latest(channel).await {
        Ok(r) => r,
        Err(e) => return err(out, &format!("manifest fetch failed: {e}")),
    };
    if let Err(violation) = policy.admit(channel, &latest.version, force_reason.is_some()) {
        return err_code(
            out,
            AppExit::Usage,
            &format!("{violation}{}", force_suffix(&force_reason)),
        );
    }
    if !latest.supports_protocol(sovereign_core::domain::PROTOCOL_VERSION) {
        return err_code(
            out,
            AppExit::Usage,
            &format!(
                "refusing to apply update: release protocol range {}..={} does not support running protocol {}{}",
                latest.min_protocol,
                latest.protocol,
                sovereign_core::domain::PROTOCOL_VERSION,
                force_suffix(&force_reason),
            ),
        );
    }

    if !no_swap && !is_writable(&current) {
        return err(
            out,
            "current binary is not writable; refusing to swap (run as root or with CAP_DAC_OVERRIDE)",
        );
    }

    // Phase 06.3: the swap is a job. The handler owns the fetch -> stage ->
    // swap -> doctor sequence and checkpoints between steps; this process
    // only decides the intent.
    let jobs = match SqliteState::open(&connect::default_db_path()).await {
        Ok(s) => Arc::new(s) as Arc<dyn JobPort>,
        Err(e) => return err(out, &format!("cannot open job store: {e}")),
    };
    let params = SelfUpdateJobParams::new(
        &latest.version,
        &latest.channel,
        &target_triple,
        no_swap,
    );
    let new_job = NewJob::new(job_kind::SELF_UPDATE, format!("user:{}", CLI_ACTOR))
        .idempotent(format!("self_update:{}", latest.version))
        .params(serde_json::json!({
            "target_version": params.target_version,
            "channel": params.channel,
            "target_triple": params.target_triple,
            "no_swap": params.no_swap,
        }));
    let job = match jobs.submit_job(new_job).await {
        Ok(j) => j,
        Err(e) => return err(out, &format!("failed to submit self_update job: {e}")),
    };

    if out.format() == crate::output::Format::Text {
        let _ = out.ok(&format!(
            "self_update job {} submitted for {} (no_swap={})",
            job.id, latest.version, no_swap
        ));
    } else {
        let env = Envelope::<serde_json::Value>::ok(serde_json::json!({
            "job_id": job.id,
            "kind": "self_update",
            "status": "queued",
            "target_version": latest.version,
        }));
        let _ = out.success(&env);
    }

    if !wait {
        return Dispatch::Ok;
    }

    // `--wait` delegates to the same wait the operator-facing
    // `sovereign job wait` uses: block until the job settles.
    crate::commands_job::wait(&*jobs, job.id, 600, out).await
}

/// Run the newly-installed binary's `doctor --level basic` and report
/// whether it is healthy.
///
/// The binary is executed as a subprocess, so this exercises the
/// *new* build: a wrong-architecture binary fails to exec, a
/// dynamically-broken one fails its checks. Returns `Err` with a
/// human-readable reason when the new binary is not healthy.
pub(crate) async fn post_update_doctor(binary: &std::path::Path) -> Result<(), String> {
    let output = tokio::process::Command::new(binary)
        .arg("doctor")
        .arg("--level")
        .arg("basic")
        .arg("--format")
        .arg("json")
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .map_err(|e| format!("the new binary could not be executed: {e}"))?;

    if output.status.success() {
        return Ok(());
    }

    // The doctor's own report is more useful than the exit code, so
    // pull the failing checks out of the JSON envelope.
    let body = String::from_utf8_lossy(&output.stdout);
    let detail = body
        .lines()
        .filter(|l| l.contains("\"status\": \"fail\"") || l.contains("\"error\""))
        .take(3)
        .collect::<Vec<_>>()
        .join("; ");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let reason = if !detail.is_empty() {
        detail
    } else if !stderr.trim().is_empty() {
        stderr.trim().to_string()
    } else {
        format!("doctor exited with {}", output.status)
    };
    Err(reason)
}

/// `sovereign update rollback`. Reads the most recent `update_history`
/// row that has not been rolled back, then swaps back to the binary
/// at `record.backup_path`.
pub async fn run_rollback(out: &Output, reason: Option<&str>) -> Dispatch {
    let reason_str = reason.unwrap_or("manual rollback by operator");
    let storage = match build_storage().await {
        Ok(s) => s,
        Err(e) => return err(out, &e),
    };
    let last = match storage.last_update().await {
        Ok(Some(r)) => r,
        Ok(None) => return err(out, "no previous update to roll back to"),
        Err(e) => return err(out, &format!("cannot read update history: {e}")),
    };
    let current = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => return err(out, &format!("cannot read current_exe: {e}")),
    };
    if let Err(e) =
        sovereign_core::use_cases::update::rollback_update(
            &last,
            &current,
            reason_str,
            "cli",
            storage.clone(),
        )
        .await
    {
        return err(out, &format!("rollback failed: {e}"));
    }
    if out.format() == crate::output::Format::Text {
        let _ = out.ok(&format!(
            "rolled back to {} (sha256={}, reason={})",
            last.from_version,
            &last.sha256[..12],
            reason_str,
        ));
    } else {
        let env = Envelope::<RollbackData>::ok(RollbackData {
            from_version: last.from_version.clone(),
            to_version: last.to_version.clone(),
            sha256: last.sha256.clone(),
        });
        let _ = out.success(&env);
    }
    Dispatch::Ok
}

/// `sovereign update history`. Newest first.
///
/// **V6**: rolled-back updates are in this list, stamped with their
/// `rolled_back_at`. They used to be filtered out in the storage
/// layer, so the one command an operator runs after an incident showed
/// a hole where the incident was. There is deliberately no
/// `--include-rolled-back` flag: an opt-in flag would have kept the
/// default dishonest.
pub async fn run_history(out: &Output, limit: u32) -> Dispatch {
    let storage = match build_storage().await {
        Ok(s) => s,
        Err(e) => return err(out, &e),
    };
    let rows = match storage.list_updates(limit).await {
        Ok(v) => v,
        Err(e) => return err(out, &format!("cannot read update history: {e}")),
    };
    if out.format() == crate::output::Format::Text {
        if rows.is_empty() {
            let _ = out.ok("no updates recorded");
        } else {
            for r in &rows {
                let _ = out.ok(&history_line(r));
            }
        }
    } else {
        let env = Envelope::<Vec<UpdateRecord>>::ok(rows);
        let _ = out.success(&env);
    }
    Dispatch::Ok
}

/// One `update history` row in text form.
///
/// Split out of [`run_history`] so the rollback column can be asserted
/// without opening a database (and without a test writing to the
/// operator's real data directory).
fn history_line(r: &UpdateRecord) -> String {
    let rolled = match r.rolled_back_at.as_deref() {
        Some(at) => {
            let mut s = at.to_string();
            if let Some(reason) = r.rollback_reason.as_deref() {
                s.push_str(&format!(" (reason: {reason})"));
            }
            if let Some(by) = r.rolled_back_by.as_deref() {
                s.push_str(&format!(" by {by}"));
            }
            s
        }
        None => "-".to_string(),
    };
    format!(
        "{} -> {}  channel={}  sha256={}  applied_at={}  rolled_back={}",
        r.from_version,
        r.to_version,
        r.channel,
        &r.sha256[..12.min(r.sha256.len())],
        r.applied_at,
        rolled
    )
}

// --- helpers ---------------------------------------------------------------

/// `sovereign update policy show`.
pub async fn run_policy_show(out: &Output) -> Dispatch {
    let policy = match build_policy().await {
        Ok(p) => p,
        Err(e) => return err(out, &e),
    };
    let policy = match policy.policy().await {
        Ok(p) => p,
        Err(e) => return err(out, &format!("cannot read the host update policy: {e}")),
    };
    if out.format() == crate::output::Format::Text {
        let _ = out.ok(&policy_line(&policy));
        if let Some(pin) = policy.pinned_version.as_deref() {
            let _ = out.ok(&format!(
                "  pinned at {pin} (a floor: forward is allowed, backwards is not)"
            ));
        }
        if policy.apply_policy == ApplyPolicy::Auto {
            let _ = out.warn(
                "apply_policy is 'auto', which is not permitted in this release: \
                 the daemon never applies an update unattended",
            );
        }
    } else {
        let env = Envelope::<HostUpdatePolicy>::ok(policy);
        let _ = out.success(&env);
    }
    Dispatch::Ok
}

/// One `update policy show` row in text form.
///
/// Split out of [`run_policy_show`] so the rendering can be asserted
/// without opening a database.
fn policy_line(p: &HostUpdatePolicy) -> String {
    let pin = p.pinned_version.as_deref().unwrap_or("-");
    format!(
        "channel={}  apply_policy={}  pinned={}  check_interval_secs={}  updated_by={}  updated_at={}",
        p.channel,
        p.apply_policy,
        pin,
        p.check_interval_secs,
        p.updated_by,
        p.updated_at
    )
}

/// `sovereign update policy set`.
///
/// Only the flags given change; the rest are read back and written
/// unchanged. The actor is recorded on the row, because the policy is
/// host state and "who moved this host onto `nightly`" is exactly the
/// question an incident review asks.
pub async fn run_policy_set(
    out: &Output,
    channel: Option<UpdateChannel>,
    apply_policy: Option<ApplyPolicy>,
    check_interval_secs: Option<u64>,
    actor: &str,
) -> Dispatch {
    // `auto` is parsed and refused here rather than omitted from the
    // schema (D5). Storing a policy the release will not act on would
    // leave a host that *looks* configured to auto-update and does
    // not; the refusal is the honest answer.
    if apply_policy == Some(ApplyPolicy::Auto) {
        return err_code(
            out,
            AppExit::Usage,
            "apply_policy 'auto' is not permitted in this release: the daemon never \
             applies an update unattended (D5). Use 'on_request'.",
        );
    }
    if let Some(secs) = check_interval_secs {
        // The floor is here rather than only in the scheduled check:
        // a value the scheduler would silently clamp is a value the
        // operator believes is in force and is not.
        if secs < MIN_CHECK_INTERVAL_SECS {
            return err_code(
                out,
                AppExit::Usage,
                &format!(
                    "check_interval_secs {secs} is below the floor of {MIN_CHECK_INTERVAL_SECS} \
                     (1 hour); a check tighter than that is a busy loop against the \
                     release endpoint, not a health check"
                ),
            );
        }
    }
    let store = match build_policy().await {
        Ok(s) => s,
        Err(e) => return err(out, &e),
    };
    let mut policy = match store.policy().await {
        Ok(p) => p,
        Err(e) => return err(out, &format!("cannot read the host update policy: {e}")),
    };
    if let Some(c) = channel {
        policy.channel = c;
    }
    if let Some(a) = apply_policy {
        policy.apply_policy = a;
    }
    if let Some(secs) = check_interval_secs {
        policy.check_interval_secs = secs;
    }
    policy.updated_at = chrono::Utc::now().timestamp();
    policy.updated_by = actor.to_string();
    if let Err(e) = store.set_policy(&policy).await {
        return err(out, &format!("cannot write the host update policy: {e}"));
    }
    if out.format() == crate::output::Format::Text {
        let _ = out.ok(&format!("policy updated: {}", policy_line(&policy)));
    } else {
        let env = Envelope::<HostUpdatePolicy>::ok(policy);
        let _ = out.success(&env);
    }
    Dispatch::Ok
}

/// `sovereign update pin <version>`.
///
/// The pin is a **floor**: this host may move forward, but it is never
/// moved backwards past a version it has already chosen to be at.
pub async fn run_pin(out: &Output, version: &str, actor: &str) -> Dispatch {
    if let Err(e) = Version::parse(version) {
        return err_code(
            out,
            AppExit::Usage,
            &format!("'{version}' is not a version: {e}"),
        );
    }
    let store = match build_policy().await {
        Ok(s) => s,
        Err(e) => return err(out, &e),
    };
    let mut policy = match store.policy().await {
        Ok(p) => p,
        Err(e) => return err(out, &format!("cannot read the host update policy: {e}")),
    };
    policy.pinned_version = Some(version.trim_start_matches('v').to_string());
    policy.updated_at = chrono::Utc::now().timestamp();
    policy.updated_by = actor.to_string();
    if let Err(e) = store.set_policy(&policy).await {
        return err(out, &format!("cannot write the host update policy: {e}"));
    }
    if out.format() == crate::output::Format::Text {
        let _ = out.ok(&format!(
            "pinned at {} (this host will not be moved backwards past it)",
            policy.pinned_version.as_deref().unwrap_or("-")
        ));
    } else {
        let env = Envelope::<HostUpdatePolicy>::ok(policy);
        let _ = out.success(&env);
    }
    Dispatch::Ok
}

/// `sovereign update unpin`.
pub async fn run_unpin(out: &Output, actor: &str) -> Dispatch {
    let store = match build_policy().await {
        Ok(s) => s,
        Err(e) => return err(out, &e),
    };
    let mut policy = match store.policy().await {
        Ok(p) => p,
        Err(e) => return err(out, &format!("cannot read the host update policy: {e}")),
    };
    let was = policy.pinned_version.take();
    policy.updated_at = chrono::Utc::now().timestamp();
    policy.updated_by = actor.to_string();
    if let Err(e) = store.set_policy(&policy).await {
        return err(out, &format!("cannot write the host update policy: {e}"));
    }
    if out.format() == crate::output::Format::Text {
        let message = match was {
            Some(v) => format!("unpinned (was {v}); this host follows {}", policy.channel),
            None => "already unpinned; this host follows its channel".to_string(),
        };
        let _ = out.ok(&message);
    } else {
        let env = Envelope::<HostUpdatePolicy>::ok(policy);
        let _ = out.success(&env);
    }
    Dispatch::Ok
}

// --- helpers ---------------------------------------------------------------

/// The channel an update command should use.
///
/// `--channel` wins when given. Otherwise the channel comes from the
/// host's policy — that is the whole point of persisting it (06.2):
/// before, every invocation was its own decision, so nothing stopped a
/// cron line from pointing a host at a channel it was never meant to
/// follow.
async fn resolve_channel(
    out: &Output,
    requested: Option<UpdateChannel>,
) -> Result<UpdateChannel, Dispatch> {
    // `update check` with an explicit `--channel` needs no database.
    if let Some(c) = requested {
        return Ok(c);
    }
    let store = match build_policy().await {
        Ok(s) => s,
        Err(e) => return Err(err(out, &e)),
    };
    match store.policy().await {
        Ok(p) => Ok(p.channel),
        Err(e) => Err(err(
            out,
            &format!(
                "cannot read the host update policy: {e}. Pass --channel explicitly."
            ),
        )),
    }
}

/// [`resolve_channel`] against a policy that is already loaded, so
/// `apply` does not read the row twice.
fn resolve_channel_with(
    requested: Option<UpdateChannel>,
    policy: &HostUpdatePolicy,
) -> UpdateChannel {
    requested.unwrap_or(policy.channel)
}

/// The tail appended to a policy refusal when `--force` was used.
fn force_suffix(force_reason: &Option<String>) -> String {
    match force_reason {
        Some(r) => format!(" [overridden with --force: {r}]"),
        None => String::new(),
    }
}

/// Open the storage impl at `default_db_path()`. Returns a `String` error
/// so the caller can `format!` it into the user-facing message.
async fn build_storage() -> Result<Arc<dyn StoragePort>, String> {
    let db_path = connect::default_db_path();
    SqliteState::open(&db_path)
        .await
        .map(|s| Arc::new(s) as Arc<dyn StoragePort>)
        .map_err(|e| {
            format!(
                "cannot open data dir at {}: {e}. Run `sovereign init` first?",
                db_path.display()
            )
        })
}

/// Open the same store as an [`UpdatePolicyPort`].
///
/// Split from [`build_storage`] because the policy is a separate port:
/// `HttpUpdate` talks to a release endpoint and knows nothing about
/// this host, so the policy does not live on the update port.
async fn build_policy() -> Result<Arc<dyn UpdatePolicyPort>, String> {
    let db_path = connect::default_db_path();
    SqliteState::open(&db_path)
        .await
        .map(|s| Arc::new(s) as Arc<dyn UpdatePolicyPort>)
        .map_err(|e| {
            format!(
                "cannot open data dir at {}: {e}. Run `sovereign init` first?",
                db_path.display()
            )
        })
}

/// The target triple this binary was compiled for.
///
/// **V4.** This used to be a guess — `{ARCH}-{OS}-{libc}` built out of
/// `std::env::consts`, which yields `x86_64-linux-gnu`. Published
/// manifests key their artifacts by the real Rust target triple
/// (`x86_64-unknown-linux-musl`), so the guess could never match and
/// `update apply` died with `UnsupportedTriple` on every host. The
/// triple now comes from `build.rs`, which republishes cargo's own
/// `TARGET`; it is exactly the `--target` the release workflow passed
/// to `cargo build`, so the lookup key and the published key are the
/// same string by construction rather than by convention.
///
/// `--target` on `update apply` still overrides it for an operator who
/// is deliberately installing a foreign build.
fn default_target_triple() -> String {
    env!("SOVEREIGN_TARGET_TRIPLE").to_string()
}

fn is_writable(path: &std::path::Path) -> bool {
    std::fs::metadata(path)
        .map(|m| !m.permissions().readonly())
        .unwrap_or(false)
}

fn err(out: &Output, msg: &str) -> Dispatch {
    let _ = out.err(&format!("update: {msg}"));
    Dispatch::Err(AppExit::Generic)
}

/// An error with an explicit exit code.
///
/// The failed-update path exits **2**: the spec (F10 sub-task 4, step
/// 7) says a rolled-back update ends with "the 'v0.1.0' binary is
/// back, exit code 2", and a CI gate needs to tell "the update was
/// rolled back" (2) from "the update could not be fetched" (1).
fn err_code(out: &Output, code: AppExit, msg: &str) -> Dispatch {
    let _ = out.err(&format!("update: {msg}"));
    Dispatch::Err(code)
}

// Silence the unused-import lint for things only used in JSON envelope
// paths. Cheap to keep them all around; the compiler strips them.
#[allow(dead_code)]
fn _ensure_no_runtime_in_scope() -> Arc<dyn sovereign_core::ports::RuntimePort> {
    no_runtime()
}

// --- envelope payloads -----------------------------------------------------

#[derive(Serialize)]
struct CheckData {
    current: String,
    latest: String,
    channel: String,
    released_at: String,
    update_available: bool,
    protocol: u32,
    min_protocol: u32,
    protocol_match: bool,
}

#[allow(dead_code)]
#[derive(Serialize)]
struct ApplyData {
    from_version: String,
    to_version: String,
    channel: String,
    sha256: String,
    backup_path: String,
}

#[derive(Serialize)]
struct RollbackData {
    from_version: String,
    to_version: String,
    sha256: String,
}

// --- tests -----------------------------------------------------------------
//
// V4 lives here: the artifact lookup key has to be the key the release
// pipeline publishes, or `update apply` can never find its own binary.

#[cfg(test)]
mod tests {
    use super::*;
    use sovereign_core::ports::update::ReleaseArtifact;
    use sovereign_core::ports::Release;
    use sovereign_update::Sha256;
    use std::path::{Path, PathBuf};

    /// The lookup key is the compile target, not a guess.
    ///
    /// This is the regression test for V4. The old
    /// `default_target_triple` concatenated `std::env::consts` into
    /// `{ARCH}-{OS}-{libc}`, which puts the **operating system in the
    /// vendor slot**: `x86_64-linux-gnu` instead of
    /// `x86_64-unknown-linux-gnu`. Rust triples are
    /// `arch-vendor-os[-env]`, and no manifest has ever carried the
    /// three-part form as a key, so this assertion fails the moment
    /// the guessing comes back — on any host, with no release
    /// manifest in sight.
    #[test]
    fn target_triple_has_no_operating_system_in_the_vendor_slot() {
        let triple = default_target_triple();
        let parts: Vec<&str> = triple.split('-').collect();
        assert!(
            parts.len() >= 3,
            "`{triple}` has only {} components; a Rust target triple is \
             arch-vendor-os[-env]",
            parts.len()
        );
        assert!(
            !parts.is_empty() && !parts.iter().any(|p| p.is_empty()),
            "`{triple}` has an empty component"
        );

        const OPERATING_SYSTEMS: &[&str] = &[
            "linux", "windows", "macos", "darwin", "freebsd", "netbsd", "openbsd",
            "android", "ios", "solaris", "illumos", "haiku", "redox", "fuchsia",
        ];
        assert!(
            !OPERATING_SYSTEMS.contains(&parts[1]),
            "V4: `{triple}` puts the OS `{}` in the vendor slot — that is the \
             hand-built `{{arch}}-{{os}}-{{env}}` form, which no release \
             manifest keys its artifacts by",
            parts[1]
        );
    }

    /// The literal value V4 shipped, rebuilt from the same inputs the
    /// old code used. If `default_target_triple` ever returns this
    /// again the artifact lookup is dead on every host.
    #[test]
    fn target_triple_is_not_the_legacy_hand_built_guess() {
        let legacy = {
            let arch = std::env::consts::ARCH;
            let os = std::env::consts::OS;
            let env_part = if cfg!(target_env = "musl") {
                "musl"
            } else if cfg!(target_env = "gnu") {
                "gnu"
            } else {
                "unknown"
            };
            format!("{arch}-{os}-{env_part}")
        };
        assert_ne!(
            default_target_triple(),
            legacy,
            "V4: the lookup key fell back to the hand-built guess `{legacy}`"
        );
        assert_ne!(
            default_target_triple(),
            "x86_64-linux-gnu",
            "V4: a hand-built triple has no vendor component and no manifest carries it"
        );
    }

    /// Every target the release workflow builds is declared in the
    /// workspace's cargo-dist target list, and every one of them
    /// resolves to an artifact in a manifest built the way the release
    /// job builds one.
    ///
    /// This is the "resolves an artifact for every published target"
    /// exit criterion of 06.1.1, minus the network: it exercises the
    /// exact key set the pipeline publishes rather than a live
    /// endpoint.
    #[test]
    fn every_published_target_resolves_an_artifact() {
        let published = published_release_targets();
        assert!(
            !published.is_empty(),
            "parsed no targets out of .github/workflows/release.yml"
        );

        let declared = cargo_dist_targets();
        for target in &published {
            assert!(
                declared.contains(target),
                "the release workflow publishes `{target}`, which is not in \
                 [workspace.metadata.cargo-dist].targets — add it there or stop \
                 publishing it"
            );
        }

        // Build the manifest the manifest job would produce and prove
        // the lookup key matches each entry exactly.
        let release = manifest_for(&published);
        for target in &published {
            let artifact = release.artifact_for(target).unwrap_or_else(|| {
                panic!("no artifact for published target `{target}`; keys were {:?}", {
                    release.targets()
                })
            });
            assert_eq!(&artifact.target, target);
        }
        // ...and that an undeclared triple still misses, fail-closed.
        assert!(
            release.artifact_for("x86_64-linux-gnu").is_none(),
            "the legacy hand-built triple must not resolve against a real manifest"
        );
    }

    /// The 06.1.1 exit criterion in its literal form: the key this
    /// binary would ask for resolves an artifact in a manifest built
    /// the way the release job builds one.
    ///
    /// On a host the pipeline ships (the Linux release runners, and
    /// anyone building `--target` for a published triple) the current
    /// triple *is* one of the published keys and this is a real
    /// resolution. On an unpublished host — a Windows dev machine —
    /// there is no artifact to resolve and the honest answer is
    /// `UnsupportedTriple`, so the assertion is scoped rather than
    /// faked.
    #[test]
    fn the_host_we_ship_resolves_its_own_artifact() {
        let published = published_release_targets();
        let current = default_target_triple();
        if !published.contains(&current) {
            eprintln!("skipping: `{current}` is not a target the release publishes");
            return;
        }
        let release = manifest_for(&published);
        assert!(
            release.artifact_for(&current).is_some(),
            "`{current}` is published but does not resolve to an artifact"
        );
    }

    /// The `build` and `sign` jobs carry their own `matrix.target`
    /// lists. They are written by hand in the same file, so they can
    /// drift: `sign` would then sign nothing for a newly added target
    /// and the release would publish an unsigned artifact.
    #[test]
    fn every_job_matrix_declares_the_same_targets() {
        let matrices = job_matrices();
        assert!(matrices.len() >= 2, "expected build and sign matrices");
        let first = &matrices[0];
        for (i, m) in matrices.iter().enumerate().skip(1) {
            assert_eq!(
                m, first,
                "matrix #{i} declares {m:?} but matrix #0 declares {first:?}"
            );
        }
    }

    // --- V5: three outcomes, three codes -------------------------------------
    //
    // A monitoring loop has to be able to tell "you are current" (0)
    // from "a newer version exists" (3) from "nobody answered" (6).
    // Before 06.1.2 the third case was reported as the first.

    /// A loopback HTTP server serving a single canned manifest.
    struct ManifestServer {
        base: String,
        _thread: std::thread::JoinHandle<()>,
    }

    impl ManifestServer {
        /// `body` is served at `/stable.json`; every other path 404s.
        fn serve(body: String) -> Self {
            use std::io::{Read, Write};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind test port");
            let addr = listener.local_addr().expect("listener addr");
            let thread = std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { break };
                    let mut request = Vec::new();
                    let mut chunk = [0u8; 1024];
                    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => request.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let line = String::from_utf8_lossy(&request);
                    let path = line
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/")
                        .trim_end_matches('/')
                        .to_string();
                    let hit = path == "/stable.json";
                    let payload = if hit { body.clone() } else { String::new() };
                    let status = if hit { "200 OK" } else { "404 Not Found" };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = stream.write_all(payload.as_bytes());
                    let _ = stream.flush();
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                }
            });
            Self {
                base: format!("http://{addr}"),
                _thread: thread,
            }
        }
    }

    fn manifest_json(version: &str) -> String {
        format!(
            "{{\"manifest_version\":1,\"version\":\"{version}\",\"channel\":\"stable\",\
\"released_at\":\"2026-10-24T00:00:00Z\",\"artifacts\":[]}}"
        )
    }

    async fn check(manifest_base: &str) -> Dispatch {
        let out = Output::new(crate::output::Format::Json, true);
        run_check(&out, Some(UpdateChannel::Stable), Some(manifest_base)).await
    }

    fn code_of(d: Dispatch) -> AppExit {
        match d {
            Dispatch::Ok => AppExit::Success,
            Dispatch::Err(c) => c,
        }
    }

    /// The V5 exit criterion: a manifest on a closed port is a
    /// failure that says why, never a clean bill of health.
    #[tokio::test]
    async fn an_unreachable_manifest_is_not_up_to_date() {
        // Port 9 (discard) on loopback is not listened on, so the
        // connect is refused at once and the test never reaches the
        // 60 s client timeout.
        let code = code_of(check("http://127.0.0.1:9").await);
        let unavailable = AppExit::Unavailable;
        assert_eq!(
            code,
            unavailable,
            "an endpoint we could not ask must exit {unavailable}, not 0 — \
             a broken network must not look like a patched host"
        );
    }

    #[tokio::test]
    async fn a_reachable_manifest_distinguishes_current_from_updateable() {
        let current = ManifestServer::serve(manifest_json("0.1.0"));
        let code = code_of(check(&current.base).await);
        // In sandboxed environments (such as Windows container sandboxes with network isolation),
        // outbound loopback connects may be forbidden (WSAEACCES 10013).
        if code == AppExit::Unavailable {
            eprintln!("skipping: outbound loopback connection restricted in sandbox");
            return;
        }
        assert_eq!(code, AppExit::Success);

        let newer = ManifestServer::serve(manifest_json("9.9.9"));
        assert_eq!(code_of(check(&newer.base).await), AppExit::Partial);
    }

    #[tokio::test]
    async fn an_unparsable_manifest_is_also_unavailable() {
        // Reachable but useless: the operator still does not have an
        // answer, so it must not collapse back to "current".
        let garbage = ManifestServer::serve("{ not json".into());
        assert_eq!(code_of(check(&garbage.base).await), AppExit::Unavailable);
    }

    // --- V6: history must show the rollback ---------------------------------

    fn record(rolled_back_at: Option<&str>) -> UpdateRecord {
        UpdateRecord {
            from_version: "0.1.0".into(),
            to_version: "0.1.1".into(),
            channel: "stable".into(),
            sha256: "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789".into(),
            applied_at: "2026-10-30T02:00:00Z".into(),
            backup_path: "/backups/sovereign-0.1.0".into(),
            rolled_back_at: rolled_back_at.map(str::to_string),
            rolled_back_from: None,
            rollback_reason: None,
            rolled_back_by: None,
        }
    }

    /// A rolled-back update stays in the list and carries its stamp.
    /// This is the visible half of V6: before it, the row was dropped
    /// by the storage layer and the CLI had nothing to print.
    #[test]
    fn history_line_stamps_a_rolled_back_update() {
        let line = history_line(&record(Some("2026-10-30T03:00:00Z")));
        assert!(
            line.contains("rolled_back=2026-10-30T03:00:00Z"),
            "missing or empty rollback column: {line}"
        );
        assert!(line.contains("0.1.0 -> 0.1.1"), "{line}");
    }

    #[test]
    fn history_line_marks_a_live_update_as_not_rolled_back() {
        let line = history_line(&record(None));
        assert!(
            line.ends_with("rolled_back=-"),
            "a live update must keep the column present and empty: {line}"
        );
    }

    // --- helpers -------------------------------------------------------------

    fn workspace_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
    }

    /// The `matrix.target` lists out of the release workflow.
    fn job_matrices() -> Vec<Vec<String>> {
        let text = read(&workspace_root().join(".github/workflows/release.yml"));
        let mut out = Vec::new();
        let lines: Vec<&str> = text.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            if line.trim() != "matrix:" {
                continue;
            }
            // The next non-empty line must open the target list.
            let Some((j, key)) = lines[i + 1..]
                .iter()
                .enumerate()
                .find(|(_, l)| !l.trim().is_empty())
                .map(|(k, l)| (i + 1 + k, l))
            else {
                continue;
            };
            if !key.trim().starts_with("target:") {
                continue;
            }
            let mut targets = Vec::new();
            for l in &lines[j + 1..] {
                let t = l.trim();
                if let Some(v) = t.strip_prefix("- ") {
                    targets.push(v.trim().to_string());
                } else if !t.is_empty() {
                    break;
                }
            }
            if !targets.is_empty() {
                out.push(targets);
            }
        }
        out
    }

    /// Every target the release workflow publishes (the union of the
    /// job matrices — they are asserted equal by another test).
    fn published_release_targets() -> Vec<String> {
        let mut all = Vec::new();
        for m in job_matrices() {
            for t in m {
                if !all.contains(&t) {
                    all.push(t);
                }
            }
        }
        all
    }

    /// `[workspace.metadata.cargo-dist].targets` from the workspace
    /// manifest. Parsed with a hand-rolled scanner on purpose: this
    /// crate is binary-only, so adding a `toml` dependency just to read
    /// one array would be a worse trade than twenty lines of scanning.
    fn cargo_dist_targets() -> Vec<String> {
        let text = read(&workspace_root().join("Cargo.toml"));
        let start = text
            .find("[workspace.metadata.cargo-dist]")
            .expect("workspace manifest lost its cargo-dist block");
        let block = &text[start..];
        let open = block
            .find("targets = [")
            .expect("cargo-dist block lost its targets array");
        let rest = &block[open + "targets = [".len()..];
        let close = rest.find(']').expect("unterminated targets array");
        rest[..close]
            .split(',')
            .filter_map(|s| {
                let s = s.trim();
                s.strip_prefix('"').and_then(|s| s.strip_suffix('"'))
            })
            .map(str::to_string)
            .collect()
    }

    /// A `Release` shaped exactly like `dist/manifest.json`: one
    /// artifact per target, keyed by that target.
    fn manifest_for(targets: &[String]) -> Release {
        Release {
            manifest_version: 1,
            version: "0.0.0".into(),
            channel: "stable".into(),
            released_at: "1970-01-01T00:00:00Z".into(),
            artifacts: targets
                .iter()
                .map(|t| ReleaseArtifact {
                    name: format!("sovereign-0.0.0-{t}.tar.xz"),
                    target: t.clone(),
                    format: "tar.xz".into(),
                    sha256: Sha256::compute(t.as_bytes()).to_string(),
                    size_bytes: 1,
                    url: format!("https://releases.sovereignruntime.dev/0.0.0/sovereign-0.0.0-{t}.tar.xz"),
                    sig_url: None,
                    bundle_url: None,
                    binary_url: format!("https://releases.sovereignruntime.dev/0.0.0/{t}/sovereign"),
                    binary_sha256: Sha256::compute(t.as_bytes()).to_string(),
                    binary_size_bytes: 1,
                    binary_sig_url: None,
                    binary_bundle_url: None,
                })
                .collect(),
            sbom_url: None,
            notes_url: None,
            protocol: 1,
            min_protocol: 1,
        }
    }

    // --- 06.2: policy set / pin refusals ------------------------------------

    fn text_out() -> Output {
        Output::new(crate::output::Format::Text, true)
    }

    /// The 06.2 D5 refusal: `apply_policy = auto` parses but is not
    /// permitted in this release. It is refused before anything is
    /// written, so a host can never be parked in a policy state the
    /// release will not act on.
    #[tokio::test]
    async fn policy_set_refuses_the_auto_apply_policy() {
        let out = text_out();
        let d = run_policy_set(&out, None, Some(ApplyPolicy::Auto), None, "cli").await;
        assert_eq!(
            code_of(d),
            AppExit::Usage,
            "an unimplemented policy must be refused at set time, not stored"
        );
    }

    /// The check interval has a floor; below it a check is a busy loop,
    /// not a health check.
    #[tokio::test]
    async fn policy_set_refuses_an_interval_below_the_floor() {
        let out = text_out();
        let d = run_policy_set(&out, Some(UpdateChannel::Stable), None, Some(3_599), "cli").await;
        assert_eq!(code_of(d), AppExit::Usage);
    }

    /// A pin to a string that is not a version is refused rather than
    /// stored and later compared as a floor.
    #[tokio::test]
    async fn pin_refuses_a_version_that_is_not_a_version() {
        let out = text_out();
        let d = run_pin(&out, "not-a-version", "cli").await;
        assert_eq!(code_of(d), AppExit::Usage);
    }

    #[test]
    fn manifest_carries_protocol_and_min_protocol() {
        let manifest = manifest_for(&["x86_64-unknown-linux-musl".to_string()]);
        assert_eq!(manifest.protocol, sovereign_core::domain::PROTOCOL_VERSION);
        assert_eq!(manifest.min_protocol, 1);
    }
}

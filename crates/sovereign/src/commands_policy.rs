//! P23 Rego policy lifecycle and deploy enforcement.
use std::path::{Path, PathBuf};
use std::collections::{BTreeMap, BTreeSet};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Value};
use sovereign_core::domain::{App, AppEnv, SecretStatus};
use sovereign_core::ports::{SecretsPort, StoragePort};
use sovereign_policy_rego::{
    evaluate, migration_templates, validate_custom_pack, CustomPackSource,
    PolicyDecision, PolicyOutcome,
};
use sha2::{Digest, Sha256};
use sqlx::Row;
use sovereign_storage_sqlite::{PolicyEvaluationEvidence, SqliteState};

use crate::cli::{Cmd, RegoPolicyCmd};
use crate::commands::Dispatch;
use crate::exit::AppExit;
use crate::output::{Envelope, Output};

const MAX_POLICY_FILE_BYTES: u64 = 262_144;

pub async fn run(cmd: &Cmd, out: &Output) -> Dispatch {
    let cmd = match cmd {
        Cmd::Policy { cmd } => cmd,
        _ => return Dispatch::Err(AppExit::Generic),
    };
    match cmd {
        RegoPolicyCmd::Check { app, env } => check_app(app, env, out).await,
        RegoPolicyCmd::Install { path, id } => install(path, id.as_deref(), out).await,
        RegoPolicyCmd::List => list(out).await,
        RegoPolicyCmd::Enable { pack } => set_enabled(pack, true, out).await,
        RegoPolicyCmd::Disable { pack } => set_enabled(pack, false, out).await,
        RegoPolicyCmd::Templates => templates(out),
        RegoPolicyCmd::CheckBucket { app, env, bucket, acl } => check_bucket(app, env, bucket, acl, out).await,
    }
}

/// Evaluate a deploy against the same durable pack state used by the CLI.
/// This function is called both before CLI submission and again by daemon
/// workers, so webhook/API/remote submissions cannot bypass enforcement.
pub async fn evaluate_deploy(
    db_path: &Path,
    app: &App,
    image_ref: &str,
    environment: AppEnv,
    actor: &str,
    warn_allow: bool,
    secrets: Option<&dyn SecretsPort>,
    native_artifact: Option<&Path>,
) -> Result<PolicyDecision, String> {
    let signature = if let Some(path) = native_artifact {
        verify_native_signature(path).await
    } else {
        verify_oci_signature(image_ref).await
    };
    let state = SqliteState::open(db_path).await.map_err(|e| format!("open policy state: {e}"))?;
    let facts = collect_policy_facts(&state, app, environment, secrets).await;
    let decision = evaluate_app_snapshot(&state, app, image_ref, environment, actor, &signature, &facts, warn_allow).await;
    state.pool().close().await;
    decision
}

/// Apply the policy result for a deploy. WARN requires explicit opt-in;
/// DENY and evaluator/storage failures always stop execution.
pub async fn enforce_deploy(
    db_path: &Path,
    app: &App,
    image_ref: &str,
    environment: AppEnv,
    actor: &str,
    warn_allow: bool,
    secrets: Option<&dyn SecretsPort>,
    native_artifact: Option<&Path>,
) -> Result<PolicyDecision, String> {
    let decision = evaluate_deploy(db_path, app, image_ref, environment, actor, warn_allow, secrets, native_artifact).await?;
    match decision.decision {
        PolicyOutcome::Allow => Ok(decision),
        PolicyOutcome::Deny => Err(format_policy_block(&decision)),
        PolicyOutcome::Warn if warn_allow => {
            tracing::warn!(app = %app.name, reasons = ?decision.reasons, actor, "policy WARN explicitly overridden for deploy");
            Ok(decision)
        }
        PolicyOutcome::Warn => Err(format!(
            "policy returned WARN; deploy is blocked unless --policy-warn-allow is supplied: {}",
            decision.reasons.join("; ")
        )),
    }
}

async fn evaluate_app_snapshot(
    state: &SqliteState,
    app: &App,
    image_ref: &str,
    environment: AppEnv,
    actor: &str,
    signature: &ImageSignatureEvidence,
    facts: &PolicyFacts,
    warn_allow: bool,
) -> Result<PolicyDecision, String> {
    let enabled_builtin_ids = state.enabled_builtin_policy_ids().await.map_err(|e| format!("load enabled builtin policies: {e}"))?;
    let custom_rows = state.enabled_custom_policy_packs().await.map_err(|e| format!("load enabled custom policies: {e}"))?;
    let custom = custom_rows.into_iter().map(|row| CustomPackSource {
        id: row.pack_id,
        package: row.package,
        source: row.source,
        sha256: row.sha256,
    }).collect::<Vec<_>>();
    let input = build_deploy_input(app, image_ref, environment, signature, facts);
    let decision = evaluate(&input, &enabled_builtin_ids, &custom).map_err(|e| format!("evaluate Rego policy: {e}"))?;
    let reasons = decision.reasons.clone();
    let evidence = PolicyEvaluationEvidence {
        app_id: Some(app.id.0.as_bytes().to_vec()),
        app_name: Some(app.name.clone()),
        environment: environment.as_str().to_string(),
        action: "deploy".to_string(),
        decision: match decision.decision { PolicyOutcome::Allow => "allow", PolicyOutcome::Deny => "deny", PolicyOutcome::Warn => "warn" }.to_string(),
        reasons,
        input_sha256: decision.input_sha256.clone(),
        policy_sha256: decision.policy_sha256.clone(),
        evaluated_packs: decision.evaluated_packs.clone(),
        actor: actor.to_owned(),
        warn_override: decision.decision == PolicyOutcome::Warn && warn_allow,
    };
    state.record_policy_evaluation(&evidence).await.map_err(|e| format!("persist policy evaluation/audit: {e}"))?;
    Ok(decision)
}

/// Authorize a bucket mutation before the provider receives the request.
/// Object-storage adapters must call this immediately before their side effect
/// and must not treat an Allow from a previous request as reusable.
pub async fn authorize_bucket_change(
    db_path: &Path,
    app: &App,
    environment: AppEnv,
    actor: &str,
    bucket_name: &str,
    acl: &str,
    warn_allow: bool,
) -> Result<PolicyDecision, String> {
    if bucket_name.is_empty() || bucket_name.len() > 255
        || bucket_name.chars().any(|c| c.is_control() || c.is_whitespace())
        || !matches!(acl, "private" | "public-read" | "authenticated-read")
    {
        return Err("bucket policy request has an invalid name or ACL".into());
    }
    let state = SqliteState::open(db_path).await.map_err(|e| format!("open policy state: {e}"))?;
    let enabled = state.enabled_builtin_policy_ids().await.map_err(|e| format!("load enabled builtin policies: {e}"))?;
    let custom_rows = state.enabled_custom_policy_packs().await.map_err(|e| format!("load enabled custom policies: {e}"))?;
    let custom = custom_rows.into_iter().map(|row| CustomPackSource {
        id: row.pack_id, package: row.package, source: row.source, sha256: row.sha256,
    }).collect::<Vec<_>>();
    let input = json!({
        "kind": "config_change",
        "environment": environment.as_str(),
        "app": {"name": app.name, "owner": app.owner},
        "resources": [{"type": "bucket", "name": bucket_name, "acl": acl}],
    });
    let decision = evaluate(&input, &enabled, &custom).map_err(|e| format!("evaluate bucket policy: {e}"))?;
    let evidence = PolicyEvaluationEvidence {
        app_id: Some(app.id.0.as_bytes().to_vec()),
        app_name: Some(app.name.clone()),
        environment: environment.as_str().to_string(),
        action: "config_change".to_string(),
        decision: match decision.decision { PolicyOutcome::Allow => "allow", PolicyOutcome::Deny => "deny", PolicyOutcome::Warn => "warn" }.to_string(),
        reasons: decision.reasons.clone(),
        input_sha256: decision.input_sha256.clone(),
        policy_sha256: decision.policy_sha256.clone(),
        evaluated_packs: decision.evaluated_packs.clone(),
        actor: actor.to_owned(),
        warn_override: decision.decision == PolicyOutcome::Warn && warn_allow,
    };
    state.record_policy_evaluation(&evidence).await.map_err(|e| format!("persist bucket policy evaluation/audit: {e}"))?;
    state.pool().close().await;
    match decision.decision {
        PolicyOutcome::Allow => Ok(decision),
        PolicyOutcome::Deny => Err(format_policy_block(&decision)),
        PolicyOutcome::Warn if warn_allow => Ok(decision),
        PolicyOutcome::Warn => Err(format!("bucket configuration policy returned WARN; explicit override required: {}", decision.reasons.join("; "))),
    }
}

#[derive(Debug, Default)]
struct PolicyFacts {
    encryption_at_rest: bool,
    encryption_algorithm: String,
    encryption_source: String,
    encryption_key_reference_sha256: String,
    encryption_evidence_sha256: String,
    cost_evidence_verified: bool,
    cost_period_start_unix: i64,
    cost_period_end_unix: i64,
    cost_observed_at_unix: i64,
    observed_egress_bytes: u64,
    egress_budget_bytes: u64,
    instance_type: String,
    allowed_instance_types: Vec<String>,
    cost_source: String,
    cost_evidence_sha256: String,
    migration_inventory_complete: bool,
    next_branches: Vec<String>,
    migrations: Vec<crate::policy_inventory::MigrationFact>,
    inventory_reason: Option<String>,
}

fn build_deploy_input(
    app: &App,
    image_ref: &str,
    environment: AppEnv,
    signature: &ImageSignatureEvidence,
    facts: &PolicyFacts,
) -> Value {
    // Only allowlisted facts enter Rego. Evidence provenance and hashes are
    // included; plaintext credentials and raw database URLs never are.
    let yaml: serde_yaml::Value = serde_yaml::from_str(&app.config_yaml).unwrap_or(serde_yaml::Value::Null);
    let (db_engine, lock_timeout) = database_policy_facts(&yaml);
    json!({
        "kind": "deploy",
        "environment": environment.as_str(),
        "app": {
            "name": &app.name,
            "owner": &app.owner,
            "db": {"engine": db_engine, "pool": {"lock_timeout": lock_timeout}},
            "migrations": facts.migrations,
            "security": {
                "audit_log_enabled": true,
                "encryption_at_rest": facts.encryption_at_rest,
                "encryption_algorithm": facts.encryption_algorithm,
                "encryption_evidence_source": facts.encryption_source,
                "encryption_key_reference_sha256": facts.encryption_key_reference_sha256,
                "encryption_evidence_sha256": facts.encryption_evidence_sha256
            }
        },
        "image": {
            "ref": signature.artifact_ref.as_deref().unwrap_or(image_ref),
            "signature_verified": signature.verified,
            "attestation_source": if signature.verified { "cosign-static-key" } else { "unverified" },
            "verification_key_sha256": signature.key_sha256
        },
        "resources": [],
        "cost": {
            "evidence_verified": facts.cost_evidence_verified,
            "billing_period_start_unix": facts.cost_period_start_unix,
            "billing_period_end_unix": facts.cost_period_end_unix,
            "observed_at_unix": facts.cost_observed_at_unix,
            "observed_egress_bytes": facts.observed_egress_bytes,
            "egress_budget_bytes": facts.egress_budget_bytes,
            "instance_type": facts.instance_type,
            "allowed_instance_types": facts.allowed_instance_types,
            "evidence_source": facts.cost_source,
            "evidence_sha256": facts.cost_evidence_sha256
        },
        "release": {
            "inventory_complete": facts.migration_inventory_complete,
            "next_branches": facts.next_branches,
            "inventory_reason": facts.inventory_reason
        }
    })
}

/// Assemble all external facts from trusted platform interfaces. Missing or
/// stale evidence remains false/unknown and is handled by fail-closed Rego.
async fn collect_policy_facts(
    state: &SqliteState,
    app: &App,
    environment: AppEnv,
    secrets: Option<&dyn SecretsPort>,
) -> PolicyFacts {
    let yaml: serde_yaml::Value = serde_yaml::from_str(&app.config_yaml).unwrap_or(serde_yaml::Value::Null);
    let (db_engine, _) = database_policy_facts(&yaml);
    let mut facts = PolicyFacts::default();

    if let Some(resource_id) = yaml_get(&yaml, &["database", "resource_id"]).and_then(yaml_scalar_string) {
        match crate::policy_evidence::load_encryption(&app.id.to_string(), environment.as_str(), &resource_id) {
            Ok(evidence) => {
                facts.encryption_at_rest = evidence.verified;
                facts.encryption_algorithm = evidence.algorithm;
                facts.encryption_source = evidence.source;
                facts.encryption_key_reference_sha256 = evidence.key_reference_sha256;
                facts.encryption_evidence_sha256 = evidence.payload_sha256;
            }
            Err(error) => tracing::warn!(app = %app.name, reason = %error, "no trusted database encryption evidence available"),
        }
    }
    match crate::policy_evidence::load_cost(&app.id.to_string(), environment.as_str()) {
        Ok(evidence) => {
            facts.cost_evidence_verified = true;
            facts.cost_period_start_unix = evidence.period_start_unix;
            facts.cost_period_end_unix = evidence.period_end_unix;
            facts.cost_observed_at_unix = evidence.observed_at_unix;
            facts.observed_egress_bytes = evidence.observed_egress_bytes;
            facts.egress_budget_bytes = evidence.egress_budget_bytes;
            facts.instance_type = evidence.instance_type;
            facts.allowed_instance_types = evidence.allowed_instance_types;
            facts.cost_source = evidence.source;
            facts.cost_evidence_sha256 = evidence.payload_sha256;
        }
        Err(error) => tracing::warn!(app = %app.name, reason = %error, "no trusted egress/instance cost evidence available"),
    }

    if db_engine.is_empty() {
        facts.migration_inventory_complete = true;
        return facts;
    }

    let git_source = match state.get_git_source(app.id).await {
        Ok(source) => source,
        Err(error) => {
            facts.inventory_reason = Some(format!("cannot read stored Git source: {error}"));
            return facts;
        }
    };
    let repo_url = git_source.as_ref().map(|source| source.repo_url.clone())
        .or_else(|| app.source_repo.clone())
        .or_else(|| app.git_repo.clone());
    let Some(repo_url) = repo_url else {
        facts.inventory_reason = Some("database-backed app has no Git source; migration inventory cannot be attested".into());
        return facts;
    };
    let current_branch = git_source.as_ref().map(|source| source.git_ref.clone())
        .or_else(|| app.source_branch.clone()).unwrap_or_else(|| "main".into());
    let ssh_key_ref = git_source.as_ref().and_then(|source| source.key_secret_ref.as_deref());
    let ssh_key = if let Some(secret_ref) = ssh_key_ref {
        match decrypt_active_secret(state, app, secrets, secret_ref).await {
            Some(key) => Some(key),
            None => {
                facts.inventory_reason = Some("configured Git deploy key is unavailable or cannot be decrypted".into());
                return facts;
            }
        }
    } else { None };
    if repo_url.starts_with("git@") && ssh_key.is_none() {
        facts.inventory_reason = Some("SSH Git inventory requires an explicit active deploy-key secret; ambient SSH agents are not accepted".into());
        return facts;
    }
    let inventory = crate::policy_inventory::inspect_remote(repo_url, current_branch, ssh_key).await;
    facts.migration_inventory_complete = inventory.inventory_complete;
    facts.next_branches = inventory.next_branches;
    facts.migrations = inventory.migrations;
    facts.inventory_reason = inventory.reason;

    // PostgreSQL row estimates are read directly from the app database with
    // the encrypted DATABASE_URL secret. Only recently analyzed rows are
    // considered authoritative enough for DDL risk gating.
    if db_engine.eq_ignore_ascii_case("postgres") && facts.migrations.iter().any(|m| m.alters_table || m.creates_index) {
        if let Some(database_url) = database_url(state, app, secrets).await {
            let tables = facts.migrations.iter().filter(|m| m.alters_table || m.creates_index)
                .map(|m| m.table.clone()).filter(|t| !t.is_empty()).collect::<BTreeSet<_>>();
            match postgres_table_rows(&database_url, &tables).await {
                Ok(counts) => {
                    for migration in &mut facts.migrations {
                        if let Some(rows) = counts.get(&migration.table) {
                            migration.table_rows = *rows;
                            migration.table_rows_known = true;
                        }
                    }
                }
                Err(reason) => tracing::warn!(app = %app.name, %reason, "PostgreSQL migration row-count evidence unavailable"),
            }
        }
    }
    facts
}

async fn decrypt_active_secret(
    state: &SqliteState,
    app: &App,
    secrets: Option<&dyn SecretsPort>,
    secret_ref: &str,
) -> Option<Vec<u8>> {
    let secrets = secrets?;
    let rows = state.list_secrets(app.id).await.ok()?;
    let matching = rows.into_iter().filter(|row| row.key == secret_ref && row.status == SecretStatus::Active).collect::<Vec<_>>();
    if matching.len() != 1 { return None; }
    secrets.decrypt(&matching[0].ciphertext).ok()
}

async fn database_url(state: &SqliteState, app: &App, secrets: Option<&dyn SecretsPort>) -> Option<String> {
    let yaml: serde_yaml::Value = serde_yaml::from_str(&app.config_yaml).ok()?;
    let key = yaml_get(&yaml, &["database", "url_ref"]).and_then(yaml_scalar_string).unwrap_or_else(|| "DATABASE_URL".into());
    let bytes = decrypt_active_secret(state, app, secrets, &key).await?;
    if bytes.is_empty() || bytes.len() > 8192 { return None; }
    let value = String::from_utf8(bytes).ok()?;
    if !(value.starts_with("postgres://") || value.starts_with("postgresql://")) || value.chars().any(char::is_control) { return None; }
    Some(value)
}

async fn postgres_table_rows(database_url: &str, tables: &BTreeSet<String>) -> Result<BTreeMap<String, u64>, String> {
    if tables.is_empty() { return Ok(BTreeMap::new()); }
    let pool = sqlx::postgres::PgPoolOptions::new().max_connections(1)
        .acquire_timeout(Duration::from_secs(4))
        .connect(database_url).await.map_err(|_| "database connection for policy inspection failed".to_string())?;
    let query = "SELECT schemaname, relname, n_live_tup::bigint AS live_rows, COALESCE(GREATEST(last_analyze, last_autoanalyze) >= NOW() - INTERVAL '24 hours', FALSE) AS stats_fresh FROM pg_stat_user_tables WHERE schemaname NOT IN ('pg_catalog', 'information_schema') ORDER BY schemaname, relname LIMIT 5000";
    let result = tokio::time::timeout(Duration::from_secs(5), sqlx::query(query).fetch_all(&pool)).await;
    let rows = match result {
        Ok(Ok(rows)) => rows,
        Ok(Err(_)) => { pool.close().await; return Err("cannot read pg_stat_user_tables with app database credentials".into()); }
        Err(_) => { pool.close().await; return Err("pg_stat_user_tables inspection timed out".into()); }
    };
    let mut qualified_counts = BTreeMap::new();
    // Unqualified SQL identifiers are only resolved when the catalog contains
    // exactly one matching relation name. Choosing the largest duplicate from
    // two schemas can attach the wrong table's size to a migration.
    let mut unqualified_counts: BTreeMap<String, Option<u64>> = BTreeMap::new();
    for row in rows {
        let schema: String = row.try_get("schemaname").map_err(|_| "invalid pg_stat_user_tables schema result")?;
        let table: String = row.try_get("relname").map_err(|_| "invalid pg_stat_user_tables table result")?;
        let live_rows: i64 = row.try_get("live_rows").map_err(|_| "invalid pg_stat_user_tables row count")?;
        let fresh: bool = row.try_get("stats_fresh").map_err(|_| "invalid pg_stat_user_tables freshness result")?;
        if !fresh || live_rows < 0 { continue; }
        record_postgres_table_count(
            &mut qualified_counts,
            &mut unqualified_counts,
            &tables,
            &schema,
            &table,
            live_rows as u64,
        );
    }
    for (table, rows) in unqualified_counts {
        if let Some(rows) = rows { qualified_counts.insert(table, rows); }
    }
    pool.close().await;
    Ok(qualified_counts)
}

fn record_postgres_table_count(
    qualified_counts: &mut BTreeMap<String, u64>,
    unqualified_counts: &mut BTreeMap<String, Option<u64>>,
    requested: &BTreeSet<String>,
    schema: &str,
    table: &str,
    rows: u64,
) {
    let qualified = format!("{schema}.{table}");
    if requested.contains(&qualified) { qualified_counts.insert(qualified, rows); }
    if requested.contains(table) {
        // A second schema with the same relname makes an unqualified lookup
        // ambiguous. Preserve that ambiguity instead of selecting MAX(rows).
        unqualified_counts.entry(table.to_owned())
            .and_modify(|current| *current = None)
            .or_insert(Some(rows));
    }
}

#[derive(Debug, Clone)]
struct ImageSignatureEvidence {
    verified: bool,
    key_sha256: Option<String>,
    artifact_ref: Option<String>,
}

/// Verify an OCI image with an operator-owned cosign public key. There is no
/// shell interpolation, PATH lookup, keyless identity fallback, or trust-on-
/// first-use. Missing/insecure trust material produces a deny fact.
async fn verify_oci_signature(image_ref: &str) -> ImageSignatureEvidence {
    let key_path = std::env::var_os("SOVEREIGN_COSIGN_PUBLIC_KEY")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/etc/sovereign/trust/cosign.pub"));
    let binary_candidates = std::env::var_os("SOVEREIGN_COSIGN_BIN")
        .map(PathBuf::from)
        .into_iter()
        .chain([PathBuf::from("/usr/bin/cosign"), PathBuf::from("/usr/local/bin/cosign")]);

    if !is_immutable_digest_ref(image_ref) {
        tracing::warn!(image_ref, "image reference must be pinned to an immutable sha256 digest");
        return ImageSignatureEvidence { verified: false, key_sha256: None, artifact_ref: None };
    }
    if !trusted_rooted_file(&key_path, false) {
        tracing::warn!(path = %key_path.display(), "cosign trust key missing or fails ownership/permission checks");
        return ImageSignatureEvidence { verified: false, key_sha256: None, artifact_ref: None };
    }
    let key_bytes = match std::fs::read(&key_path) {
        Ok(bytes) if !bytes.is_empty() && bytes.len() <= 64 * 1024 => bytes,
        _ => return ImageSignatureEvidence { verified: false, key_sha256: None, artifact_ref: None },
    };
    let key_sha256 = hex::encode(Sha256::digest(&key_bytes));
    let binary = binary_candidates.into_iter().find(|path| trusted_rooted_file(path, true));
    let Some(binary) = binary else {
        tracing::warn!("cosign binary is unavailable or fails ownership/permission checks");
        return ImageSignatureEvidence { verified: false, key_sha256: Some(key_sha256), artifact_ref: None };
    };

    let mut command = tokio::process::Command::new(&binary);
    command.arg("verify").arg("--key").arg(&key_path).arg(image_ref)
        .env_clear().env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    // Cosign may need the operator's registry credentials. Only pass the
    // explicit config roots; do not forward arbitrary process environment.
    for variable in ["HOME", "DOCKER_CONFIG", "REGISTRY_AUTH_FILE"] {
        if let Some(value) = std::env::var_os(variable) { command.env(variable, value); }
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            tracing::warn!(%error, "cosign verification process failed to start");
            return ImageSignatureEvidence { verified: false, key_sha256: Some(key_sha256), artifact_ref: None };
        }
    };
    // Drain both pipes concurrently with process wait. Sequential pipe reads
    // can deadlock when a child fills stderr while the parent waits on stdout.
    let stdout_task = child.stdout.take().map(|stream| tokio::spawn(read_bounded(stream)));
    let stderr_task = child.stderr.take().map(|stream| tokio::spawn(read_bounded(stream)));
    let status = match tokio::time::timeout(Duration::from_secs(30), child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(error)) => {
            tracing::warn!(%error, "wait for cosign verification failed");
            return ImageSignatureEvidence { verified: false, key_sha256: Some(key_sha256), artifact_ref: None };
        }
        Err(_) => {
            tracing::warn!(image_ref, "cosign verification timed out");
            return ImageSignatureEvidence { verified: false, key_sha256: Some(key_sha256), artifact_ref: None };
        }
    };
    let stdout = match stdout_task { Some(task) => match task.await { Ok(Ok(value)) => value, _ => return ImageSignatureEvidence { verified: false, key_sha256: Some(key_sha256), artifact_ref: None } }, None => (Vec::new(), false) };
    let stderr = match stderr_task { Some(task) => match task.await { Ok(Ok(value)) => value, _ => return ImageSignatureEvidence { verified: false, key_sha256: Some(key_sha256), artifact_ref: None } }, None => (Vec::new(), false) };
    if stdout.1 || stderr.1 {
        tracing::warn!(image_ref, "cosign verification output exceeded the 1 MiB safety limit");
        return ImageSignatureEvidence { verified: false, key_sha256: Some(key_sha256), artifact_ref: None };
    }
    if !status.success() {
        tracing::warn!(image_ref, status = %status, stderr = %String::from_utf8_lossy(&stderr.0), "cosign did not verify the image signature");
        return ImageSignatureEvidence { verified: false, key_sha256: Some(key_sha256), artifact_ref: None };
    }
    ImageSignatureEvidence { verified: true, key_sha256: Some(key_sha256), artifact_ref: None }
}

/// Verify a native `.sov` archive using the same operator-owned Cosign key
/// as OCI images. The artifact is opened with O_NOFOLLOW and streamed to
/// `cosign verify-blob` via stdin, so the bytes hashed for the evidence are
/// exactly the bytes checked by the signature verifier (no path TOCTOU).
async fn verify_native_signature(path: &Path) -> ImageSignatureEvidence {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let denied = || ImageSignatureEvidence { verified: false, key_sha256: None, artifact_ref: None };
    let key_path = std::env::var_os("SOVEREIGN_COSIGN_PUBLIC_KEY")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/etc/sovereign/trust/cosign.pub"));
    if !trusted_rooted_file(&key_path, false) { return denied(); }
    let key_bytes = match std::fs::read(&key_path) {
        Ok(bytes) if !bytes.is_empty() && bytes.len() <= 64 * 1024 => bytes,
        _ => return denied(),
    };
    let key_sha256 = hex::encode(Sha256::digest(&key_bytes));
    if !path_has_no_symlink_components(path) {
        return ImageSignatureEvidence { verified: false, key_sha256: Some(key_sha256), artifact_ref: None };
    }
    let mut signature_name = path.as_os_str().to_os_string();
    signature_name.push(".sig");
    let signature_source_path = PathBuf::from(signature_name);
    if !path_has_no_symlink_components(&signature_source_path) {
        return ImageSignatureEvidence { verified: false, key_sha256: Some(key_sha256), artifact_ref: None };
    }
    // Open the sidecar without following a final-component symlink, then copy
    // the exact bytes into a private temporary file. Cosign receives only that
    // immutable snapshot, not a mutable user-controlled pathname.
    let mut signature_options = std::fs::OpenOptions::new();
    signature_options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        signature_options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let mut signature_source = match signature_options.open(&signature_source_path) {
        Ok(file) => file,
        Err(_) => return ImageSignatureEvidence { verified: false, key_sha256: Some(key_sha256), artifact_ref: None },
    };
    let signature_meta = match signature_source.metadata() {
        Ok(meta) if meta.is_file() && meta.len() > 0 && meta.len() <= 1024 * 1024 => meta,
        _ => return ImageSignatureEvidence { verified: false, key_sha256: Some(key_sha256), artifact_ref: None },
    };
    use std::io::{Read as _, Write as _};
    let mut signature_bytes = Vec::with_capacity(signature_meta.len() as usize);
    if signature_source.by_ref().take(1024 * 1024 + 1).read_to_end(&mut signature_bytes).is_err()
        || signature_bytes.len() as u64 != signature_meta.len()
        || signature_bytes.is_empty()
        || signature_bytes.len() > 1024 * 1024
    {
        return ImageSignatureEvidence { verified: false, key_sha256: Some(key_sha256), artifact_ref: None };
    }
    let mut signature_snapshot = match tempfile::NamedTempFile::new() {
        Ok(file) => file,
        Err(_) => return ImageSignatureEvidence { verified: false, key_sha256: Some(key_sha256), artifact_ref: None },
    };
    if signature_snapshot.write_all(&signature_bytes).is_err()
        || signature_snapshot.flush().is_err()
        || signature_snapshot.as_file().sync_all().is_err()
    {
        return ImageSignatureEvidence { verified: false, key_sha256: Some(key_sha256), artifact_ref: None };
    }
    let signature_path = signature_snapshot.path().to_path_buf();
    let binary_candidates = std::env::var_os("SOVEREIGN_COSIGN_BIN")
        .map(PathBuf::from)
        .into_iter()
        .chain([PathBuf::from("/usr/bin/cosign"), PathBuf::from("/usr/local/bin/cosign")]);
    let Some(binary) = binary_candidates.into_iter().find(|candidate| trusted_rooted_file(candidate, true)) else {
        return ImageSignatureEvidence { verified: false, key_sha256: Some(key_sha256), artifact_ref: None };
    };

    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let source = match options.open(path).await {
        Ok(file) => file,
        Err(_) => return ImageSignatureEvidence { verified: false, key_sha256: Some(key_sha256), artifact_ref: None },
    };
    let metadata = match source.metadata().await {
        Ok(meta) if meta.is_file() && meta.len() > 0 && meta.len() <= 8 * 1024 * 1024 * 1024 => meta,
        _ => return ImageSignatureEvidence { verified: false, key_sha256: Some(key_sha256), artifact_ref: None },
    };
    let _ = metadata;

    let mut command = tokio::process::Command::new(&binary);
    command.arg("verify-blob").arg("--key").arg(&key_path)
        .arg("--signature").arg(&signature_path).arg("-")
        .env_clear().env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(_) => return ImageSignatureEvidence { verified: false, key_sha256: Some(key_sha256), artifact_ref: None },
    };
    let stdout_task = child.stdout.take().map(|stream| tokio::spawn(read_bounded(stream)));
    let stderr_task = child.stderr.take().map(|stream| tokio::spawn(read_bounded(stream)));
    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.kill().await;
        return ImageSignatureEvidence { verified: false, key_sha256: Some(key_sha256), artifact_ref: None };
    };
    let writer = tokio::spawn(async move {
        let mut source = source;
        let mut hash = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let count = source.read(&mut buffer).await.map_err(|_| "artifact read failed")?;
            if count == 0 { break; }
            hash.update(&buffer[..count]);
            stdin.write_all(&buffer[..count]).await.map_err(|_| "Cosign verifier closed stdin")?;
        }
        stdin.shutdown().await.map_err(|_| "Cosign verifier stdin close failed")?;
        Ok::<String, &'static str>(hex::encode(hash.finalize()))
    });
    let status = match tokio::time::timeout(Duration::from_secs(60), child.wait()).await {
        Ok(Ok(status)) => status,
        _ => {
            let _ = child.kill().await;
            return ImageSignatureEvidence { verified: false, key_sha256: Some(key_sha256), artifact_ref: None };
        }
    };
    let digest = match writer.await { Ok(Ok(digest)) => digest, _ => return ImageSignatureEvidence { verified: false, key_sha256: Some(key_sha256), artifact_ref: None } };
    let stdout = match stdout_task { Some(task) => match task.await { Ok(Ok(value)) => value, _ => return ImageSignatureEvidence { verified: false, key_sha256: Some(key_sha256), artifact_ref: None } }, None => (Vec::new(), false) };
    let stderr = match stderr_task { Some(task) => match task.await { Ok(Ok(value)) => value, _ => return ImageSignatureEvidence { verified: false, key_sha256: Some(key_sha256), artifact_ref: None } }, None => (Vec::new(), false) };
    if stdout.1 || stderr.1 || !status.success() {
        tracing::warn!(status = %status, stderr = %String::from_utf8_lossy(&stderr.0), "native artifact Cosign blob verification failed");
        return ImageSignatureEvidence { verified: false, key_sha256: Some(key_sha256), artifact_ref: None };
    }
    ImageSignatureEvidence {
        verified: true,
        key_sha256: Some(key_sha256),
        artifact_ref: Some(format!("native+sha256:{digest}")),
    }
}

fn path_has_no_symlink_components(path: &Path) -> bool {
    use std::path::Component;
    if !path.is_absolute() || path.components().any(|part| matches!(part, Component::ParentDir | Component::CurDir | Component::Prefix(_))) {
        return false;
    }
    let components = path.components().collect::<Vec<_>>();
    let mut current = PathBuf::new();
    for (index, component) in components.iter().enumerate() {
        current.push(component.as_os_str());
        let metadata = match std::fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(_) => return false,
        };
        if metadata.file_type().is_symlink() { return false; }
        if index + 1 < components.len() && !metadata.is_dir() { return false; }
    }
    true
}

fn is_immutable_digest_ref(image_ref: &str) -> bool {
    if image_ref.trim() != image_ref || image_ref.is_empty() || image_ref.len() > 512
        || image_ref.chars().any(|c| c.is_control() || c.is_whitespace())
        || image_ref.contains("://") || image_ref.contains('?') || image_ref.contains('#')
        || image_ref.starts_with('<')
    {
        return false;
    }
    let Some((name, digest)) = image_ref.rsplit_once("@sha256:") else { return false; };
    !name.is_empty() && digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
}

async fn read_bounded<R>(mut reader: R) -> std::io::Result<(Vec<u8>, bool)>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    const LIMIT: usize = 1024 * 1024;
    let mut stored = Vec::with_capacity(8192);
    let mut overflow = false;
    let mut buffer = [0u8; 8192];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) => break,
            Err(error) => return Err(error),
            Ok(count) => {
                let remaining = LIMIT.saturating_sub(stored.len());
                let keep = count.min(remaining);
                stored.extend_from_slice(&buffer[..keep]);
                overflow |= keep < count;
            }
        }
    }
    Ok((stored, overflow))
}

/// Reject symlink paths and require root-owned, non-group/world-writable
/// files and parent directories on Unix. The public key and executable are
/// trust roots; accepting a user-writable cosign binary/key defeats verify.
fn trusted_rooted_file(path: &Path, executable: bool) -> bool {
    use std::path::Component;
    if !path.is_absolute()
        || path.components().any(|component| matches!(component, Component::ParentDir | Component::CurDir | Component::Prefix(_)))
    {
        return false;
    }
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => metadata,
        _ => return false,
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
            return false;
        }
        if executable && metadata.mode() & 0o111 == 0 { return false; }
        // Protect against an attacker replacing the file via a writable
        // ancestor directory even when the file itself is root-owned.
        let mut parent = path.parent();
        while let Some(directory) = parent {
            let dir_meta = match std::fs::symlink_metadata(directory) {
                Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => meta,
                _ => return false,
            };
            if dir_meta.uid() != 0 || dir_meta.mode() & 0o022 != 0 { return false; }
            parent = directory.parent();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (metadata, executable);
    }
    true
}

/// Extract only the allowlisted database facts used by Rego. The canonical
/// `app.yaml` schema is `database.type` / `database.pool.lock_timeout`;
/// legacy stored manifests using `db.engine` remain readable during rollout.
fn database_policy_facts(yaml: &serde_yaml::Value) -> (String, String) {
    let database = yaml_get(yaml, &["database"]);
    let legacy_db = yaml_get(yaml, &["db"]);
    let engine = database
        .and_then(|value| yaml_get(value, &["type"]))
        .or_else(|| database.and_then(|value| yaml_get(value, &["engine"])))
        .or_else(|| legacy_db.and_then(|value| yaml_get(value, &["engine"])))
        .and_then(yaml_scalar_string)
        .unwrap_or_default();
    let lock_timeout = database
        .and_then(|value| yaml_get(value, &["pool", "lock_timeout"]))
        .or_else(|| legacy_db.and_then(|value| yaml_get(value, &["pool", "lock_timeout"])))
        .and_then(yaml_scalar_string)
        .unwrap_or_default();
    (engine, lock_timeout)
}

fn yaml_get<'a>(value: &'a serde_yaml::Value, path: &[&str]) -> Option<&'a serde_yaml::Value> {
    let mut current = value;
    for part in path {
        current = current.get(*part)?;
    }
    Some(current)
}

fn yaml_scalar_string(value: &serde_yaml::Value) -> Option<String> {
    match value {
        serde_yaml::Value::String(value) => Some(value.clone()),
        serde_yaml::Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

fn format_policy_block(decision: &PolicyDecision) -> String {
    format!("policy DENY blocked deployment: {}", decision.reasons.join("; "))
}

async fn open_state(out: &Output) -> Result<SqliteState, Dispatch> {
    let path = crate::connect::default_db_path();
    SqliteState::open(&path).await.map_err(|error| fail(out, AppExit::Upstream, &format!("open policy database {}: {error}", path.display())))
}

async fn check_bucket(app_name: &str, env_raw: &str, bucket: &str, acl: &str, out: &Output) -> Dispatch {
    let environment = match env_raw.parse::<AppEnv>() {
        Ok(value) => value,
        Err(error) => return fail(out, AppExit::Usage, &error),
    };
    let state = match open_state(out).await { Ok(state) => state, Err(error) => return error };
    let app = match state.get_app_by_name(app_name).await {
        Ok(Some(app)) => app,
        Ok(None) => { state.pool().close().await; return fail(out, AppExit::Usage, &format!("app `{app_name}` is not registered")); }
        Err(error) => { state.pool().close().await; return fail(out, AppExit::Upstream, &format!("load app: {error}")); }
    };
    state.pool().close().await;
    let db_path = crate::connect::default_db_path();
    match authorize_bucket_change(&db_path, &app, environment, "cli:policy-check-bucket", bucket, acl, false).await {
        Ok(decision) => success(out, json!({"app": app.name, "bucket": bucket, "acl": acl, "decision": decision}), &format!("bucket policy allows {bucket}")),
        Err(error) if error.starts_with("policy DENY") => fail(out, AppExit::Refused, &error),
        Err(error) => fail(out, AppExit::Upstream, &error),
    }
}

async fn check_app(app_name: &str, env_raw: &str, out: &Output) -> Dispatch {
    let environment = match env_raw.parse::<AppEnv>() {
        Ok(value) => value,
        Err(error) => return fail(out, AppExit::Usage, &error),
    };
    let state = match open_state(out).await { Ok(state) => state, Err(error) => return error };
    let app = match state.get_app_by_name(app_name).await {
        Ok(Some(app)) => app,
        Ok(None) => { state.pool().close().await; return fail(out, AppExit::Usage, &format!("app `{app_name}` is not registered")); }
        Err(error) => { state.pool().close().await; return fail(out, AppExit::Upstream, &format!("load app: {error}")); }
    };
    let image_ref = app.image_ref.as_deref().unwrap_or("<no-image-reference>");
    let signature = if app.deploy_mode == sovereign_core::domain::DeployMode::Native {
        verify_native_signature(Path::new(image_ref)).await
    } else {
        verify_oci_signature(image_ref).await
    };
    let secrets = crate::connect::connect_secrets().await;
    let facts = collect_policy_facts(&state, &app, environment, secrets.as_deref()).await;
    let decision = match evaluate_app_snapshot(&state, &app, image_ref, environment, "cli:policy-check", &signature, &facts, false).await {
        Ok(decision) => decision,
        Err(error) => { state.pool().close().await; return fail(out, AppExit::Upstream, &error); }
    };
    state.pool().close().await;
    if out.format() == crate::output::Format::Text {
        let _ = out.text(&format!("policy {} for app {} in {}", outcome_label(&decision.decision), app.name, environment.as_str()));
        for reason in &decision.reasons { let _ = out.text(&format!("  - {reason}")); }
        let _ = out.text(&format!("evaluated {} pack(s); input sha256 {}", decision.evaluated_packs.len(), decision.input_sha256));
    } else if let Err(error) = out.success(&Envelope::ok(json!({"app":app.name,"environment":environment.as_str(),"decision":decision}))) {
        return fail(out, AppExit::Generic, &format!("write policy result: {error}"));
    }
    match decision.decision { PolicyOutcome::Deny => Dispatch::Err(AppExit::Refused), _ => Dispatch::Ok }
}

async fn install(path: &PathBuf, id: Option<&str>, out: &Output) -> Dispatch {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) => return fail(out, AppExit::Usage, &format!("read policy pack metadata: {error}")),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_POLICY_FILE_BYTES {
        return fail(out, AppExit::Usage, "policy pack must be a non-empty regular file of at most 256 KiB (symlinks are refused)");
    }
    let source = match std::fs::read_to_string(path) {
        Ok(source) => source,
        Err(error) => return fail(out, AppExit::Usage, &format!("read Rego source: {error}")),
    };
    let slug = id.map(str::to_owned).or_else(|| path.file_stem().and_then(|v| v.to_str()).map(str::to_owned)).unwrap_or_default();
    let pack = match validate_custom_pack(&slug, &source) {
        Ok(pack) => pack,
        Err(error) => return fail(out, AppExit::Usage, &format!("validate Rego pack: {error}")),
    };
    let state = match open_state(out).await { Ok(state) => state, Err(error) => return error };
    let result = state.install_custom_policy_pack(&pack.id, &pack.package, &pack.source, &pack.sha256, "cli:policy-install").await;
    state.pool().close().await;
    match result {
        Ok(()) => success(out, json!({"pack_id":pack.id,"package":pack.package,"sha256":pack.sha256}), &format!("installed policy pack {}", pack.id)),
        Err(error) => fail(out, AppExit::Upstream, &format!("install policy pack: {error}")),
    }
}

async fn list(out: &Output) -> Dispatch {
    let state = match open_state(out).await { Ok(state) => state, Err(error) => return error };
    let packs = match state.list_policy_packs().await {
        Ok(packs) => packs,
        Err(error) => { state.pool().close().await; return fail(out, AppExit::Upstream, &format!("list policy packs: {error}")); }
    };
    state.pool().close().await;
    if out.format() == crate::output::Format::Text {
        for pack in &packs { let _ = out.text(&format!("{:<46} {:<7} {:<8} v{}", pack.pack_id, if pack.enabled {"enabled"} else {"disabled"}, if pack.builtin {"builtin"} else {"custom"}, pack.version)); }
        let _ = out.text(&format!("{} policy pack(s)", packs.len()));
        Dispatch::Ok
    } else if let Err(error) = out.success(&Envelope::ok(json!({"packs":packs}))) {
        fail(out, AppExit::Generic, &format!("write policy list: {error}"))
    } else { Dispatch::Ok }
}

async fn set_enabled(pack: &str, enabled: bool, out: &Output) -> Dispatch {
    let canonical = normalise_pack_id(pack);
    let state = match open_state(out).await { Ok(state) => state, Err(error) => return error };
    let result = state.set_policy_pack_enabled(&canonical, enabled, "cli:policy-admin").await;
    state.pool().close().await;
    match result {
        Ok(()) => success(out, json!({"pack_id":canonical,"enabled":enabled}), &format!("{} policy pack {canonical}", if enabled {"enabled"} else {"disabled"})),
        Err(error) => fail(out, AppExit::Usage, &format!("change policy state: {error}")),
    }
}

fn normalise_pack_id(id: &str) -> String {
    if let Some(rest) = id.strip_prefix("migrations/") {
        format!("migrations.{}", rest.replace('/', "."))
    } else {
        id.to_owned()
    }
}

fn templates(out: &Output) -> Dispatch {
    let rows = migration_templates().into_iter().map(|(id, description)| json!({"id":id,"description":description,"docs":"/docs/policy/migration-safety/"})).collect::<Vec<_>>();
    if out.format() == crate::output::Format::Text {
        for row in &rows { let _ = out.text(&format!("{} — {}", row["id"].as_str().unwrap_or(""), row["description"].as_str().unwrap_or(""))); }
        Dispatch::Ok
    } else if let Err(error) = out.success(&Envelope::ok(json!({"templates":rows}))) {
        fail(out, AppExit::Generic, &format!("write policy templates: {error}"))
    } else { Dispatch::Ok }
}

fn outcome_label(outcome: &PolicyOutcome) -> &'static str {
    match outcome { PolicyOutcome::Allow => "ALLOW", PolicyOutcome::Deny => "DENY", PolicyOutcome::Warn => "WARN" }
}

fn success(out: &Output, data: Value, message: &str) -> Dispatch {
    if out.format() == crate::output::Format::Text { let _ = out.ok(message); Dispatch::Ok }
    else if let Err(error) = out.success(&Envelope::ok(data)) { fail(out, AppExit::Generic, &format!("write output: {error}")) }
    else { Dispatch::Ok }
}

fn fail(out: &Output, code: AppExit, message: &str) -> Dispatch {
    let envelope = Envelope::err(code, Value::Null, message);
    let _ = out.error(&envelope);
    Dispatch::Err(code)
}


#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn postgres_policy_table_row_probe_reads_fresh_catalog_stats_when_configured() {
        let Ok(database_url) = std::env::var("SOVEREIGN_POLICY_TEST_DATABASE_URL") else {
            // Local developer runs without a PostgreSQL service keep this test
            // inert; the dedicated CI service job always sets the URL.
            return;
        };
        let pool = sqlx::postgres::PgPoolOptions::new().max_connections(1)
            .connect(&database_url).await.unwrap();
        let table = format!("p23_policy_probe_{}", uuid::Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE TABLE {table} (id bigint NOT NULL)"))
            .execute(&pool).await.unwrap();
        sqlx::query(&format!("INSERT INTO {table} SELECT generate_series(1, 12)"))
            .execute(&pool).await.unwrap();
        sqlx::query(&format!("ANALYZE {table}"))
            .execute(&pool).await.unwrap();
        pool.close().await;

        let counts = postgres_table_rows(&database_url, &BTreeSet::from([table.clone()])).await.unwrap();
        assert!(counts.get(&table).is_some_and(|rows| *rows >= 12), "fresh pg_stat_user_tables evidence missing: {counts:?}");

        let cleanup = sqlx::postgres::PgPoolOptions::new().max_connections(1)
            .connect(&database_url).await.unwrap();
        sqlx::query(&format!("DROP TABLE IF EXISTS {table}"))
            .execute(&cleanup).await.unwrap();
        cleanup.close().await;
    }

    #[test]
    fn postgres_row_lookup_rejects_ambiguous_unqualified_table_names() {
        let requested = BTreeSet::from(["orders".to_string(), "sales.orders".to_string()]);
        let mut qualified = BTreeMap::new();
        let mut unqualified = BTreeMap::new();
        record_postgres_table_count(&mut qualified, &mut unqualified, &requested, "sales", "orders", 120);
        record_postgres_table_count(&mut qualified, &mut unqualified, &requested, "archive", "orders", 9000);
        for (name, rows) in unqualified { if let Some(rows) = rows { qualified.insert(name, rows); } }
        assert_eq!(qualified.get("sales.orders"), Some(&120));
        assert!(!qualified.contains_key("orders"));
    }

    #[test]
    fn postgres_row_lookup_accepts_unique_unqualified_table_names() {
        let requested = BTreeSet::from(["orders".to_string()]);
        let mut qualified = BTreeMap::new();
        let mut unqualified = BTreeMap::new();
        record_postgres_table_count(&mut qualified, &mut unqualified, &requested, "sales", "orders", 120);
        for (name, rows) in unqualified { if let Some(rows) = rows { qualified.insert(name, rows); } }
        assert_eq!(qualified.get("orders"), Some(&120));
    }

    #[cfg(unix)]
    #[test]
    fn native_artifact_path_rejects_symlinked_components() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let artifact = real.join("app.sov");
        std::fs::write(&artifact, b"fixture").unwrap();
        assert!(path_has_no_symlink_components(&artifact));
        let linked = dir.path().join("linked");
        symlink(&real, &linked).unwrap();
        assert!(!path_has_no_symlink_components(&linked.join("app.sov")));
    }

    #[test]
    fn rejects_mutable_tags_for_signature_verification() {
        assert!(!is_immutable_digest_ref("ghcr.io/acme/api:v1"));
        assert!(!is_immutable_digest_ref("ghcr.io/acme/api:latest"));
        assert!(!is_immutable_digest_ref("ghcr.io/acme/api@sha256:abc"));
        assert!(is_immutable_digest_ref(&format!("ghcr.io/acme/api@sha256:{}", "a".repeat(64))));
    }

    #[test]
    fn migration_template_slash_alias_is_canonicalized() {
        assert_eq!(normalise_pack_id("migrations/lock_timeout_required"), "migrations.lock_timeout_required");
        assert_eq!(normalise_pack_id("baseline"), "baseline");
    }

    #[test]
    fn policy_database_facts_follow_canonical_app_yaml_schema() {
        let yaml: serde_yaml::Value = serde_yaml::from_str(
            "database:\n  type: postgres\n  pool:\n    lock_timeout: 5s\n",
        ).unwrap();
        assert_eq!(database_policy_facts(&yaml), ("postgres".into(), "5s".into()));
    }

    #[test]
    fn policy_database_facts_keep_legacy_manifest_compatibility() {
        let yaml: serde_yaml::Value = serde_yaml::from_str(
            "db:\n  engine: postgres\n  pool:\n    lock_timeout: 3s\n",
        ).unwrap();
        assert_eq!(database_policy_facts(&yaml), ("postgres".into(), "3s".into()));
    }
}

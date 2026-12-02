//! `sovereign server` - V1.0 multi-server fleet management.
//!
//! The V0 control plane runs on a single box. V1.0 lets the
//! operator register other boxes (bare, AWS, Hetzner, etc.)
//! and route deploys to them. This module owns the CLI surface
//! (`sovereign server add`, `list`, `remove`, `status`, `logs`).

use std::sync::Arc;

use serde::Serialize;
use sovereign_core::ports::{SecretsPort, StoragePort};
use sovereign_storage_sqlite::SqliteState;
use tracing::instrument;

use crate::cli::{CloudCmd, ServerCmd};
use crate::commands::Dispatch;
use crate::connect;
use crate::exit::AppExit;
use crate::output::{Envelope, Output};

#[derive(Serialize)]
struct ServerListEntry {
    hostname: String,
    role: String,
    status: String,
    api_url: String,
    last_seen_unix: i64,
    cloud_provider: Option<String>,
    cloud_region: Option<String>,
    ssh_key_id: Option<String>,
}

#[instrument(skip(out))]
pub async fn run(cmd: &ServerCmd, out: &Output) -> Dispatch {
    let db_path = connect::default_db_path();
    let storage = match SqliteState::open(&db_path).await {
        Ok(s) => Arc::new(s) as Arc<dyn StoragePort>,
        Err(e) => {
            return err(
                out,
                AppExit::Upstream,
                &format!("cannot open {}: {e}", db_path.display()),
            );
        }
    };
    match cmd {
        ServerCmd::List => list(&storage, out).await,
        ServerCmd::Status { hostname } => status(&storage, hostname, out).await,
        ServerCmd::Drain { hostname } => drain(&storage, hostname, out).await,
        ServerCmd::Undrain { hostname } => undrain(&storage, hostname, out).await,
        ServerCmd::Remove { hostname, destroy } => remove(&storage, hostname, *destroy, out).await,
        ServerCmd::Add { spec, wait } => add(&storage, spec, *wait, out).await,
        ServerCmd::Inspect { hostname, app_id, deployment_id } => {
            remote_inspect(&storage, hostname, *app_id, *deployment_id, out).await
        }
        ServerCmd::Logs { hostname, app_id, deployment_id, lines } => {
            logs(&storage, hostname, *app_id, *deployment_id, *lines, out).await
        }
        ServerCmd::Stop { hostname, app_id, deployment_id, timeout_seconds } => {
            remote_stop(&storage, hostname, *app_id, *deployment_id, *timeout_seconds, out).await
        }
        ServerCmd::Versions => versions(&storage, out).await,
    }
}

async fn build_cloud_registry(
    storage: &dyn StoragePort,
    secrets: Option<Arc<dyn SecretsPort>>,
) -> Result<sovereign_cloud::ProviderRegistry, String> {
    let resolver: Option<sovereign_cloud::CredentialResolver> = if let Some(secret_port) = secrets {
        match sovereign_core::use_cases::cloud::get_credential_token(
            storage, secret_port.as_ref(), "hetzner", "",
        ).await {
            Ok(Some(token)) => Some(Arc::new(move |provider: &str| {
                if provider == "hetzner" { Some(token.clone()) } else { None }
            })),
            Ok(None) => None,
            Err(error) => return Err(format!(
                "cannot decrypt saved cloud credential; refusing provider operation: {error}"
            )),
        }
    } else {
        None
    };
    Ok(sovereign_cloud::ProviderRegistry::with_resolver(resolver))
}

async fn list(storage: &Arc<dyn StoragePort>, out: &Output) -> Dispatch {
    let servers = match storage.list_servers().await {
        Ok(s) => s,
        Err(e) => return err(out, AppExit::Generic, &format!("list failed: {e}")),
    };
    let entries: Vec<ServerListEntry> = servers
        .into_iter()
        .map(|s| ServerListEntry {
            hostname: s.hostname,
            role: s.role.to_string(),
            status: s.status.to_string(),
            api_url: s.api_url,
            last_seen_unix: s.last_seen.as_secs(),
            cloud_provider: s.cloud_provider,
            cloud_region: s.cloud_region,
            ssh_key_id: s.ssh_key_id,
        })
        .collect();
    let env = Envelope::ok(entries);
    let _ = out.success(&env);
    Dispatch::Ok
}

async fn status(storage: &Arc<dyn StoragePort>, hostname: &str, out: &Output) -> Dispatch {
    let servers = match storage.list_servers().await {
        Ok(s) => s,
        Err(e) => return err(out, AppExit::Generic, &format!("list failed: {e}")),
    };
    let Some(s) = servers.into_iter().find(|s| s.hostname == hostname) else {
        return err(
            out,
            AppExit::Generic,
            &format!("no such server: {hostname}"),
        );
    };
    let env = Envelope::ok(ServerListEntry {
        hostname: s.hostname,
        role: s.role.to_string(),
        status: s.status.to_string(),
        api_url: s.api_url,
        last_seen_unix: s.last_seen.as_secs(),
        cloud_provider: s.cloud_provider,
        cloud_region: s.cloud_region,
        ssh_key_id: s.ssh_key_id,
    });
    let _ = out.success(&env);
    Dispatch::Ok
}

async fn drain(storage: &Arc<dyn StoragePort>, hostname: &str, out: &Output) -> Dispatch {
    let servers = match storage.list_servers().await {
        Ok(s) => s,
        Err(e) => return err(out, AppExit::Generic, &format!("list failed: {e}")),
    };
    let Some(s) = servers.into_iter().find(|s| s.hostname == hostname) else {
        return err(out, AppExit::Generic, &format!("no such server: {hostname}"));
    };
    if let Err(e) = sovereign_core::use_cases::server::drain_server(storage.as_ref(), s.id, "cli").await {
        return err(out, AppExit::Generic, &format!("drain failed: {e}"));
    }
    if let Err(message) = expire_queued_commands(s.id).await {
        return err(
            out,
            AppExit::Upstream,
            &format!("server is draining, but queued command expiry failed: {message}; keep it draining and retry before undrain"),
        );
    }
    let _ = out.ok(&format!("server {hostname} is draining; queued commands were expired and dispatched commands may still acknowledge"));
    Dispatch::Ok
}

async fn undrain(storage: &Arc<dyn StoragePort>, hostname: &str, out: &Output) -> Dispatch {
    let servers = match storage.list_servers().await {
        Ok(s) => s,
        Err(e) => return err(out, AppExit::Generic, &format!("list failed: {e}")),
    };
    let Some(s) = servers.into_iter().find(|s| s.hostname == hostname) else {
        return err(out, AppExit::Generic, &format!("no such server: {hostname}"));
    };
    if let Err(message) = expire_queued_commands(s.id).await {
        return err(out, AppExit::Upstream, &format!("undrain refused because queued-command expiry could not be verified: {message}"));
    }
    if let Err(e) = sovereign_core::use_cases::server::undrain_server(storage.as_ref(), s.id, "cli").await {
        return err(out, AppExit::Generic, &format!("undrain failed: {e}"));
    }
    let _ = out.ok(&format!("server {hostname} is healthy in the control plane; clear the local agent drain latch with `sovereign agent undrain` and restart the agent service to resume polling"));
    Dispatch::Ok
}

async fn remove(storage: &Arc<dyn StoragePort>, hostname: &str, destroy: bool, out: &Output) -> Dispatch {
    let servers = match storage.list_servers().await {
        Ok(s) => s,
        Err(e) => return err(out, AppExit::Generic, &format!("list failed: {e}")),
    };
    let Some(s) = servers.into_iter().find(|s| s.hostname == hostname) else {
        return err(
            out,
            AppExit::Generic,
            &format!("no such server: {hostname}"),
        );
    };

    if !matches!(s.status, sovereign_core::domain::ServerStatus::Drained | sovereign_core::domain::ServerStatus::Unreachable) {
        return err(
            out,
            AppExit::Usage,
            "server must be drained or unreachable before removal; drain it and allow in-flight commands to settle first",
        );
    }

    // Resolve and validate the cloud provider before changing any local state.
    // A vault-backed credential must be decrypted successfully before teardown
    // begins; silently falling back to an unauthenticated provider is unsafe.
    let provider_to_destroy = if destroy {
        let cp = match &s.cloud_provider {
            Some(p) => p,
            None => {
                return err(
                    out,
                    AppExit::Usage,
                    &format!("cannot destroy server `{hostname}`: no cloud provider associated with server"),
                );
            }
        };
        let secrets = if cp == "hetzner" {
            connect::connect_secrets().await
        } else {
            None
        };
        let registry = match build_cloud_registry(storage.as_ref(), secrets).await {
            Ok(registry) => registry,
            Err(message) => return err(out, AppExit::Unavailable, &message),
        };
        let provider = match registry.for_shorthand(cp) {
            Some(p) => p,
            None => {
                return err(
                    out,
                    AppExit::Usage,
                    &format!("unknown cloud provider `{cp}` for server `{hostname}`"),
                );
            }
        };
        if !provider.capabilities().destroy {
            return err(
                out,
                AppExit::Unavailable,
                &format!("provider `{cp}` does not support destroying VMs"),
            );
        }
        if s.cloud_instance_id.as_deref().is_none_or(str::is_empty) {
            return err(
                out,
                AppExit::Usage,
                &format!("cannot destroy server `{hostname}`: cloud instance ID is missing"),
            );
        }
        Some(provider)
    } else {
        None
    };

    // Expire only commands that have never been dispatched. A dispatched
    // command may have produced an external effect and must be acknowledged
    // or explicitly settled before we revoke the worker's credential.
    if let Err(message) = expire_queued_commands(s.id).await {
        return err(out, AppExit::Upstream, &format!("queued command expiry failed; refusing removal: {message}"));
    }
    match has_dispatched_commands(s.id).await {
        Ok(true) => return err(out, AppExit::Unavailable, "server has dispatched commands that have not settled; keep credentials active and wait for acknowledgements or resolve the commands before removal"),
        Ok(false) => {}
        Err(message) => return err(out, AppExit::Upstream, &format!("cannot verify in-flight command settlement; refusing removal: {message}")),
    }

    // Destroy the paid external resource before revoking credentials. If the
    // provider call fails or has an ambiguous outcome, retain credentials and
    // the local row so the operator can inspect and retry safely.
    if let Some(provider) = provider_to_destroy {
        let vm_id = s.cloud_instance_id.as_deref().expect("validated above");
        if let Err(e) = provider.destroy_vm(vm_id).await {
            return err(out, AppExit::Upstream, &format!("destroy VM failed; credentials remain active for reconciliation: {e}"));
        }
    }

    if let Err(e) = storage.revoke_credentials(s.id, None).await {
        return err(out, AppExit::Generic, &format!("credential revocation failed after VM destruction: {e}"));
    }

    if let Err(e) = sovereign_core::use_cases::server::remove_server(storage.as_ref(), s.id, "cli").await {
        return err(out, AppExit::Generic, &format!("remove failed: {e}"));
    }
    let _ = out.ok(&format!("removed {hostname}"));
    Dispatch::Ok
}

fn is_cloud_slug(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 63
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.iter().all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
}

async fn add(storage: &Arc<dyn StoragePort>, spec: &str, wait: bool, out: &Output) -> Dispatch {
    use sovereign_core::domain::{ServerId, ServerRole};
    use sovereign_core::ports::JobPort;
    use sovereign_core::use_cases::server::{register_server, RegisterServerInput};

    // Parse the spec. Supported forms:
    //   * bare:root@1.2.3.4
    //   * aws:region/size (V0 stub)
    //   * hetzner:region/size
    //   * agent://host (enrollment credentials are transferred separately)
    let (shorthand, rest) = match spec.split_once(':') {
        Some(x) => x,
        None => {
            return err(
                out,
                AppExit::Usage,
                &format!("spec `{spec}` is not a recognized shorthand (use `bare:`, `aws:`, `hetzner:`, `agent://`)"),
            );
        }
    };

    if shorthand == "bare" || shorthand == "agent" {
        let (hostname, role, cloud_provider) = if shorthand == "bare" {
            let host = rest.trim_start_matches("root@").to_string();
            (host, ServerRole::Agent, Some("bare".to_string()))
        } else {
            let inner = rest.trim_start_matches("//").trim_start_matches('/');
            if inner.contains('@') {
                return err(
                    out,
                    AppExit::Usage,
                    "agent enrollment secrets must not appear in argv or shell history; use `agent://hostname` and transfer the one-time token separately",
                );
            }
            (inner.to_string(), ServerRole::Agent, None)
        };

        let input = RegisterServerInput {
            id: None,
            hostname,
            role,
            cloud_provider,
            cloud_region: None,
            cloud_instance_id: None,
            ssh_key_id: None,
            actor: "cli".to_string(),
        };

        match register_server(storage.as_ref(), input).await {
            Ok(s) => {
                let (enroll_token, cred) = match sovereign_core::use_cases::server::issue_enroll_credential(
                    storage.as_ref(),
                    s.id,
                    3600,
                )
                .await
                {
                    Ok(c) => c,
                    Err(e) => return err(out, AppExit::Generic, &format!("token issue failed: {e}")),
                };

                let enroll_url = format!("{}/api/v1/agent/enroll", s.api_url);
                let env = Envelope::ok(serde_json::json!({
                    "hostname": s.hostname,
                    "server_id": s.id.to_string(),
                    "enroll_url": enroll_url,
                    "enroll_token": enroll_token,
                    "expires_at": cred.expires_at.map(|t| t.as_secs()),
                    "status": s.status.to_string(),
                }));
                let _ = out.success(&env);
                Dispatch::Ok
            }
            Err(e) => err(out, AppExit::Generic, &format!("add failed: {e}")),
        }
    } else {
        // Cloud provider path: e.g. hetzner:fsn1/cx22/web1
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.len() != 3 {
            return err(
                out,
                AppExit::Usage,
                "cloud server syntax must be <provider>:<region>/<size>/<label>, for example `hetzner:fsn1/cx22/web1`",
            );
        }
        let (region, size, label) = (parts[0], parts[1], parts[2]);
        if !is_cloud_slug(region) || !is_cloud_slug(size) || !is_cloud_slug(label) {
            return err(
                out,
                AppExit::Usage,
                "cloud region, size and label must be 1–63 ASCII letters/digits with internal hyphens only",
            );
        }
        let region = region.to_string();
        let size = size.to_string();
        let label = label.to_string();

        let registry = sovereign_cloud::ProviderRegistry::with_defaults();
        let provider = match registry.for_shorthand(shorthand) {
            Some(p) => p,
            None => {
                return err(
                    out,
                    AppExit::Usage,
                    &format!("unknown cloud shorthand `{shorthand}`"),
                );
            }
        };

        if !provider.is_implemented() {
            return err(
                out,
                AppExit::Unavailable,
                &format!("{} is not implemented in this build", provider.display_name()),
            );
        }

        let db_path = connect::default_db_path();
        let jobs = match SqliteState::open(&db_path).await {
            Ok(s) => s,
            Err(e) => return err(out, AppExit::Upstream, &format!("cannot open jobs db: {e}")),
        };

        let server_id = ServerId::generate();
        let new_job = sovereign_core::domain::NewJob {
            kind: sovereign_core::domain::job_kind::SERVER_PROVISION.to_string(),
            target_scope: Some(format!("{shorthand}:{region}/{size}/{label}")),
            target_server: Some(server_id),
            idempotency_key: Some(format!("server-provision-{}", server_id)),
            max_attempts: 3,
            not_before: None,
            deadline: None,
            params: Some(serde_json::json!({
                "server_id": server_id.to_string(),
                "provider": shorthand,
                "region": region,
                "size": size,
                "label": label,
            })),
            requires_approval: false,
            audit_correlation_id: None,
            created_by: "cli".to_string(),
        };

        let job = match jobs.submit_job(new_job).await {
            Ok(j) => j,
            Err(e) => return err(out, AppExit::Generic, &format!("job submission failed: {e}")),
        };

        if wait {
            crate::commands_job::wait(&jobs, job.id, 300, out).await
        } else {
            let env = Envelope::ok(serde_json::json!({
                "job_id": job.id.to_string(),
                "server_id": server_id.to_string(),
                "state": job.state.to_string(),
            }));
            let _ = out.success(&env);
            Dispatch::Ok
        }
    }
}

async fn expire_queued_commands(server_id: sovereign_core::domain::ServerId) -> Result<u64, String> {
    use sovereign_core::ports::jobs::JobPort;
    let db_path = connect::default_db_path();
    let state = SqliteState::open(&db_path)
        .await
        .map_err(|e| format!("cannot open command database {}: {e}", db_path.display()))?;
    state
        .expire_commands(server_id)
        .await
        .map_err(|e| format!("cannot expire queued commands: {e}"))
}

async fn has_dispatched_commands(server_id: sovereign_core::domain::ServerId) -> Result<bool, String> {
    use sovereign_core::ports::jobs::JobPort;
    let db_path = connect::default_db_path();
    let state = SqliteState::open(&db_path)
        .await
        .map_err(|e| format!("cannot open command database {}: {e}", db_path.display()))?;
    state
        .has_dispatched_commands(server_id)
        .await
        .map_err(|e| format!("cannot inspect in-flight commands: {e}"))
}

async fn remote_inspect(
    storage: &Arc<dyn StoragePort>,
    hostname: &str,
    app_id: uuid::Uuid,
    deployment_id: uuid::Uuid,
    out: &Output,
) -> Dispatch {
    submit_remote_operation(
        storage,
        hostname,
        sovereign_core::domain::job_kind::APP_DESCRIBE,
        app_id,
        deployment_id,
        serde_json::json!({}),
        out,
    ).await
}

async fn logs(
    _storage: &Arc<dyn StoragePort>,
    _hostname: &str,
    _app_id: uuid::Uuid,
    _deployment_id: uuid::Uuid,
    _lines: u32,
    out: &Output,
) -> Dispatch {
    err(
        out,
        AppExit::Unavailable,
        "remote logs are temporarily disabled: legacy log.fetch stores worker output in the central job ledger before secret redaction; use local `sovereign logs` until the redacted logs.tail command is implemented",
    )
}

async fn remote_stop(
    storage: &Arc<dyn StoragePort>,
    hostname: &str,
    app_id: uuid::Uuid,
    deployment_id: uuid::Uuid,
    timeout_seconds: u64,
    out: &Output,
) -> Dispatch {
    if !(1..=300).contains(&timeout_seconds) {
        return err(out, AppExit::Usage, "--timeout-seconds must be between 1 and 300");
    }
    submit_remote_operation(
        storage,
        hostname,
        sovereign_core::domain::job_kind::APP_STOP,
        app_id,
        deployment_id,
        serde_json::json!({ "timeout_seconds": timeout_seconds }),
        out,
    ).await
}

/// Read-only inspection and log collection are useful for failed/starting
/// deployments too. A stop remains restricted to a healthy deployment because
/// the control plane must not infer authority to destroy an arbitrary failed
/// or partially-created runtime object from a deployment row alone.
fn remote_operation_allows_status(
    kind: &str,
    status: sovereign_core::domain::DeploymentStatus,
) -> bool {
    use sovereign_core::domain::DeploymentStatus as S;
    match kind {
        sovereign_core::domain::job_kind::APP_DESCRIBE => {
            matches!(status, S::Starting | S::Healthy | S::Failed)
        }
        sovereign_core::domain::job_kind::APP_STOP => status == S::Healthy,
        _ => false,
    }
}

/// Persist a remote operation as an ordinary durable job. The worker command
/// is created only by the registered job handler after the engine acquires a
/// lease and fencing token. The deployment's originating job is checked before
/// submission so a caller cannot redirect an arbitrary UUID to another host.
async fn submit_remote_operation(
    storage: &Arc<dyn StoragePort>,
    hostname: &str,
    kind: &'static str,
    app_id: uuid::Uuid,
    deployment_id: uuid::Uuid,
    extra: serde_json::Value,
    out: &Output,
) -> Dispatch {
    use sovereign_core::domain::{AppId, DeploymentId, ServerRole, ServerStatus, NewJob, Timestamp};
    use sovereign_core::ports::JobPort;

    let servers = match storage.list_servers().await {
        Ok(value) => value,
        Err(e) => return err(out, AppExit::Upstream, &format!("cannot list fleet: {e}")),
    };
    let Some(server) = servers.into_iter().find(|server| server.hostname == hostname) else {
        return err(out, AppExit::Usage, &format!("no such server: {hostname}"));
    };
    if !matches!(server.role, ServerRole::Agent | ServerRole::Canary) {
        return err(out, AppExit::Usage, "remote workload operations require an agent or canary host");
    }
    if server.status != ServerStatus::Healthy {
        return err(out, AppExit::Unavailable, &format!("remote operation refused: server is {}", server.status));
    }

    let deployment = match storage.get_deployment(DeploymentId(deployment_id)).await {
        Ok(Some(value)) => value,
        Ok(None) => return err(out, AppExit::Usage, "deployment does not exist"),
        Err(e) => return err(out, AppExit::Upstream, &format!("cannot inspect deployment ownership: {e}")),
    };
    if deployment.app_id != AppId(app_id) {
        return err(out, AppExit::Usage, "deployment does not belong to the requested app");
    }
    if !remote_operation_allows_status(kind, deployment.status) {
        return err(
            out,
            AppExit::Unavailable,
            &format!("remote operation {kind} is not permitted for deployment state {}", deployment.status),
        );
    }
    let Some(origin_job_id) = deployment.job_id else {
        return err(out, AppExit::Unavailable, "deployment has no originating job; remote host ownership cannot be proven");
    };

    let db_path = connect::default_db_path();
    let jobs = match SqliteState::open(&db_path).await {
        Ok(value) => value,
        Err(e) => return err(out, AppExit::Upstream, &format!("cannot open job database: {e}")),
    };
    let origin_job = match jobs.get_job(origin_job_id).await {
        Ok(Some(value)) => value,
        Ok(None) => return err(out, AppExit::Unavailable, "deployment's originating job is missing; host ownership cannot be proven"),
        Err(e) => return err(out, AppExit::Upstream, &format!("cannot verify deployment host ownership: {e}")),
    };
    if origin_job.target_server != Some(server.id) {
        return err(out, AppExit::Usage, "deployment was not created on the requested server; refusing cross-host operation");
    }

    let mut params = serde_json::json!({
        "app_id": app_id,
        "deployment_id": deployment_id,
    });
    let Some(target) = params.as_object_mut() else {
        return err(out, AppExit::Generic, "internal parameter construction failed");
    };
    let Some(additional) = extra.as_object() else {
        return err(out, AppExit::Generic, "internal remote-operation parameters are invalid");
    };
    for (key, value) in additional {
        target.insert(key.clone(), value.clone());
    }

    let scope = format!("app:{app_id}");
    // A remote stop may legitimately consume its full requested timeout.
    // The worker handler adds 30 seconds for transport/ack settlement; the
    // durable job and CLI observer each receive an additional 30-second margin.
    let command_wait_secs = if kind == sovereign_core::domain::job_kind::APP_STOP {
        let Some(stop_timeout) = extra
            .get("timeout_seconds")
            .and_then(serde_json::Value::as_u64)
            .filter(|seconds| (1..=300).contains(seconds))
        else {
            return err(out, AppExit::Usage, "invalid remote stop timeout");
        };
        stop_timeout.saturating_add(30)
    } else {
        45
    };
    let cli_wait_secs = command_wait_secs.saturating_add(30);
    let job_deadline_secs = cli_wait_secs.saturating_add(30);
    let new_job = NewJob::new(kind, "user:cli")
        .target_server(server.id)
        .scoped(scope)
        .attempts(1)
        .deadline(Timestamp::now() + Timestamp(job_deadline_secs as i64))
        .params(params);
    let job = match jobs.submit_job(new_job).await {
        Ok(value) => value,
        Err(e) => return err(out, AppExit::Upstream, &format!("could not persist remote operation: {e}")),
    };

    crate::commands_job::wait(&jobs, job.id, cli_wait_secs as u32, out).await
}

fn err(out: &Output, code: AppExit, msg: &str) -> Dispatch {
    let _ = out.err(msg);
    Dispatch::Err(code)
}

#[derive(Serialize)]
struct VmListEntry {
    id: String,
    label: Option<String>,
    region: String,
    size: String,
    public_ip: Option<String>,
    state: String,
}

#[instrument(skip(out))]
pub async fn run_cloud(cmd: &CloudCmd, out: &Output) -> Dispatch {
    if let CloudCmd::Auth {
        cmd: crate::cli::CloudAuthCmd::Set { token: Some(_), .. },
    } = cmd
    {
        return err(
            out,
            AppExit::Usage,
            "tokens cannot be passed on argv; pipe via stdin or use --token-file",
        );
    }

    let db_path = connect::default_db_path();
    let storage_res = SqliteState::open(&db_path).await;
    let needs_provider_access = matches!(cmd,
        CloudCmd::Ls { .. } | CloudCmd::Destroy { .. }
    );
    let secrets_opt = if needs_provider_access || std::env::var("SOVEREIGN_PASSPHRASE").is_ok() {
        connect::connect_secrets().await
    } else {
        None
    };

    let registry = if needs_provider_access {
        match &storage_res {
            Ok(storage) => match build_cloud_registry(storage, secrets_opt.clone()).await {
                Ok(registry) => registry,
                Err(message) => return err(out, AppExit::Unavailable, &message),
            },
            Err(_) => sovereign_cloud::ProviderRegistry::with_defaults(),
        }
    } else {
        sovereign_cloud::ProviderRegistry::with_defaults()
    };

    match cmd {
        CloudCmd::Auth { cmd } => match cmd {
            crate::cli::CloudAuthCmd::Set { provider, account, token_file, token } => {
                if token.is_some() {
                    return err(
                        out,
                        AppExit::Usage,
                        "tokens cannot be passed on argv; pipe via stdin or use --token-file",
                    );
                }
                let raw_token = zeroize::Zeroizing::new(if let Some(path) = token_file {
                    match std::fs::read_to_string(path) {
                        Ok(t) => t,
                        Err(e) => return err(out, AppExit::Usage, &format!("cannot read token file {}: {e}", path.display())),
                    }
                } else {
                    let mut buf = String::new();
                    if let Err(e) = std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf) {
                        return err(out, AppExit::Usage, &format!("cannot read token from stdin: {e}"));
                    }
                    buf
                });
                let raw_token = raw_token.trim();
                if raw_token.is_empty() {
                    return err(out, AppExit::Usage, "cloud credential token cannot be empty; pipe via stdin or use --token-file");
                }

                let storage = match storage_res {
                    Ok(s) => s,
                    Err(e) => return err(out, AppExit::Upstream, &format!("cannot open database: {e}")),
                };
                let secrets = match secrets_opt {
                    Some(s) => s,
                    None => match connect::connect_secrets().await {
                        Some(s) => s,
                        None => return err(out, AppExit::Generic, "secrets vault is uninitialized; initialize secrets before storing cloud credentials"),
                    },
                };

                match sovereign_core::use_cases::cloud::set_credential(&storage, secrets.as_ref(), provider, account, raw_token, "cli").await {
                    Ok(cred) => {
                        let env = Envelope::ok(serde_json::json!({
                            "provider": cred.provider,
                            "account": cred.account,
                            "fingerprint": cred.fingerprint,
                            "rotated": cred.rotated_at.is_some(),
                        }));
                        let _ = out.success(&env);
                        Dispatch::Ok
                    }
                    Err(e) => err(out, AppExit::Generic, &format!("auth set failed: {e}")),
                }
            }
            crate::cli::CloudAuthCmd::Show { provider, account } => {
                let storage = match storage_res {
                    Ok(s) => s,
                    Err(e) => return err(out, AppExit::Upstream, &format!("cannot open database: {e}")),
                };
                match sovereign_core::use_cases::cloud::show_credential(&storage, provider, account).await {
                    Ok(Some(cred)) => {
                        let env = Envelope::ok(serde_json::json!({
                            "provider": cred.provider,
                            "account": cred.account,
                            "fingerprint": cred.fingerprint,
                            "created_at": cred.created_at.as_secs(),
                            "rotated_at": cred.rotated_at.map(|t| t.as_secs()),
                            "created_by": cred.created_by,
                        }));
                        let _ = out.success(&env);
                        Dispatch::Ok
                    }
                    Ok(None) => err(out, AppExit::Generic, &format!("no credential found for {provider}")),
                    Err(e) => err(out, AppExit::Generic, &format!("auth show failed: {e}")),
                }
            }
            crate::cli::CloudAuthCmd::Clear { provider, account } => {
                let storage = match storage_res {
                    Ok(s) => s,
                    Err(e) => return err(out, AppExit::Upstream, &format!("cannot open database: {e}")),
                };
                match sovereign_core::use_cases::cloud::clear_credential(&storage, provider, account, "cli").await {
                    Ok(true) => {
                        let _ = out.ok(&format!("cleared credential for {provider}"));
                        Dispatch::Ok
                    }
                    Ok(false) => {
                        let _ = out.ok(&format!("no credential existed for {provider}"));
                        Dispatch::Ok
                    }
                    Err(e) => err(out, AppExit::Generic, &format!("auth clear failed: {e}")),
                }
            }
        },
        CloudCmd::Providers => {
            let storage = match storage_res {
                Ok(value) => Some(value),
                Err(error) => return err(out, AppExit::Upstream, &format!("cannot inspect cloud credential metadata: {error}")),
            };
            let mut entries = Vec::new();
            for s in registry.shorthands() {
                if let Some(p) = registry.for_shorthand(s) {
                    let has_vault_credential = if let Some(ref st) = storage {
                        match st.get_cloud_credential(s, "").await {
                            Ok(value) => value.is_some(),
                            Err(error) => return err(out, AppExit::Upstream, &format!("cannot inspect {s} credential metadata: {error}")),
                        }
                    } else {
                        false
                    };
                    let source = if has_vault_credential {
                        "vault"
                    } else if s == "hetzner" && std::env::var("HCLOUD_TOKEN").is_ok_and(|v| !v.trim().is_empty()) {
                        "environment"
                    } else {
                        "none"
                    };
                    entries.push(serde_json::json!({
                        "shorthand": s,
                        "display_name": p.display_name(),
                        "implemented": p.is_implemented(),
                        "capabilities": p.capabilities(),
                        "credential_source": source,
                    }));
                }
            }
            let env = Envelope::ok(entries);
            let _ = out.success(&env);
            Dispatch::Ok
        }
        CloudCmd::Ls { provider: provider_name } => {
            let provider = match registry.for_shorthand(provider_name) {
                Some(p) => p,
                None => return err(out, AppExit::Usage, &format!("no provider registered for `{provider_name}`")),
            };
            if !provider.capabilities().list {
                let message = if !provider.is_implemented() {
                    format!("{} is not implemented in this build", provider.display_name())
                } else {
                    format!("provider `{provider_name}` does not support VM listing")
                };
                return err(out, AppExit::Unavailable, &message);
            }
            match provider.list_vms(None).await {
                Ok(vms) => {
                    let entries: Vec<VmListEntry> = vms.into_iter().map(|v| VmListEntry {
                        id: v.id,
                        label: v.label,
                        region: v.region,
                        size: v.size,
                        public_ip: v.public_ip,
                        state: v.state.to_string(),
                    }).collect();
                    let env = Envelope::ok(entries);
                    let _ = out.success(&env);
                    Dispatch::Ok
                }
                Err(e) => {
                    let msg = e.to_string();
                    if msg.contains("unavailable") {
                        err(out, AppExit::Unavailable, &msg)
                    } else {
                        err(out, AppExit::Upstream, &format!("list_vms failed: {e}"))
                    }
                }
            }
        }
        CloudCmd::Pricing { provider: provider_name, region, size } => {
            let provider = match registry.for_shorthand(provider_name) {
                Some(p) => p,
                None => return err(out, AppExit::Usage, &format!("no provider registered for `{provider_name}`")),
            };
            if !provider.capabilities().pricing {
                let message = if !provider.is_implemented() {
                    format!("{} is not implemented in this build", provider.display_name())
                } else {
                    format!("provider `{provider_name}` does not support pricing")
                };
                return err(out, AppExit::Unavailable, &message);
            }
            match provider.pricing(region, size).await {
                Ok(p) => {
                    let env = Envelope::ok(p);
                    let _ = out.success(&env);
                    Dispatch::Ok
                }
                Err(e) => {
                    let msg = e.to_string();
                    if msg.contains("is not implemented in this build") {
                        err(out, AppExit::Generic, &msg)
                    } else {
                        err(out, AppExit::Generic, &format!("pricing failed: {e}"))
                    }
                }
            }
        }
        CloudCmd::Regions { provider: provider_name } => {
            if provider_name != "hetzner" {
                return err(out, AppExit::Unavailable,
                    "region discovery is not implemented for this provider; refusing to return placeholder regions");
            }
            let env = Envelope::ok(serde_json::json!({
                "provider": provider_name,
                "regions": ["fsn1", "nbg1", "hel1", "ash", "hil"],
                "source": "static adapter catalog; verify availability in the provider project before provisioning",
            }));
            let _ = out.success(&env);
            Dispatch::Ok
        }
        CloudCmd::Create { .. } => {
            err(
                out,
                AppExit::Unavailable,
                "direct `cloud create` is disabled because it cannot attach a control-plane-owned SSH key or record a recoverable server identity; use `sovereign server add hetzner:<region>/<size>/<label> --wait`",
            )
        }
        CloudCmd::Destroy { provider: provider_name, vm_id } => {
            let provider = match registry.for_shorthand(provider_name) {
                Some(p) => p,
                None => return err(out, AppExit::Usage, &format!("no provider registered for `{provider_name}`")),
            };
            if !provider.capabilities().destroy {
                let message = if !provider.is_implemented() {
                    format!("{} is not implemented in this build", provider.display_name())
                } else {
                    format!("provider `{provider_name}` does not support VM destruction")
                };
                return err(out, AppExit::Unavailable, &message);
            }
            match provider.destroy_vm(vm_id).await {
                Ok(_) => {
                    let _ = out.ok(&format!("destroyed {vm_id}"));
                    Dispatch::Ok
                }
                Err(e) => {
                    let msg = e.to_string();
                    if msg.contains("unavailable") {
                        err(out, AppExit::Unavailable, &msg)
                    } else {
                        err(out, AppExit::Upstream, &format!("destroy failed: {e}"))
                    }
                }
            }
        }
    }
}

async fn versions(storage: &Arc<dyn StoragePort>, out: &Output) -> Dispatch {
    let servers = match storage.list_servers().await {
        Ok(s) => s,
        Err(e) => return err(out, AppExit::Generic, &format!("list failed: {e}")),
    };

    #[derive(Serialize)]
    struct ServerVersionEntry {
        hostname: String,
        status: String,
        agent_version: String,
        protocol: u32,
        control_plane_version: String,
        mismatch: bool,
    }

    let cp_version = env!("CARGO_PKG_VERSION").to_string();
    let entries: Vec<ServerVersionEntry> = servers
        .into_iter()
        .map(|s| {
            let ver = s.agent_version.unwrap_or_else(|| "unknown".to_string());
            let mismatch = s.protocol_version != sovereign_core::domain::PROTOCOL_VERSION;
            ServerVersionEntry {
                hostname: s.hostname,
                status: s.status.to_string(),
                agent_version: ver,
                protocol: s.protocol_version,
                control_plane_version: cp_version.clone(),
                mismatch,
            }
        })
        .collect();

    if out.format() == crate::output::Format::Text {
        if entries.is_empty() {
            let _ = out.ok("no registered servers");
        } else {
            for e in &entries {
                let _ = out.ok(&format!(
                    "{}  status={}  agent_version={}  protocol={}  control_plane_version={}  mismatch={}",
                    e.hostname, e.status, e.agent_version, e.protocol, e.control_plane_version, e.mismatch
                ));
            }
        }
    } else {
        let env = Envelope::ok(entries);
        let _ = out.success(&env);
    }
    Dispatch::Ok
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::CloudAuthCmd;

    #[test]
    fn cloud_server_slug_validation_is_strict() {
        assert!(is_cloud_slug("fsn1"));
        assert!(is_cloud_slug("cx22"));
        assert!(is_cloud_slug("web-01"));
        assert!(!is_cloud_slug(""));
        assert!(!is_cloud_slug("../server"));
        assert!(!is_cloud_slug("bad_label"));
        assert!(!is_cloud_slug("-leading"));
        assert!(!is_cloud_slug("trailing-"));
        assert!(!is_cloud_slug(&"a".repeat(64)));
    }

    #[tokio::test]
    async fn a_token_never_enters_argv() {
        let out = Output::new(crate::output::Format::Text, false);
        let cmd = CloudCmd::Auth {
            cmd: CloudAuthCmd::Set {
                provider: "hetzner".to_string(),
                account: "".to_string(),
                token_file: None,
                token: Some("secret-token-on-argv".to_string()),
            },
        };

        let dispatch = run_cloud(&cmd, &out).await;
        match dispatch {
            Dispatch::Err(code) => {
                assert_eq!(code, AppExit::Usage);
            }
            _ => panic!("expected Dispatch::Err(AppExit::Usage)"),
        }
    }
}


#[cfg(test)]
mod remote_operation_policy_tests {
    use super::remote_operation_allows_status as allows;
    use sovereign_core::domain::{job_kind, DeploymentStatus as S};

    #[test]
    fn inspect_allows_existing_nonterminal_or_failed_deployments() {
        for kind in [job_kind::APP_DESCRIBE] {
            for state in [S::Starting, S::Healthy, S::Failed] {
                assert!(allows(kind, state), "{kind} should allow {state}");
            }
            for state in [S::Pending, S::Building, S::Pushing, S::RolledBack] {
                assert!(!allows(kind, state), "{kind} must reject {state}");
            }
        }
    }

    #[test]
    fn legacy_log_fetch_is_not_dispatchable() {
        for state in [S::Starting, S::Healthy, S::Failed] {
            assert!(!allows(job_kind::LOG_FETCH, state));
        }
    }

    #[test]
    fn stop_requires_healthy_deployment() {
        assert!(allows(job_kind::APP_STOP, S::Healthy));
        for state in [S::Pending, S::Building, S::Pushing, S::Starting, S::Failed, S::RolledBack] {
            assert!(!allows(job_kind::APP_STOP, state), "stop must reject {state}");
        }
    }

    #[test]
    fn unknown_remote_operations_are_rejected() {
        assert!(!allows("deploy.remote", S::Healthy));
        assert!(!allows("rollback.remote", S::Healthy));
    }
}

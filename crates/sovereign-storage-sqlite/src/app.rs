// App writers: `create`, `update`, `archive`. All write paths write an
// audit event in the same transaction.

use sqlx::{Pool, Sqlite, Transaction};

use sovereign_core::domain::{
    kind, App, AppId, AppStatus, AppUpdate, AuditEvent, NewApp, Timestamp,
};
use sovereign_core::error::AppError;

use crate::row;

const APP_COLUMNS: &str = "id, name, owner, env, git_repo, image_ref, config_yaml, \
                            health_path, port, status, created_at, updated_at, version, \
                            deploy_mode, source_repo, source_branch, auto_deploy, \
                            auto_deploy_window, max_auto_deploys_per_hour, kind";

pub(crate) async fn create(pool: &Pool<Sqlite>, new: NewApp, actor: &str) -> Result<App, AppError> {
    if new.name.trim().is_empty() {
        return Err(AppError::validation("app name must not be empty"));
    }
    if new.config_yaml.is_empty() {
        return Err(AppError::validation("app config_yaml must not be empty"));
    }
    if new.port == 0 {
        return Err(AppError::validation("app port must be between 1 and 65535"));
    }

    let id = AppId::generate();
    let now = Timestamp::now();
    let mut tx = pool.begin().await?;

    let result = sqlx::query(&format!(
        "INSERT INTO app ({APP_COLUMNS}) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
    ))
    .bind(id.as_uuid())
    .bind(&new.name)
    .bind(&new.owner)
    .bind(new.env.as_str())
    .bind(new.git_repo.as_deref())
    .bind(new.image_ref.as_deref())
    .bind(&new.config_yaml)
    .bind(new.health_path.as_deref())
    .bind(i64::from(new.port))
    .bind(AppStatus::Active.to_string())
    .bind(now.as_secs())
    .bind(now.as_secs())
    .bind(1_i64)
    .bind(new.deploy_mode.as_str())
    .bind(new.source_repo.as_deref())
    .bind(new.source_branch.as_deref())
    .bind(new.auto_deploy as i64)
    .bind(new.auto_deploy_window.as_deref())
    .bind(new.max_auto_deploys_per_hour as i64)
    .bind(new.kind.as_str())
    .execute(&mut *tx)
    .await;

    if let Err(e) = result {
        return Err(map_insert_err(e, &new.name));
    }

    append_audit(
        &mut tx,
        AuditEvent {
            id: None,
            ts: now,
            actor: actor.to_string(),
            kind: kind::APP_CREATE,
            target: Some(format!("app:{}", new.name)),
            payload: serde_json::json!({
                "name": new.name,
                "env": new.env.as_str(),
                "owner": new.owner,
            }),
            policy_decision: None,
        },
    )
    .await?;

    tx.commit().await?;
    row::select_app_by_id(pool, id)
        .await?
        .ok_or_else(|| AppError::internal("app vanished after insert"))
}

pub(crate) async fn update(
    pool: &Pool<Sqlite>,
    id: AppId,
    update: AppUpdate,
    expected_version: i64,
    actor: &str,
) -> Result<App, AppError> {
    let mut tx = pool.begin().await?;
    let now = Timestamp::now();

    // Build a dynamic SET clause from the non-None fields. Each setter
    // corresponds to a field on `AppUpdate`. An `Option<Option<T>>` (the
    // "set to NULL" pattern) is encoded by passing `NULL` to the binder.
    let mut sets: Vec<&'static str> = Vec::new();
    if update.owner.is_some() {
        sets.push("owner = ?");
    }
    if update.env.is_some() {
        sets.push("env = ?");
    }
    if update.git_repo.is_some() {
        sets.push("git_repo = ?");
    }
    if update.image_ref.is_some() {
        sets.push("image_ref = ?");
    }
    if update.config_yaml.is_some() {
        sets.push("config_yaml = ?");
    }
    if update.health_path.is_some() {
        sets.push("health_path = ?");
    }
    if update.port.is_some() {
        sets.push("port = ?");
    }
    if update.status.is_some() {
        sets.push("status = ?");
    }
    if update.deploy_mode.is_some() {
        sets.push("deploy_mode = ?");
    }
    if update.source_repo.is_some() {
        sets.push("source_repo = ?");
    }
    if update.source_branch.is_some() {
        sets.push("source_branch = ?");
    }
    if update.auto_deploy.is_some() {
        sets.push("auto_deploy = ?");
    }
    if update.auto_deploy_window.is_some() {
        sets.push("auto_deploy_window = ?");
    }
    if update.max_auto_deploys_per_hour.is_some() {
        sets.push("max_auto_deploys_per_hour = ?");
    }
    sets.push("updated_at = ?");
    sets.push("version = version + 1");

    let sql = format!(
        "UPDATE app SET {} WHERE id = ? AND version = ?",
        sets.join(", ")
    );

    let mut q = sqlx::query(&sql);
    if let Some(v) = &update.owner {
        q = q.bind(v);
    }
    if let Some(v) = update.env {
        q = q.bind(v.as_str());
    }
    if let Some(v) = &update.git_repo {
        q = q.bind(v.as_deref());
    }
    if let Some(v) = &update.image_ref {
        q = q.bind(v.as_deref());
    }
    if let Some(v) = &update.config_yaml {
        q = q.bind(v);
    }
    if let Some(v) = &update.health_path {
        q = q.bind(v.as_deref());
    }
    if let Some(v) = update.port {
        if v == 0 {
            return Err(AppError::validation("app port must be between 1 and 65535"));
        }
        q = q.bind(i64::from(v));
    }
    if let Some(v) = update.status {
        q = q.bind(v.to_string());
    }
    if let Some(v) = &update.deploy_mode {
        q = q.bind(v.as_str());
    }
    if let Some(v) = &update.source_repo {
        q = q.bind(v.as_deref());
    }
    if let Some(v) = &update.source_branch {
        q = q.bind(v.as_deref());
    }
    if let Some(v) = &update.auto_deploy {
        q = q.bind(*v as i64);
    }
    if let Some(v) = &update.auto_deploy_window {
        q = q.bind(v.as_deref());
    }
    if let Some(v) = &update.max_auto_deploys_per_hour {
        q = q.bind(*v as i64);
    }
    q = q.bind(now.as_secs());
    q = q.bind(id.as_uuid());
    q = q.bind(expected_version);

    let rows = q.execute(&mut *tx).await?.rows_affected();
    if rows == 0 {
        // Distinguish "not found" from "version mismatch".
        let current = row::select_app_by_id(&mut *tx, id).await?;
        return Err(match current {
            None => AppError::not_found("app"),
            Some(a) => AppError::Conflict("app", a.version),
        });
    }

    append_audit(
        &mut tx,
        AuditEvent {
            id: None,
            ts: now,
            actor: actor.to_string(),
            kind: kind::APP_UPDATE,
            target: Some(format!("app:{id}")),
            payload: serde_json::json!({
                "id": id.to_string(),
                "expected_version": expected_version,
                "new_version": expected_version + 1,
                "changed": sets.iter().filter(|s| !s.starts_with("updated_at") && !s.starts_with("version")).copied().collect::<Vec<_>>(),
            }),
            policy_decision: None,
        },
    )
    .await?;

    tx.commit().await?;
    row::select_app_by_id(pool, id)
        .await?
        .ok_or_else(|| AppError::internal("app vanished after update"))
}

pub(crate) async fn archive(
    pool: &Pool<Sqlite>,
    id: AppId,
    expected_version: i64,
    actor: &str,
) -> Result<App, AppError> {
    let mut tx = pool.begin().await?;
    let now = Timestamp::now();

    // Archive: status -> archived. We keep the same OCC contract.
    let rows = sqlx::query(
        "UPDATE app SET status = ?, updated_at = ?, version = version + 1 \
         WHERE id = ? AND version = ?",
    )
    .bind(AppStatus::Archived.to_string())
    .bind(now.as_secs())
    .bind(id.as_uuid())
    .bind(expected_version)
    .execute(&mut *tx)
    .await?
    .rows_affected();

    if rows == 0 {
        let current = row::select_app_by_id(&mut *tx, id).await?;
        return Err(match current {
            None => AppError::not_found("app"),
            Some(a) => AppError::Conflict("app", a.version),
        });
    }

    append_audit(
        &mut tx,
        AuditEvent {
            id: None,
            ts: now,
            actor: actor.to_string(),
            kind: kind::APP_DELETE,
            target: Some(format!("app:{id}")),
            payload: serde_json::json!({
                "id": id.to_string(),
                "expected_version": expected_version,
            }),
            policy_decision: None,
        },
    )
    .await?;

    tx.commit().await?;
    row::select_app_by_id(pool, id)
        .await?
        .ok_or_else(|| AppError::internal("app vanished after archive"))
}

fn map_insert_err(e: sqlx::Error, name: &str) -> AppError {
    if let sqlx::Error::Database(db) = &e {
        if db.message().contains("UNIQUE") && db.message().contains("name") {
            return AppError::validation(format!("app name `{name}` already exists"));
        }
    }
    AppError::from(e)
}

// Audit helper, shared by all writers in this crate. Lives here (not in
// `audit.rs`) so the writer can borrow the active transaction without
// a borrow conflict on `pool`.
pub(crate) async fn append_audit(
    tx: &mut Transaction<'_, Sqlite>,
    event: AuditEvent,
) -> Result<(), AppError> {
    let payload = serde_json::to_string(&event.payload)
        .map_err(|e| AppError::internal(format!("audit payload serialize: {e}")))?;
    let policy = match &event.policy_decision {
        Some(v) => Some(
            serde_json::to_string(v)
                .map_err(|e| AppError::internal(format!("audit policy serialize: {e}")))?,
        ),
        None => None,
    };
    sqlx::query(
        "INSERT INTO audit_event (ts, actor, kind, target, payload, policy_decision) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(event.ts.as_secs())
    .bind(&event.actor)
    .bind(event.kind.as_str())
    .bind(event.target.as_deref())
    .bind(payload)
    .bind(policy)
    .execute(&mut **tx)
    .await?;
    Ok(())
}


#[allow(dead_code)]
pub(crate) async fn get_runtime_config(
    pool: &Pool<Sqlite>,
    app_id: AppId,
) -> Result<sovereign_core::domain::AppRuntimeConfig, AppError> {
    use sovereign_core::domain::{
        AppRuntimeConfig, ByteSize, CpuQuota, EgressRule, NetworkPolicy, PortPolicy,
        UsernsMode,
    };

    let cfg_row = sqlx::query_as::<
        _,
        (
            Option<f64>,
            Option<i64>,
            Option<i64>,
            String,
            Option<String>,
            String,
            Option<String>,
            String,
            i64,
        ),
    >(
        "SELECT cpu_quota, memory_max, pids_max, network_policy, egress_allow, \
                port_policy, port_allowlist, userns_mode, read_only_root \
         FROM app_runtime_config WHERE app_id = ?",
    )
    .bind(app_id.as_uuid())
    .fetch_optional(pool)
    .await?;

    let mut config = if let Some((
        cpu_quota,
        memory_max,
        pids_max,
        network_policy,
        egress_allow,
        port_policy,
        port_allowlist,
        userns_mode,
        read_only_root,
    )) = cfg_row
    {
        let cpu = cpu_quota
            .map(CpuQuota::from_cores)
            .transpose()
            .map_err(AppError::internal)?;
        let mem = memory_max
            .map(|m| ByteSize::from_bytes(m as u64))
            .transpose()
            .map_err(AppError::internal)?;
        let pids = pids_max.map(|p| p as u32);

        let network = match network_policy.as_str() {
            "egress" => {
                let allow = egress_allow
                    .and_then(|s| serde_json::from_str::<Vec<EgressRule>>(&s).ok())
                    .unwrap_or_default();
                NetworkPolicy::Egress { allow }
            }
            _ => NetworkPolicy::Isolated,
        };

        let ports = match port_policy.as_str() {
            "allowlist" => {
                let list = port_allowlist
                    .and_then(|s| serde_json::from_str::<Vec<u16>>(&s).ok())
                    .unwrap_or_default();
                PortPolicy::Allowlist(list)
            }
            _ => PortPolicy::None,
        };

        let userns = UsernsMode::parse(&userns_mode).unwrap_or(UsernsMode::Host);
        let read_only = read_only_root != 0;

        AppRuntimeConfig {
            cpu_quota: cpu,
            memory_max: mem,
            pids_max: pids,
            network,
            ports,
            userns,
            read_only_root: read_only,
            mounts: Vec::new(),
        }
    } else {
        AppRuntimeConfig::default()
    };

    let mount_rows = sqlx::query_as::<_, (String, String, i64)>(
        "SELECT source, target, read_only FROM app_mount WHERE app_id = ? ORDER BY target ASC",
    )
    .bind(app_id.as_uuid())
    .fetch_all(pool)
    .await?;

    config.mounts = mount_rows
        .into_iter()
        .map(|(source, target, ro)| sovereign_core::domain::MountSpec::new(source, target, ro != 0))
        .collect();

    Ok(config)
}

#[allow(dead_code)]
pub(crate) async fn set_runtime_config(
    pool: &Pool<Sqlite>,
    app_id: AppId,
    config: &sovereign_core::domain::AppRuntimeConfig,
) -> Result<(), AppError> {
    use sovereign_core::domain::{NetworkPolicy, PortPolicy};

    let mut tx = pool.begin().await?;
    let now = Timestamp::now();

    let cpu = config.cpu_quota.map(|c| c.cores());
    let mem = config.memory_max.map(|m| m.as_bytes() as i64);
    let pids = config.pids_max.map(|p| p as i64);

    let (net_policy, egress_allow) = match &config.network {
        NetworkPolicy::Isolated => ("isolated", None),
        NetworkPolicy::Egress { allow } => (
            "egress",
            Some(
                serde_json::to_string(allow)
                    .map_err(|e| AppError::internal(format!("egress rules json: {e}")))?,
            ),
        ),
    };

    let (port_policy, port_allowlist) = match &config.ports {
        PortPolicy::None => ("none", None),
        PortPolicy::Allowlist(ports) => (
            "allowlist",
            Some(
                serde_json::to_string(ports)
                    .map_err(|e| AppError::internal(format!("ports allowlist json: {e}")))?,
            ),
        ),
    };

    let userns = config.userns.as_str();
    let ro_root = if config.read_only_root { 1_i64 } else { 0_i64 };

    sqlx::query(
        "INSERT INTO app_runtime_config (
            app_id, cpu_quota, memory_max, pids_max, network_policy,
            egress_allow, port_policy, port_allowlist, userns_mode,
            read_only_root, updated_at
        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
        ON CONFLICT(app_id) DO UPDATE SET
            cpu_quota = excluded.cpu_quota,
            memory_max = excluded.memory_max,
            pids_max = excluded.pids_max,
            network_policy = excluded.network_policy,
            egress_allow = excluded.egress_allow,
            port_policy = excluded.port_policy,
            port_allowlist = excluded.port_allowlist,
            userns_mode = excluded.userns_mode,
            read_only_root = excluded.read_only_root,
            updated_at = excluded.updated_at",
    )
    .bind(app_id.as_uuid())
    .bind(cpu)
    .bind(mem)
    .bind(pids)
    .bind(net_policy)
    .bind(egress_allow)
    .bind(port_policy)
    .bind(port_allowlist)
    .bind(userns)
    .bind(ro_root)
    .bind(now.as_secs())
    .execute(&mut *tx)
    .await?;

    sqlx::query("DELETE FROM app_mount WHERE app_id = ?")
        .bind(app_id.as_uuid())
        .execute(&mut *tx)
        .await?;

    for mount in &config.mounts {
        let mount_id = uuid::Uuid::new_v4();
        let ro = if mount.read_only { 1_i64 } else { 0_i64 };
        sqlx::query(
            "INSERT INTO app_mount (id, app_id, source, target, read_only) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(mount_id)
        .bind(app_id.as_uuid())
        .bind(&mount.source)
        .bind(&mount.target)
        .bind(ro)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    Ok(())
}

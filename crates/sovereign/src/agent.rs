//! The agent role.
//! Speaks HTTP to the control plane, executes remote commands,
//! heartbeats, and stores credentials securely.

use anyhow::Result;
use std::path::{Path, PathBuf};
use tracing::{info, instrument, warn};

/// Abort the background heartbeat task on every exit path, including errors.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Debug, Clone, Copy)]
struct AgentSession {
    instance_id: uuid::Uuid,
    epoch: i64,
}

fn with_agent_session(builder: reqwest::RequestBuilder, session: AgentSession) -> reqwest::RequestBuilder {
    builder
        .header("X-Sovereign-Agent-Instance", session.instance_id.to_string())
        .header("X-Sovereign-Agent-Epoch", session.epoch.to_string())
}

/// Prevent two local agent processes from sharing one state directory. The
/// kernel releases flock automatically after crash; the server-side epoch
/// lease separately protects cloned credentials on different hosts.
#[cfg(unix)]
fn acquire_agent_process_lock() -> Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    let home = ensure_private_agent_home()?;
    let path = home.join("agent.lock");
    let file = std::fs::OpenOptions::new()
        .read(true).write(true).create(true).mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(&path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 || metadata.permissions().mode() & 0o7777 != 0o600 {
        anyhow::bail!("agent process lock must be a private regular 0600 file with one link");
    }
    nix::fcntl::flock(file.as_raw_fd(), nix::fcntl::FlockArg::LockExclusiveNonblock)
        .map_err(|_| anyhow::anyhow!("another Sovereign agent process already owns {}", home.display()))?;
    Ok(file)
}

#[cfg(not(unix))]
fn acquire_agent_process_lock() -> Result<std::fs::File> {
    anyhow::bail!("the fleet agent requires OS process locking; this target does not provide the supported flock primitive")
}

/// The agent's home dir on a worker box. Defaults to
/// `/var/lib/sovereign/agent`; can be overridden with
/// `SOVEREIGN_AGENT_HOME`.
pub fn agent_home() -> PathBuf {
    if let Ok(p) = std::env::var("SOVEREIGN_AGENT_HOME") {
        return PathBuf::from(p);
    }
    if cfg!(target_os = "linux") {
        PathBuf::from("/var/lib/sovereign/agent")
    } else if cfg!(target_os = "macos") {
        PathBuf::from("/usr/local/var/lib/sovereign/agent")
    } else {
        std::env::temp_dir().join("sovereign-agent")
    }
}

/// Where the agent keeps its bearer secret token.
pub fn agent_token_path() -> PathBuf {
    agent_home().join("agent.token")
}

pub fn agent_config_path() -> PathBuf {
    agent_home().join("agent.toml")
}

pub fn marker_dir() -> PathBuf {
    agent_home().join("executed")
}

/// Ensure the agent state directory is a real directory with owner-only access.
fn ensure_private_agent_home() -> Result<PathBuf> {
    let home = agent_home();
    std::fs::create_dir_all(&home)
        .map_err(|e| anyhow::anyhow!("cannot create {}: {e}", home.display()))?;
    let metadata = std::fs::symlink_metadata(&home)
        .map_err(|e| anyhow::anyhow!("cannot inspect {}: {e}", home.display()))?;
    if !metadata.file_type().is_dir() {
        anyhow::bail!("agent home {} must be a real directory, not a symlink or special file", home.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| anyhow::anyhow!("cannot restrict permissions on {}: {e}", home.display()))?;
    }
    Ok(home)
}

/// Create the first execution marker with O_EXCL. Unlike write_private_file,
/// this operation must never replace an existing receipt: the presence of the
/// same command UUID is the duplicate-execution fence across agent processes.
fn create_private_file_exclusive(path: &Path, contents: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let parent = path.parent().ok_or_else(|| anyhow::anyhow!("marker path has no parent"))?;
    let home = ensure_private_agent_home()?;
    let metadata = std::fs::symlink_metadata(parent)?;
    if !metadata.file_type().is_dir() || metadata.permissions().mode() & 0o077 != 0
        || !std::fs::canonicalize(parent)?.starts_with(std::fs::canonicalize(home)?)
    {
        anyhow::bail!("execution marker parent must be a private real directory beneath agent home");
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(path)?;
    file.write_all(contents)?;
    file.sync_all()?;
    std::fs::File::open(parent)?.sync_all()?;
    Ok(())
}

/// Atomically replace a private file. The temporary file is created exclusively
/// in the same directory, written and fsynced before rename; no symlink target is
/// followed and a crash cannot leave a partially written credential.
fn write_private_file(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path.parent().ok_or_else(|| anyhow::anyhow!("{} has no parent directory", path.display()))?;
    let home = ensure_private_agent_home()?;
    let parent_meta = std::fs::symlink_metadata(parent)
        .map_err(|e| anyhow::anyhow!("cannot inspect private directory {}: {e}", parent.display()))?;
    if !parent_meta.file_type().is_dir() {
        anyhow::bail!("private directory {} must not be a symlink or special file", parent.display());
    }
    let canonical_home = std::fs::canonicalize(&home)?;
    let canonical_parent = std::fs::canonicalize(parent)?;
    if !canonical_parent.starts_with(&canonical_home) {
        anyhow::bail!("private agent files must remain beneath {}", home.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
    }
    let name = path.file_name().and_then(|v| v.to_str()).ok_or_else(|| anyhow::anyhow!("invalid private filename"))?;
    let temporary = parent.join(format!(".{name}.{}.tmp", uuid::Uuid::new_v4()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)
        .map_err(|e| anyhow::anyhow!("cannot create private temporary file {}: {e}", temporary.display()))?;
    use std::io::Write;
    if let Err(error) = file.write_all(contents).and_then(|_| file.sync_all()) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error).map_err(|e| anyhow::anyhow!("cannot persist {}: {e}", path.display()));
    }
    drop(file);
    if let Err(error) = std::fs::rename(&temporary, path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error).map_err(|e| anyhow::anyhow!("cannot atomically replace {}: {e}", path.display()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| anyhow::anyhow!("cannot set 0600 on {}: {e}", path.display()))?;
        std::fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

pub fn write_secure_token(path: &Path, token: &str) -> Result<()> {
    if token.trim().is_empty() || token.contains('\n') || token.contains('\r') {
        anyhow::bail!("refusing to write an empty or multi-line agent credential");
    }
    write_private_file(path, token.trim().as_bytes())
}

pub fn check_secure_token_permissions(path: &Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| anyhow::anyhow!("cannot stat {}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        anyhow::bail!("{} must be a regular file, not a symlink or special file", path.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::fs::MetadataExt;
        let mode = meta.permissions().mode() & 0o7777;
        if mode != 0o600 || meta.nlink() != 1 {
            anyhow::bail!(
                "insecure permissions on {}: mode {:o}, links {}; expected owner-only regular 0600 file with one link",
                path.display(), mode, meta.nlink()
            );
        }
    }
    Ok(())
}

fn validate_control_plane_url(raw: &str) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(raw.trim())
        .map_err(|e| anyhow::anyhow!("invalid control-plane URL: {e}"))?;
    if !url.username().is_empty() || url.password().is_some() || url.query().is_some() || url.fragment().is_some() {
        anyhow::bail!("control-plane URL must not contain user information, a query, or a fragment");
    }
    let loopback_http = if url.scheme() == "http" {
        url.host_str().is_some_and(|host| {
            let unbracketed = host.strip_prefix('[').and_then(|v| v.strip_suffix(']')).unwrap_or(host);
            unbracketed.eq_ignore_ascii_case("localhost")
                || unbracketed.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
        })
    } else { false };
    if url.scheme() != "https" && !loopback_http {
        anyhow::bail!("control-plane enrollment requires HTTPS (HTTP is permitted only for loopback tests)");
    }
    if url.path() != "/" && !url.path().is_empty() {
        anyhow::bail!("control-plane URL must be an origin without a path prefix");
    }
    Ok(url)
}

/// Enroll the agent against a control plane. POSTs `{token, agent_version, hostname}`
/// to `/api/v1/agent/enroll`, receives the bearer secret, stores it at `agent.token`
/// with mode 0600, and writes `agent.toml`.
#[instrument(skip(token))]
pub async fn enroll(control_plane_url: &str, token: &str) -> Result<EnrollResult> {
    let token = token.trim();
    if token.is_empty() {
        anyhow::bail!("join token is empty");
    }
    let control_plane_url = control_plane_url.trim();
    if control_plane_url.is_empty() {
        anyhow::bail!("control plane URL is empty");
    }
    let base_url = validate_control_plane_url(control_plane_url)?;
    let home = ensure_private_agent_home()?;

    let hostname = std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "worker".to_string());

    let enroll_url = base_url.join("api/v1/agent/enroll")?;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;

    let resp = client
        .post(enroll_url.clone())
        .json(&serde_json::json!({
            "token": token,
            "agent_version": env!("CARGO_PKG_VERSION"),
            "protocol": sovereign_core::domain::PROTOCOL_VERSION,
            "hostname": hostname,
        }))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("failed to connect to control plane at {enroll_url}: {e}"))?;

    let status = resp.status();
    if !status.is_success() {
        anyhow::bail!("enroll failed with HTTP status {status}");
    }

    if resp.content_length().is_some_and(|length| length > 16 * 1024) {
        anyhow::bail!("control plane enrollment response exceeds 16 KiB");
    }
    let response_bytes = resp.bytes().await?;
    if response_bytes.len() > 16 * 1024 {
        anyhow::bail!("control plane enrollment response exceeds 16 KiB");
    }
    let val: serde_json::Value = serde_json::from_slice(&response_bytes)
        .map_err(|e| anyhow::anyhow!("invalid JSON response from control plane: {e}"))?;

    let agent_token = val.get("agent_token")
        .and_then(|v| v.as_str())
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("control plane response is missing agent_token"))?;
    use base64::Engine as _;
    let decoded = zeroize::Zeroizing::new(
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(agent_token.trim())
            .map_err(|_| anyhow::anyhow!("control plane returned a malformed agent credential"))?,
    );
    if decoded.len() != 32 {
        anyhow::bail!("control plane returned an agent credential with an invalid length");
    }

    let server_id = val.get("server_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("control plane response is missing server_id"))?;
    let server_uuid = uuid::Uuid::parse_str(server_id)
        .map_err(|_| anyhow::anyhow!("control plane returned an invalid server_id"))?;

    let protocol = val.get("protocol")
        .and_then(|v| v.as_u64())
        .filter(|v| *v > 0 && *v <= u32::MAX as u64)
        .ok_or_else(|| anyhow::anyhow!("control plane response contains an invalid protocol version"))?;

    let token_path = agent_token_path();
    write_secure_token(&token_path, agent_token.trim())?;

    let config_path = agent_config_path();
    // JSON strings are valid TOML basic strings, including correct escaping.
    let url_literal = serde_json::to_string(control_plane_url)?;
    let server_literal = serde_json::to_string(&server_uuid.to_string())?;
    let config = format!(
        "# sovereign agent config\ncontrol_plane_url = {url_literal}\nserver_id = {server_literal}\nprotocol = {protocol}\nenrolled_at_unix = {ts}\n",
        ts = chrono::Utc::now().timestamp()
    );
    write_private_file(&config_path, config.as_bytes())?;

    info!(?home, %server_id, "agent enrolled successfully");
    Ok(EnrollResult {
        agent_home: home,
        token_path,
        config_path,
        server_id: server_id.to_string(),
    })
}

pub fn drain() -> Result<()> {
    ensure_private_agent_home()?;
    let p = agent_home().join(".draining");
    write_private_file(&p, b"draining")
}

/// Clear the local drain latch after the control plane has authorized undrain.
/// A symlink or non-regular marker is treated as a security error.
pub fn undrain() -> Result<()> {
    let home = ensure_private_agent_home()?;
    let p = home.join(".draining");
    match std::fs::symlink_metadata(&p) {
        Ok(meta) => {
            if !meta.file_type().is_file() {
                anyhow::bail!("drain marker must be a regular file, not a symlink or special file");
            }
            check_secure_token_permissions(&p)?;
            std::fs::remove_file(&p)?;
            #[cfg(unix)]
            std::fs::File::open(&home)?.sync_all()?;
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

pub fn is_draining() -> bool {
    let p = agent_home().join(".draining");
    match std::fs::symlink_metadata(p) {
        Ok(_meta) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        // An unreadable or otherwise invalid marker path must stop polling,
        // not silently re-enable a potentially drained worker.
        Err(_) => true,
    }
}

pub async fn status() -> Result<serde_json::Value> {
    let home = agent_home();
    let token_path = agent_token_path();
    let enrolled = token_path.exists();
    let draining = is_draining();
    let config_path = agent_config_path();
    let config = if config_path.exists() {
        std::fs::read_to_string(&config_path).ok()
    } else {
        None
    };
    let executed_count = if marker_dir().exists() {
        std::fs::read_dir(marker_dir())
            .map(|rd| rd.count())
            .unwrap_or(0)
    } else {
        0
    };

    Ok(serde_json::json!({
        "agent_home": home.display().to_string(),
        "enrolled": enrolled,
        "draining": draining,
        "executed_commands": executed_count,
        "config": config,
    }))
}

/// Start the agent execution loop:
/// - Verifies 0600 token permissions
/// - Recovers started markers as ambiguous
/// - Heartbeats every 30s
/// - Long-polls commands and executes them with durable markers
#[instrument]
pub async fn start() -> Result<()> {
    ensure_private_agent_home()?;
    let _process_lock = acquire_agent_process_lock()?;
    let token_path = agent_token_path();
    if !token_path.exists() {
        anyhow::bail!("agent is not enrolled; run `sovereign agent enroll --url <CONTROL_PLANE_URL>` first");
    }
    check_secure_token_permissions(&token_path)?;

    let token_buffer = zeroize::Zeroizing::new(
        std::fs::read_to_string(&token_path)
            .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", token_path.display()))?,
    );
    let token = token_buffer.trim();
    if token.is_empty() {
        anyhow::bail!("agent token at {} is empty", token_path.display());
    }
    use base64::Engine as _;
    let decoded_token = zeroize::Zeroizing::new(
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(token)
            .map_err(|_| anyhow::anyhow!("agent token is not valid base64url"))?,
    );
    if decoded_token.len() != 32 {
        anyhow::bail!("agent token has invalid length");
    }

    let config_path = agent_config_path();
    if !config_path.exists() {
        anyhow::bail!("agent config missing at {}", config_path.display());
    }
    check_secure_token_permissions(&config_path)?;
    let config_str = std::fs::read_to_string(&config_path)?;
    let cp_url = parse_config_field(&config_str, "control_plane_url")
        .ok_or_else(|| anyhow::anyhow!("agent config is missing control_plane_url"))?;
    validate_control_plane_url(&cp_url)?;
    let server_id = parse_config_field(&config_str, "server_id")
        .ok_or_else(|| anyhow::anyhow!("agent config is missing server_id"))?;
    let server_id_uuid = uuid::Uuid::parse_str(&server_id)
        .map_err(|_| anyhow::anyhow!("agent config contains an invalid server_id"))?;
    let configured_protocol = parse_config_field(&config_str, "protocol")
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|v| *v > 0)
        .ok_or_else(|| anyhow::anyhow!("agent config is missing or has invalid protocol"))?;
    if configured_protocol != sovereign_core::domain::PROTOCOL_VERSION {
        anyhow::bail!("agent protocol mismatch: enrolled for {configured_protocol}, this binary supports {}", sovereign_core::domain::PROTOCOL_VERSION);
    }

    let markers = marker_dir();
    std::fs::create_dir_all(&markers)?;
    let marker_meta = std::fs::symlink_metadata(&markers)?;
    if !marker_meta.file_type().is_dir() {
        anyhow::bail!("agent execution marker path must be a real directory");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&markers, std::fs::Permissions::from_mode(0o700))?;
    }
    info!(%server_id, "agent starting run loop");

    let cmd_client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;

    // Every process run gets a fresh instance ID. A copied bearer token cannot
    // run a second worker concurrently: the control plane grants one leased,
    // monotonically fenced epoch per registered server.
    let instance_id = uuid::Uuid::new_v4();
    let session_url = format!("{}/api/v1/agent/session", cp_url.trim_end_matches('/'));
    let session_response = cmd_client
        .post(&session_url)
        .header("Authorization", format!("Bearer {token}"))
        .json(&serde_json::json!({ "instance_id": instance_id }))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("cannot claim control-plane agent session: {e}"))?;
    if session_response.status() == reqwest::StatusCode::CONFLICT {
        anyhow::bail!("another agent process currently owns this server; wait for its lease to expire or inspect it before retrying");
    }
    if !session_response.status().is_success() {
        anyhow::bail!("control plane refused agent session claim: HTTP {}", session_response.status());
    }
    let session_json: serde_json::Value = session_response.json().await?;
    let expected_instance_id = instance_id.to_string();
    if session_json.get("instance_id").and_then(|v| v.as_str()) != Some(expected_instance_id.as_str()) {
        anyhow::bail!("control plane returned a different agent instance identity");
    }
    let session_epoch = session_json.get("instance_epoch").and_then(|v| v.as_i64())
        .filter(|epoch| *epoch > 0).ok_or_else(|| anyhow::anyhow!("control plane returned an invalid agent instance epoch"))?;
    let session = AgentSession { instance_id, epoch: session_epoch };

    let session_lost = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let heartbeat_session_lost = session_lost.clone();
    let cp_url_clone = cp_url.clone();
    let token_clone = zeroize::Zeroizing::new(token.to_string());
    let heartbeat_client = cmd_client.clone();
    let _heartbeat_task = AbortOnDrop(tokio::spawn(async move {
        loop {
            let hb_url = format!("{}/api/v1/agent/heartbeat", cp_url_clone.trim_end_matches('/'));
            let request = with_agent_session(
                heartbeat_client.post(&hb_url)
                    .header("Authorization", format!("Bearer {}", token_clone.as_str())),
                session,
            );
            match request.json(&serde_json::json!({
                "version": env!("CARGO_PKG_VERSION"),
                "protocol": sovereign_core::domain::PROTOCOL_VERSION,
                "running_commands": [],
            })).send().await {
                Ok(response) if response.status() == reqwest::StatusCode::CONFLICT || response.status() == reqwest::StatusCode::UNAUTHORIZED => {
                    heartbeat_session_lost.store(true, std::sync::atomic::Ordering::SeqCst);
                    break;
                }
                Ok(response) if response.status() == reqwest::StatusCode::UPGRADE_REQUIRED => {
                    heartbeat_session_lost.store(true, std::sync::atomic::Ordering::SeqCst);
                    break;
                }
                Ok(_) | Err(_) => {}
            }
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        }
    }));

    let recovered = recover_in_flight_markers(&markers)?;
    acknowledge_recovered_markers(&cmd_client, &cp_url, token, &markers, recovered, session).await?;

    loop {
        if session_lost.load(std::sync::atomic::Ordering::SeqCst) {
            anyhow::bail!("control-plane agent session was fenced; refusing further command execution");
        }
        if is_draining() {
            info!("agent is draining, halting command poll loop");
            break;
        }

        let poll_url = format!("{}/api/v1/agent/commands?limit=8", cp_url.trim_end_matches('/'));
        let res = with_agent_session(
            cmd_client.get(&poll_url).header("Authorization", format!("Bearer {token}")),
            session,
        ).send().await;

        match res {
            Ok(resp) if resp.status().is_success() => {
                if resp.status() == reqwest::StatusCode::NO_CONTENT {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    continue;
                }
                if let Ok(commands) = resp.json::<Vec<serde_json::Value>>().await {
                    for cmd in commands {
                        if session_lost.load(std::sync::atomic::Ordering::SeqCst) {
                            anyhow::bail!("control-plane agent session was fenced before command execution");
                        }
                        let cmd_id_raw = cmd.get("id").and_then(|v| v.as_str())
                            .ok_or_else(|| anyhow::anyhow!("received command without a UUID id"))?;
                        let cmd_id = uuid::Uuid::parse_str(cmd_id_raw)
                            .map_err(|_| anyhow::anyhow!("received command with an invalid UUID id"))?;
                        let cmd_id = cmd_id.to_string();
                        let fence = cmd.get("fencing_token").and_then(|v| v.as_i64())
                            .filter(|v| *v >= 0)
                            .ok_or_else(|| anyhow::anyhow!("received command with an invalid fencing token"))?;
                        let step_key = cmd.get("step_key").and_then(|v| v.as_str()).unwrap_or("legacy");
                        sovereign_core::domain::validate_command_step_key(step_key)
                            .map_err(|reason| anyhow::anyhow!("received command has invalid step_key: {reason}"))?;
                        let kind = cmd.get("kind").and_then(|v| v.as_str())
                            .ok_or_else(|| anyhow::anyhow!("received command without a kind"))?;
                        let params_json = cmd.get("params_json").and_then(|v| v.as_str())
                            .ok_or_else(|| anyhow::anyhow!("received command without params_json"))?;
                        use sha2::Digest;
                        let params_sha256 = hex::encode(sha2::Sha256::digest(params_json.as_bytes()));

                        let marker_path = markers.join(format!("{cmd_id}.json"));
                        let started_marker = serde_json::json!({
                            "phase": "started",
                            "command_id": cmd_id,
                            "fencing_token": fence,
                            "step_key": step_key,
                            "kind": kind,
                            "params_sha256": params_sha256,
                            "agent_pid": std::process::id(),
                            "started_at": chrono::Utc::now().timestamp(),
                        });
                        match create_private_file_exclusive(&marker_path, started_marker.to_string().as_bytes()) {
                            Ok(()) => {}
                            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                                let existing_meta = std::fs::symlink_metadata(&marker_path)?;
                                if !existing_meta.file_type().is_file() {
                                    anyhow::bail!("existing command marker is not a regular file");
                                }
                                check_secure_token_permissions(&marker_path)?;
                                let existing: serde_json::Value = serde_json::from_slice(&std::fs::read(&marker_path)?)?;
                                let marker_step_key = existing.get("step_key").and_then(|v| v.as_str()).unwrap_or("legacy");
                                let kind_matches = existing.get("kind").and_then(|v| v.as_str())
                                    .map(|value| value == kind).unwrap_or(step_key == "legacy");
                                let params_match = existing.get("params_sha256").and_then(|v| v.as_str())
                                    .map(|value| value == params_sha256).unwrap_or(step_key == "legacy");
                                if existing.get("command_id").and_then(|v| v.as_str()) != Some(cmd_id.as_str())
                                    || existing.get("fencing_token").and_then(|v| v.as_i64()) != Some(fence)
                                    || marker_step_key != step_key || !kind_matches || !params_match
                                {
                                    anyhow::bail!("existing execution marker identity, step, kind or parameter digest does not match redelivered command");
                                }
                                // Same command identity already crossed the local execution
                                // boundary. Never overwrite its receipt or repeat the effect.
                                warn!(command_id = %cmd_id, "redelivered command has an execution marker; refusing duplicate execution");
                                continue;
                            }
                            Err(error) => return Err(error.into()),
                        }

                        // The session can be fenced while commands are being
                        // processed from one poll response. Recheck immediately
                        // before crossing the external-effect boundary. Keep the
                        // started marker if fenced here: recovery must treat it
                        // as ambiguous rather than guessing that no effect ran.
                        if session_lost.load(std::sync::atomic::Ordering::SeqCst) {
                            remove_unstarted_marker(&marker_path)?;
                            anyhow::bail!("control-plane agent session was fenced before runtime side effect");
                        }

                        // The poll response is not an execution authorization:
                        // another session or job attempt may have superseded it
                        // while this batch sat in memory. Re-read through the
                        // session-aware endpoint, whose SQLite adapter checks
                        // agent epoch + dispatched state + current job fence +
                        // live job lease in one statement.
                        let preflight_url = format!("{}/api/v1/agent/commands/{cmd_id}/authorize", cp_url.trim_end_matches('/'));
                        let preflight = match with_agent_session(
                            cmd_client.get(&preflight_url)
                                .header("Authorization", format!("Bearer {token}")),
                            session,
                        ).send().await {
                            Ok(response) => response,
                            Err(error) => {
                                remove_unstarted_marker(&marker_path)?;
                                anyhow::bail!("cannot revalidate command before side effect; execution refused: {error}");
                            }
                        };
                        if preflight.status() == reqwest::StatusCode::NOT_FOUND {
                            remove_unstarted_marker(&marker_path)?;
                            continue;
                        }
                        if preflight.status() == reqwest::StatusCode::CONFLICT
                            || preflight.status() == reqwest::StatusCode::UNAUTHORIZED
                            || preflight.status() == reqwest::StatusCode::UPGRADE_REQUIRED
                        {
                            let status = preflight.status();
                            remove_unstarted_marker(&marker_path)?;
                            anyhow::bail!("control plane refused execution preflight with HTTP {status}; command side effect was not started");
                        }
                        if !preflight.status().is_success() {
                            let status = preflight.status();
                            remove_unstarted_marker(&marker_path)?;
                            anyhow::bail!("command execution preflight returned HTTP {status}; side effect was not started");
                        }
                        let live_command: serde_json::Value = match preflight.json().await {
                            Ok(value) => value,
                            Err(error) => {
                                remove_unstarted_marker(&marker_path)?;
                                anyhow::bail!("control plane returned invalid command preflight JSON; side effect was not started: {error}");
                            }
                        };
                        if let Err(error) = validate_pre_effect_command(&live_command, &cmd, server_id_uuid) {
                            remove_unstarted_marker(&marker_path)?;
                            return Err(error);
                        }
                        // Persist a per-job attempt high-water mark on the target
                        // before crossing the side-effect boundary. The process
                        // lock held by start() serializes all agent effects using
                        // this SOVEREIGN_AGENT_HOME; atomic fsync+rename makes the
                        // high-water survive process and host restarts. This is
                        // an additional local guard, not a substitute for the
                        // distributed target-side fence required by P21.05.
                        let job_id = cmd.get("job_id").and_then(serde_json::Value::as_str)
                            .ok_or_else(|| anyhow::anyhow!("polled command has no job_id"))?;
                        let job_id = uuid::Uuid::parse_str(job_id)?;
                        if let Err(error) = advance_local_job_fence(server_id_uuid, job_id, fence) {
                            remove_unstarted_marker(&marker_path)?;
                            return Err(error);
                        }
                        if session_lost.load(std::sync::atomic::Ordering::SeqCst) {
                            remove_unstarted_marker(&marker_path)?;
                            anyhow::bail!("control-plane agent session was fenced during command preflight; refusing runtime side effect");
                        }
                        let outcome = execute_agent_command(&cmd).await;
                        let finished_marker = serde_json::json!({
                            "phase": "finished",
                            "command_id": cmd_id,
                            "fencing_token": fence,
                            "step_key": step_key,
                            "kind": kind,
                            "params_sha256": params_sha256,
                            "finished_at": chrono::Utc::now().timestamp(),
                            "success": outcome.is_ok(),
                            "error": outcome.as_ref().err().map(|e| e.to_string()),
                            "result": outcome.as_ref().ok().and_then(|value| value.clone()),
                        });
                        if let Err(marker_error) = write_private_file(&marker_path, finished_marker.to_string().as_bytes()) {
                            anyhow::bail!("command outcome cannot be durably recorded; refusing to acknowledge: {marker_error}");
                        }

                        let ack_url = format!("{}/api/v1/agent/commands/{cmd_id}/ack", cp_url.trim_end_matches('/'));
                        let (state, err_class, error, result) = match &outcome {
                            Ok(res) => ("acked", None, None, res.clone()),
                            Err(e) => ("failed", Some("needs_operator"), Some(e.to_string()), None),
                        };
                        let ack_body = serde_json::json!({
                            "fencing_token": fence,
                            "state": state,
                            "error_class": err_class,
                            "error": error,
                            "result": result,
                        });
                        let ack_response = with_agent_session(
                            cmd_client.post(&ack_url).header("Authorization", format!("Bearer {token}")),
                            session,
                        ).json(&ack_body).send().await?;
                        if ack_response.status() == reqwest::StatusCode::CONFLICT {
                            warn!(command_id = %cmd_id, "control plane rejected stale command acknowledgement");
                        } else if !ack_response.status().is_success() {
                            anyhow::bail!("control plane rejected command acknowledgement with status {}", ack_response.status());
                        }
                    }
                }
            }
            Ok(resp) if resp.status() == reqwest::StatusCode::UNAUTHORIZED => {
                warn!("agent credential revoked or invalid (401); exiting");
                break;
            }
            Ok(resp) if resp.status() == reqwest::StatusCode::CONFLICT => {
                anyhow::bail!("control plane rejected a stale agent instance lease; refusing to continue");
            }
            Ok(resp) if resp.status() == reqwest::StatusCode::UPGRADE_REQUIRED => {
                anyhow::bail!("agent protocol is incompatible; refusing to continue command execution");
            }
            Ok(_) => {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
            Err(e) => {
                tracing::debug!(error = %e, "poll connection error");
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        }
    }

    // Stop heartbeat before releasing the session. On an early `?` exit the
    // lease naturally expires; no async action is attempted from Drop.
    drop(_heartbeat_task);
    let release_url = format!("{}/api/v1/agent/session/release", cp_url.trim_end_matches('/'));
    let release = with_agent_session(
        cmd_client.post(&release_url).header("Authorization", format!("Bearer {token}")),
        session,
    ).send().await;
    if !matches!(release, Ok(ref response) if response.status().is_success()) {
        warn!("agent session release was not confirmed; the server lease will expire automatically");
    }
    // `_process_lock` is released by the kernel when this function returns.
    Ok(())
}

async fn execute_agent_command(cmd: &serde_json::Value) -> Result<Option<serde_json::Value>> {
    // Only typed, bounded operations implemented by the worker RuntimePort are
    // enabled. Deploy and rollback remain fail-closed until their complete
    // health/proxy/compensation workflow is integrated.
    crate::agent_executor::execute_agent_command(cmd).await
}

fn parse_config_field(toml: &str, field: &str) -> Option<String> {
    for line in toml.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix(field) {
            let rest = rest.trim_start();
            if let Some(val) = rest.strip_prefix('=') {
                let v = val.trim().trim_matches('"');
                return Some(v.to_string());
            }
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq)]
enum MarkerAck {
    Ambiguous,
    Finished { success: bool, error: Option<String>, result: Option<serde_json::Value> },
}

#[derive(Debug, Clone, PartialEq)]
struct RecoveredMarker {
    command_id: uuid::Uuid,
    fencing_token: i64,
    step_key: String,
    kind: Option<String>,
    params_sha256: Option<String>,
    ack: MarkerAck,
}

fn recover_in_flight_markers(markers_dir: &Path) -> Result<Vec<RecoveredMarker>> {
    let home = ensure_private_agent_home()?;
    let marker_meta = std::fs::symlink_metadata(markers_dir)?;
    if !marker_meta.file_type().is_dir() || !std::fs::canonicalize(markers_dir)?.starts_with(std::fs::canonicalize(home)?) {
        anyhow::bail!("execution marker directory is outside the private agent home or is not a real directory");
    }
    let mut pending = Vec::new();
    for entry in std::fs::read_dir(markers_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "json") {
            let metadata = std::fs::symlink_metadata(&path)?;
            if !metadata.file_type().is_file() {
                anyhow::bail!("execution marker {} is not a regular file", path.display());
            }
            check_secure_token_permissions(&path)?;
            let content = std::fs::read_to_string(&path)?;
            let mut value = serde_json::from_str::<serde_json::Value>(&content)
                .map_err(|e| anyhow::anyhow!("execution marker {} is corrupt: {e}", path.display()))?;
            let phase = value.get("phase").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let ack = match phase.as_str() {
                "started" | "ambiguous_pending_ack" => {
                    if phase == "started" {
                        value["phase"] = serde_json::json!("ambiguous_pending_ack");
                        value["error"] = serde_json::json!("interrupted by agent restart; effect may have landed");
                        write_private_file(&path, value.to_string().as_bytes())?;
                    }
                    MarkerAck::Ambiguous
                }
                "finished" => MarkerAck::Finished {
                    success: value.get("success").and_then(|v| v.as_bool()).unwrap_or(false),
                    error: value.get("error").and_then(|v| v.as_str()).map(str::to_string),
                    result: value.get("result").cloned().filter(|v| !v.is_null()),
                },
                // These phases are terminal local receipts. We still retain the
                // files for audit, but never replay their acknowledgements.
                "ambiguous_acked" | "ambiguous_stale" | "finished_acked" | "ack_confirmed" | "remote_terminal" => continue,
                // Unknown phases must not be silently treated as completed.
                other => anyhow::bail!("execution marker {} has unsupported phase `{other}`", path.display()),
            };
            let id_text = value.get("command_id").and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("execution marker {} lacks command_id", path.display()))?;
            let id = uuid::Uuid::parse_str(id_text)
                .map_err(|_| anyhow::anyhow!("execution marker {} has invalid command_id", path.display()))?;
            let expected_name = format!("{id}.json");
            if path.file_name().and_then(|n| n.to_str()) != Some(expected_name.as_str()) {
                anyhow::bail!("execution marker filename does not match its command UUID");
            }
            let fence = value.get("fencing_token").and_then(|v| v.as_i64())
                .filter(|v| *v >= 0)
                .ok_or_else(|| anyhow::anyhow!("execution marker {} has invalid fencing token", path.display()))?;
            let step_key = value.get("step_key").and_then(|v| v.as_str()).unwrap_or("legacy").to_string();
            sovereign_core::domain::validate_command_step_key(&step_key)
                .map_err(|reason| anyhow::anyhow!("execution marker {} has invalid step_key: {reason}", path.display()))?;
            let kind = value.get("kind").and_then(|v| v.as_str()).map(str::to_string);
            let params_sha256 = value.get("params_sha256").and_then(|v| v.as_str()).map(str::to_string);
            if step_key != "legacy" {
                if kind.as_deref().map_or(true, str::is_empty) {
                    anyhow::bail!("non-legacy execution marker {} lacks command kind", path.display());
                }
                let digest = params_sha256.as_deref().unwrap_or("");
                if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)) {
                    anyhow::bail!("non-legacy execution marker {} has an invalid parameter digest", path.display());
                }
            }
            pending.push(RecoveredMarker { command_id: id, fencing_token: fence, step_key, kind, params_sha256, ack });
        }
    }
    pending.sort_by_key(|item| item.command_id);
    Ok(pending)
}

fn validate_recovered_command_identity(remote: &serde_json::Value, item: &RecoveredMarker) -> Result<()> {
    let remote_id = remote.get("id").and_then(|value| value.as_str())
        .and_then(|value| uuid::Uuid::parse_str(value).ok())
        .ok_or_else(|| anyhow::anyhow!("control plane returned an invalid command identity"))?;
    if remote_id != item.command_id {
        anyhow::bail!("control-plane command ID does not match the recovered local marker");
    }
    let remote_step_key = remote.get("step_key").and_then(|value| value.as_str()).unwrap_or("legacy");
    if remote_step_key != item.step_key {
        anyhow::bail!("control-plane step_key does not match the recovered local marker");
    }
    if let Some(expected_kind) = item.kind.as_deref() {
        if remote.get("kind").and_then(|value| value.as_str()) != Some(expected_kind) {
            anyhow::bail!("control-plane command kind does not match the recovered local marker");
        }
    }
    if let Some(expected_digest) = item.params_sha256.as_deref() {
        let params_json = remote.get("params_json").and_then(|value| value.as_str())
            .ok_or_else(|| anyhow::anyhow!("control-plane command is missing params_json"))?;
        use sha2::Digest;
        let actual_digest = hex::encode(sha2::Sha256::digest(params_json.as_bytes()));
        if actual_digest != expected_digest {
            anyhow::bail!("control-plane command parameters do not match the recovered local marker");
        }
    }
    Ok(())
}

async fn acknowledge_recovered_markers(
    client: &reqwest::Client,
    control_plane_url: &str,
    token: &str,
    markers_dir: &Path,
    recovered: Vec<RecoveredMarker>,
    session: AgentSession,
) -> Result<()> {
    for item in recovered {
        let command_id = item.command_id;
        let command_url = format!("{}/api/v1/agent/commands/{command_id}", control_plane_url.trim_end_matches('/'));
        let inspection = with_agent_session(
            client.get(&command_url).header("Authorization", format!("Bearer {token}")),
            session,
        ).send().await?;
        if inspection.status() == reqwest::StatusCode::UNAUTHORIZED {
            anyhow::bail!("agent credential was rejected while inspecting command {command_id}");
        }
        if inspection.status() == reqwest::StatusCode::NOT_FOUND {
            anyhow::bail!("control plane no longer recognizes command {command_id}; preserving local marker for operator review");
        }
        if !inspection.status().is_success() {
            anyhow::bail!("could not inspect command {command_id}: HTTP {}", inspection.status());
        }
        let remote: serde_json::Value = inspection.json().await?;
        validate_recovered_command_identity(&remote, &item)?;
        let remote_fence = remote.get("fencing_token").and_then(|v| v.as_i64());
        if remote_fence != Some(item.fencing_token) {
            mark_recovered_marker(markers_dir, command_id, "ambiguous_stale", Some("remote fencing token differs"))?;
            continue;
        }
        let remote_state = remote.get("state").and_then(|v| v.as_str()).unwrap_or("");
        if matches!(remote_state, "acked" | "failed" | "expired") {
            mark_recovered_marker(markers_dir, command_id, "ack_confirmed", Some(remote_state))?;
            continue;
        }
        if !matches!(remote_state, "pending" | "dispatched") {
            anyhow::bail!("command {command_id} has unsupported remote state `{remote_state}`");
        }

        let (state, error_class, error, result) = match item.ack {
            MarkerAck::Ambiguous => (
                "failed",
                Some("ambiguous"),
                Some("agent restarted while command was in flight; effect may have landed".to_string()),
                None,
            ),
            MarkerAck::Finished { success: true, error: _, result } => ("acked", None, None, result),
            MarkerAck::Finished { success: false, error, result: _ } => (
                "failed",
                Some("needs_operator"),
                Some(error.unwrap_or_else(|| "command finished without a successful result".to_string())),
                None,
            ),
        };
        let ack_url = format!("{command_url}/ack");
        let response = with_agent_session(
            client.post(&ack_url).header("Authorization", format!("Bearer {token}")),
            session,
        ).json(&serde_json::json!({
                "fencing_token": item.fencing_token,
                "state": state,
                "error_class": error_class,
                "error": error,
                "result": result,
            }))
            .send()
            .await?;
        let phase = if response.status().is_success() {
            if state == "failed" && error_class == Some("ambiguous") { "ambiguous_acked" } else { "finished_acked" }
        } else if response.status() == reqwest::StatusCode::CONFLICT {
            "ambiguous_stale"
        } else if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            anyhow::bail!("agent credential was rejected while acknowledging command {command_id}");
        } else {
            anyhow::bail!("could not persist recovered command acknowledgement {command_id}: HTTP {}", response.status());
        };
        mark_recovered_marker(markers_dir, command_id, phase, None)?;
    }
    Ok(())
}

fn mark_recovered_marker(markers_dir: &Path, command_id: uuid::Uuid, phase: &str, note: Option<&str>) -> Result<()> {
    let path = markers_dir.join(format!("{command_id}.json"));
    let meta = std::fs::symlink_metadata(&path)?;
    if !meta.file_type().is_file() {
        anyhow::bail!("execution marker is not a regular file");
    }
    check_secure_token_permissions(&path)?;
    let mut marker = serde_json::from_slice::<serde_json::Value>(&std::fs::read(&path)?)?;
    marker["phase"] = serde_json::json!(phase);
    if let Some(note) = note { marker["recovery_note"] = serde_json::json!(note); }
    write_private_file(&path, marker.to_string().as_bytes())
}

/// A polled command is only a delivery hint. Before an external effect, the
/// control plane must re-authorize the exact command against the current agent
/// session epoch, command state, and job fence. This function then compares the
/// response against the immutable command originally polled.
fn validate_pre_effect_command(
    remote: &serde_json::Value,
    expected: &serde_json::Value,
    expected_server_id: uuid::Uuid,
) -> Result<()> {
    let field = |value: &serde_json::Value, name: &str| {
        value.get(name).and_then(serde_json::Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("command preflight is missing string field `{name}`"))
    };
    let expected_id = field(expected, "id")?;
    let remote_id = field(remote, "id")?;
    if uuid::Uuid::parse_str(remote_id)? != uuid::Uuid::parse_str(expected_id)? {
        anyhow::bail!("command preflight returned a different command ID");
    }
    if uuid::Uuid::parse_str(field(remote, "server_id")?)? != expected_server_id {
        anyhow::bail!("command preflight returned a command for a different server");
    }
    if field(remote, "state")? != "dispatched" {
        anyhow::bail!("command is no longer in the dispatched state");
    }
    let expected_fence = expected.get("fencing_token").and_then(serde_json::Value::as_i64)
        .ok_or_else(|| anyhow::anyhow!("polled command has an invalid fencing token"))?;
    if remote.get("fencing_token").and_then(serde_json::Value::as_i64) != Some(expected_fence) {
        anyhow::bail!("command preflight returned a different job fencing token");
    }
    if field(remote, "job_id")? != field(expected, "job_id")? {
        anyhow::bail!("command preflight returned a different job ID");
    }
    let expected_step = expected.get("step_key").and_then(serde_json::Value::as_str).unwrap_or("legacy");
    let remote_step = remote.get("step_key").and_then(serde_json::Value::as_str).unwrap_or("legacy");
    if remote_step != expected_step {
        anyhow::bail!("command preflight returned a different workflow step");
    }
    if field(remote, "kind")? != field(expected, "kind")? {
        anyhow::bail!("command preflight returned a different command kind");
    }
    let expected_params = field(expected, "params_json")?;
    let remote_params = field(remote, "params_json")?;
    use sha2::Digest;
    let expected_digest = sha2::Sha256::digest(expected_params.as_bytes());
    let remote_digest = sha2::Sha256::digest(remote_params.as_bytes());
    if expected_digest.as_slice() != remote_digest.as_slice() {
        anyhow::bail!("command preflight returned different effect parameters");
    }
    Ok(())
}

/// Persist the highest job-attempt fence observed by this target agent.
///
/// This is deliberately keyed by job rather than described as a global
/// resource fence: the current JobPort token is monotonic per job attempt, not
/// across unrelated jobs. The agent process lock serializes writers for one
/// agent home. A later attempt for the same job advances the durable token;
/// an older attempt is rejected even after an agent restart. A production
/// multi-daemon deployment still needs the P21.05 shared resource token and
/// enforcement in every external side-effect system.
fn advance_local_job_fence(server_id: uuid::Uuid, job_id: uuid::Uuid, token: i64) -> Result<()> {
    if server_id.is_nil() || job_id.is_nil() || token < 0 {
        anyhow::bail!("local job fence requires non-nil server/job IDs and a non-negative token");
    }
    let home = ensure_private_agent_home()?;
    let directory = home.join("fences");
    std::fs::create_dir_all(&directory)?;
    let metadata = std::fs::symlink_metadata(&directory)?;
    if !metadata.file_type().is_dir() {
        anyhow::bail!("agent fence directory must be a real directory");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if metadata.uid() != nix::unistd::geteuid().as_raw() {
            anyhow::bail!("agent fence directory is not owned by the effective agent user");
        }
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))?;
    }
    let canonical_home = std::fs::canonicalize(&home)?;
    let canonical_directory = std::fs::canonicalize(&directory)?;
    if !canonical_directory.starts_with(&canonical_home) {
        anyhow::bail!("agent fence directory escaped private agent home");
    }

    let path = directory.join(format!("{job_id}.json"));
    let existing = match std::fs::symlink_metadata(&path) {
        Ok(meta) => {
            if !meta.file_type().is_file() || meta.len() > 4096 {
                anyhow::bail!("local job fence must be a bounded regular file");
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if meta.uid() != nix::unistd::geteuid().as_raw() {
                    anyhow::bail!("local job fence is not owned by the effective agent user");
                }
            }
            check_secure_token_permissions(&path)?;
            let value: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
            let stored_server = value.get("server_id").and_then(serde_json::Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("local job fence has no server identity"))?;
            let stored_job = value.get("job_id").and_then(serde_json::Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("local job fence has no job identity"))?;
            if uuid::Uuid::parse_str(stored_server)? != server_id || uuid::Uuid::parse_str(stored_job)? != job_id
                || value.get("schema").and_then(serde_json::Value::as_str) != Some("sovereign-agent-job-fence/1") {
                anyhow::bail!("local job fence identity or schema mismatch; refusing execution");
            }
            Some(value.get("highest_token").and_then(serde_json::Value::as_i64)
                .filter(|stored| *stored >= 0)
                .ok_or_else(|| anyhow::anyhow!("local job fence token is invalid"))?)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    if existing.is_some_and(|highest| token < highest) {
        anyhow::bail!("stale job attempt fence {token}; target has already accepted a higher fence {}", existing.unwrap_or_default());
    }
    if existing == Some(token) {
        return Ok(());
    }
    let record = serde_json::json!({
        "schema": "sovereign-agent-job-fence/1",
        "server_id": server_id,
        "job_id": job_id,
        "highest_token": token,
    });
    write_private_file(&path, record.to_string().as_bytes())?;
    check_secure_token_permissions(&path)?;
    Ok(())
}

/// Remove only a command marker that is known not to have crossed the effect
/// boundary. Called only before `execute_agent_command`; never use this for a
/// marker after an external call has been attempted.
fn remove_unstarted_marker(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
        Ok(metadata) if !metadata.file_type().is_file() => anyhow::bail!("unstarted command marker is not a regular file"),
        Ok(_) => {}
    }
    check_secure_token_permissions(path)?;
    std::fs::remove_file(path)?;
    if let Some(parent) = path.parent() {
        std::fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

/// Result of `enroll`. Returned to the CLI for printing.
#[derive(Debug, Clone)]
pub struct EnrollResult {
    pub agent_home: PathBuf,
    pub token_path: PathBuf,
    pub config_path: PathBuf,
    pub server_id: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_home_respects_env() {
        let _guard = crate::test_support::env_lock_sync();
        let prev = std::env::var("SOVEREIGN_AGENT_HOME").ok();
        std::env::set_var("SOVEREIGN_AGENT_HOME", "/tmp/sovereign-agent-test");
        assert_eq!(agent_home(), PathBuf::from("/tmp/sovereign-agent-test"));
        match prev {
            Some(v) => std::env::set_var("SOVEREIGN_AGENT_HOME", v),
            None => std::env::remove_var("SOVEREIGN_AGENT_HOME"),
        }
    }

    #[test]
    fn control_plane_url_requires_tls_outside_loopback() {
        assert!(validate_control_plane_url("https://fleet.example.test").is_ok());
        assert!(validate_control_plane_url("http://127.0.0.1:7878").is_ok());
        assert!(validate_control_plane_url("http://localhost:7878").is_ok());
        assert!(validate_control_plane_url("http://198.51.100.10:7878").is_err());
        assert!(validate_control_plane_url("https://user:secret@fleet.example.test").is_err());
        assert!(validate_control_plane_url("https://fleet.example.test/prefix").is_err());
    }

    #[test]
    fn initial_execution_marker_is_exclusive_and_never_overwrites_existing_receipt() {
        let _guard = crate::test_support::env_lock_sync();
        let prev = std::env::var_os("SOVEREIGN_AGENT_HOME");
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("SOVEREIGN_AGENT_HOME", dir.path());
        let home = ensure_private_agent_home().unwrap();
        use std::os::unix::fs::PermissionsExt;
        let markers = home.join("executed");
        std::fs::create_dir_all(&markers).unwrap();
        std::fs::set_permissions(&markers, std::fs::Permissions::from_mode(0o700)).unwrap();
        let marker = markers.join("00000000-0000-4000-8000-000000000001.json");
        create_private_file_exclusive(&marker, br#"{"phase":"started"}"#).unwrap();
        let second = create_private_file_exclusive(&marker, br#"{"phase":"started-again"}"#).unwrap_err();
        assert_eq!(second.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&marker).unwrap(), br#"{"phase":"started"}"#);
        check_secure_token_permissions(&marker).unwrap();
        match prev {
            Some(v) => std::env::set_var("SOVEREIGN_AGENT_HOME", v),
            None => std::env::remove_var("SOVEREIGN_AGENT_HOME"),
        }
    }

    #[test]
    fn private_marker_files_can_be_written_under_private_subdirectory() {
        let _guard = crate::test_support::env_lock_sync();
        let prev = std::env::var_os("SOVEREIGN_AGENT_HOME");
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("SOVEREIGN_AGENT_HOME", dir.path());
        let home = ensure_private_agent_home().unwrap();
        let markers = home.join("executed");
        std::fs::create_dir_all(&markers).unwrap();
        let marker = markers.join("00000000-0000-4000-8000-000000000001.json");
        write_private_file(&marker, br#"{"phase":"started"}"#).unwrap();
        check_secure_token_permissions(&marker).unwrap();
        assert!(marker.exists());
        match prev {
            Some(v) => std::env::set_var("SOVEREIGN_AGENT_HOME", v),
            None => std::env::remove_var("SOVEREIGN_AGENT_HOME"),
        }
    }

    #[test]
    fn local_job_fence_is_monotonic_durable_and_identity_bound() {
        let _guard = crate::test_support::env_lock_sync();
        let previous = std::env::var_os("SOVEREIGN_AGENT_HOME");
        let temp = tempfile::tempdir().unwrap();
        std::env::set_var("SOVEREIGN_AGENT_HOME", temp.path());
        let server_id = uuid::Uuid::new_v4();
        let job_id = uuid::Uuid::new_v4();

        // Zero is retained as a valid legacy command fence for protocol
        // compatibility; newer attempts still advance monotonically.
        advance_local_job_fence(server_id, job_id, 0).unwrap();
        advance_local_job_fence(server_id, job_id, 4).unwrap();
        // Same attempt may execute multiple stable workflow steps.
        advance_local_job_fence(server_id, job_id, 4).unwrap();
        assert!(advance_local_job_fence(server_id, job_id, 3).is_err());
        advance_local_job_fence(server_id, job_id, 5).unwrap();
        assert!(advance_local_job_fence(uuid::Uuid::new_v4(), job_id, 6).is_err());

        let path = agent_home().join("fences").join(format!("{job_id}.json"));
        let persisted: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(persisted["highest_token"], 5);
        check_secure_token_permissions(&path).unwrap();

        match previous {
            Some(value) => std::env::set_var("SOVEREIGN_AGENT_HOME", value),
            None => std::env::remove_var("SOVEREIGN_AGENT_HOME"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn local_job_fence_rejects_symlink_and_malformed_state() {
        use std::os::unix::fs::symlink;
        let _guard = crate::test_support::env_lock_sync();
        let previous = std::env::var_os("SOVEREIGN_AGENT_HOME");
        let temp = tempfile::tempdir().unwrap();
        std::env::set_var("SOVEREIGN_AGENT_HOME", temp.path());
        let server_id = uuid::Uuid::new_v4();
        let job_id = uuid::Uuid::new_v4();
        let home = ensure_private_agent_home().unwrap();
        let directory = home.join("fences");
        std::fs::create_dir_all(&directory).unwrap();
        let target = home.join("attacker-controlled.json");
        write_private_file(&target, br#"{}"#).unwrap();
        let fence = directory.join(format!("{job_id}.json"));
        symlink(&target, &fence).unwrap();
        assert!(advance_local_job_fence(server_id, job_id, 1).is_err());

        match previous {
            Some(value) => std::env::set_var("SOVEREIGN_AGENT_HOME", value),
            None => std::env::remove_var("SOVEREIGN_AGENT_HOME"),
        }
    }

    #[test]
    fn interrupted_marker_is_durably_queued_for_ambiguous_ack() {
        let _guard = crate::test_support::env_lock_sync();
        let prev = std::env::var_os("SOVEREIGN_AGENT_HOME");
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("SOVEREIGN_AGENT_HOME", dir.path());
        let home = ensure_private_agent_home().unwrap();
        let markers = home.join("executed");
        std::fs::create_dir_all(&markers).unwrap();
        let command_id = uuid::Uuid::new_v4();
        let marker_path = markers.join(format!("{command_id}.json"));
        let marker = serde_json::json!({
            "phase": "started",
            "command_id": command_id.to_string(),
            "fencing_token": 0,
            "started_at": 100,
        });
        write_private_file(&marker_path, marker.to_string().as_bytes()).unwrap();

        let pending = recover_in_flight_markers(&markers).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].command_id, command_id);
        assert_eq!(pending[0].fencing_token, 0);
        assert_eq!(pending[0].ack, MarkerAck::Ambiguous);
        let persisted: serde_json::Value = serde_json::from_slice(&std::fs::read(&marker_path).unwrap()).unwrap();
        assert_eq!(persisted["phase"], "ambiguous_pending_ack");

        // A retry after a lost network response must keep the ack pending.
        assert_eq!(recover_in_flight_markers(&markers).unwrap(), pending);
        match prev {
            Some(v) => std::env::set_var("SOVEREIGN_AGENT_HOME", v),
            None => std::env::remove_var("SOVEREIGN_AGENT_HOME"),
        }
    }

    #[test]
    fn finished_marker_retains_acknowledgement_result_for_recovery() {
        let _guard = crate::test_support::env_lock_sync();
        let prev = std::env::var_os("SOVEREIGN_AGENT_HOME");
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("SOVEREIGN_AGENT_HOME", dir.path());
        let home = ensure_private_agent_home().unwrap();
        let markers = home.join("executed");
        std::fs::create_dir_all(&markers).unwrap();
        let command_id = uuid::Uuid::new_v4();
        let marker_path = markers.join(format!("{command_id}.json"));
        let params_json = r#"{"image":"registry.example/app@sha256:abc"}"#;
        use sha2::Digest;
        let params_sha256 = hex::encode(sha2::Sha256::digest(params_json.as_bytes()));
        let marker = serde_json::json!({
            "phase": "finished",
            "command_id": command_id.to_string(),
            "fencing_token": 7,
            "step_key": "image-pull",
            "kind": "deploy.image_pull",
            "params_sha256": params_sha256,
            "success": true,
            "result": {"container_id": "abc123"},
        });
        write_private_file(&marker_path, marker.to_string().as_bytes()).unwrap();
        let pending = recover_in_flight_markers(&markers).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].step_key, "image-pull");
        assert_eq!(pending[0].kind.as_deref(), Some("deploy.image_pull"));
        assert_eq!(pending[0].params_sha256.as_deref(), Some(params_sha256.as_str()));
        assert_eq!(pending[0].ack, MarkerAck::Finished {
            success: true,
            error: None,
            result: Some(serde_json::json!({"container_id":"abc123"})),
        });
        match prev {
            Some(v) => std::env::set_var("SOVEREIGN_AGENT_HOME", v),
            None => std::env::remove_var("SOVEREIGN_AGENT_HOME"),
        }
    }

    #[test]
    fn undrain_removes_only_a_private_regular_marker() {
        let _guard = crate::test_support::env_lock_sync();
        let prev = std::env::var_os("SOVEREIGN_AGENT_HOME");
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("SOVEREIGN_AGENT_HOME", dir.path());
        drain().unwrap();
        assert!(is_draining());
        undrain().unwrap();
        assert!(!is_draining());
        match prev {
            Some(v) => std::env::set_var("SOVEREIGN_AGENT_HOME", v),
            None => std::env::remove_var("SOVEREIGN_AGENT_HOME"),
        }
    }

    #[test]
    fn missing_drain_marker_means_not_draining() {
        let _guard = crate::test_support::env_lock_sync();
        let prev = std::env::var_os("SOVEREIGN_AGENT_HOME");
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("SOVEREIGN_AGENT_HOME", dir.path());
        assert!(!is_draining());
        match prev {
            Some(v) => std::env::set_var("SOVEREIGN_AGENT_HOME", v),
            None => std::env::remove_var("SOVEREIGN_AGENT_HOME"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn undrain_rejects_a_symlink_drain_marker() {
        let _guard = crate::test_support::env_lock_sync();
        let prev = std::env::var_os("SOVEREIGN_AGENT_HOME");
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("SOVEREIGN_AGENT_HOME", dir.path());
        let home = ensure_private_agent_home().unwrap();
        let target = home.join("target");
        write_private_file(&target, b"not a drain marker").unwrap();
        std::os::unix::fs::symlink(&target, home.join(".draining")).unwrap();
        assert!(undrain().is_err());
        assert!(home.join(".draining").exists());
        match prev {
            Some(v) => std::env::set_var("SOVEREIGN_AGENT_HOME", v),
            None => std::env::remove_var("SOVEREIGN_AGENT_HOME"),
        }
    }

    #[test]
    fn pre_effect_command_requires_current_session_job_fence_and_identical_payload() {
        let command_id = uuid::Uuid::new_v4();
        let server_id = uuid::Uuid::new_v4();
        let job_id = uuid::Uuid::new_v4();
        let command = serde_json::json!({
            "id": command_id.to_string(),
            "server_id": server_id.to_string(),
            "job_id": job_id.to_string(),
            "fencing_token": 9,
            "step_key": "container-start",
            "kind": "deploy.container_start",
            "params_json": r#"{"container_id":"abc123"}"#,
            "state": "dispatched"
        });
        assert!(validate_pre_effect_command(&command, &command, server_id).is_ok());

        let mut stale_state = command.clone();
        stale_state["state"] = serde_json::json!("acked");
        assert!(validate_pre_effect_command(&stale_state, &command, server_id).is_err());

        let mut stale_fence = command.clone();
        stale_fence["fencing_token"] = serde_json::json!(8);
        assert!(validate_pre_effect_command(&stale_fence, &command, server_id).is_err());

        let mut wrong_server = command.clone();
        wrong_server["server_id"] = serde_json::json!(uuid::Uuid::new_v4().to_string());
        assert!(validate_pre_effect_command(&wrong_server, &command, server_id).is_err());

        let mut changed_payload = command.clone();
        changed_payload["params_json"] = serde_json::json!(r#"{"container_id":"other"}"#);
        assert!(validate_pre_effect_command(&changed_payload, &command, server_id).is_err());
    }

    #[test]
    fn recovered_command_must_match_remote_step_kind_and_parameter_digest() {
        let params_json = r#"{"image":"registry.example/app@sha256:abc"}"#;
        use sha2::Digest;
        let digest = hex::encode(sha2::Sha256::digest(params_json.as_bytes()));
        let recovered = RecoveredMarker {
            command_id: uuid::Uuid::new_v4(),
            fencing_token: 4,
            step_key: "image-pull".into(),
            kind: Some("deploy.image_pull".into()),
            params_sha256: Some(digest),
            ack: MarkerAck::Ambiguous,
        };
        let remote = serde_json::json!({
            "id": recovered.command_id.to_string(),
            "fencing_token": 4,
            "step_key": "image-pull",
            "kind": "deploy.image_pull",
            "params_json": params_json,
        });
        assert!(validate_recovered_command_identity(&remote, &recovered).is_ok());
        let mut wrong_step = remote.clone();
        wrong_step["step_key"] = serde_json::json!("container-create");
        assert!(validate_recovered_command_identity(&wrong_step, &recovered).is_err());
        let mut wrong_params = remote;
        wrong_params["params_json"] = serde_json::json!("{\"image\":\"registry.example/app@sha256:other\"}");
        assert!(validate_recovered_command_identity(&wrong_params, &recovered).is_err());
    }

    #[test]
    fn recovery_rejects_unknown_marker_phase() {
        let _guard = crate::test_support::env_lock_sync();
        let prev = std::env::var_os("SOVEREIGN_AGENT_HOME");
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("SOVEREIGN_AGENT_HOME", dir.path());
        let home = ensure_private_agent_home().unwrap();
        let markers = home.join("executed");
        std::fs::create_dir_all(&markers).unwrap();
        let id = uuid::Uuid::new_v4();
        let marker_path = markers.join(format!("{id}.json"));
        write_private_file(&marker_path, serde_json::json!({
            "phase": "mystery",
            "command_id": id.to_string(),
            "fencing_token": 1,
        }).to_string().as_bytes()).unwrap();
        assert!(recover_in_flight_markers(&markers).is_err());
        match prev {
            Some(v) => std::env::set_var("SOVEREIGN_AGENT_HOME", v),
            None => std::env::remove_var("SOVEREIGN_AGENT_HOME"),
        }
    }

    #[tokio::test]
    async fn enroll_writes_files_with_mock_cp() {
        let _guard = crate::test_support::env_lock().await;
        let prev = std::env::var_os("SOVEREIGN_AGENT_HOME");
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("SOVEREIGN_AGENT_HOME", dir.path());

        let app = axum::Router::new().route(
            "/api/v1/agent/enroll",
            axum::routing::post(|| async {
                axum::Json(serde_json::json!({
                    "server_id": "00000000-0000-4000-8000-000000000001",
                    "agent_token": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
                    "api_base": "/api/v1/agent",
                    "protocol": 1
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let cp_url = format!("http://{}", addr);
        let r = enroll(&cp_url, "enroll_token_xyz").await.unwrap();
        assert!(r.token_path.exists());
        assert!(r.config_path.exists());
        let token = std::fs::read_to_string(&r.token_path).unwrap();
        assert_eq!(token, "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA");
        let cfg = std::fs::read_to_string(&r.config_path).unwrap();
        assert!(cfg.contains(&addr.to_string()));
        assert!(cfg.contains("00000000-0000-4000-8000-000000000001"));

        match prev {
            Some(v) => std::env::set_var("SOVEREIGN_AGENT_HOME", v),
            None => std::env::remove_var("SOVEREIGN_AGENT_HOME"),
        }
    }

    #[tokio::test]
    async fn enroll_rejects_empty_token() {
        let _guard = crate::test_support::env_lock().await;
        let prev = std::env::var_os("SOVEREIGN_AGENT_HOME");
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("SOVEREIGN_AGENT_HOME", dir.path());
        let r = enroll("http://localhost:8443", "").await;
        assert!(r.is_err());
        match prev {
            Some(v) => std::env::set_var("SOVEREIGN_AGENT_HOME", v),
            None => std::env::remove_var("SOVEREIGN_AGENT_HOME"),
        }
    }

    #[tokio::test]
    async fn start_requires_token() {
        let _guard = crate::test_support::env_lock().await;
        let prev = std::env::var_os("SOVEREIGN_AGENT_HOME");
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("SOVEREIGN_AGENT_HOME", dir.path());
        let r = start().await;
        match prev {
            Some(v) => std::env::set_var("SOVEREIGN_AGENT_HOME", v),
            None => std::env::remove_var("SOVEREIGN_AGENT_HOME"),
        }
        assert!(r.is_err(), "start() should fail when no token file exists");
        let msg = r.unwrap_err().to_string();
        assert!(msg.contains("not enrolled"), "got: {msg}");
    }
}

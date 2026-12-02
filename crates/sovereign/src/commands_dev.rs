// `sovereign dev` — the inner developer loop without a daemon (Phase 14.2).
//
// Runs the application locally from app.yaml, injects secrets only into the
// child environment, probes the configured loopback health path, and restarts
// on meaningful source changes. It never calls the daemon, Docker, or Caddy.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use sovereign_core::error::AppError;
use sovereign_core::ports::StoragePort;
use sovereign_storage_sqlite::SqliteState;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tracing::{instrument, warn};

use crate::app_yaml::AppConfig;
use crate::cli::{Cli, Cmd};
use crate::commands::Dispatch;
use crate::commands_init::collect_framework_rows;
use crate::connect;
use crate::exit::AppExit;
use crate::output::{Envelope, Output};

const DEV_HEALTH_BUDGET: Duration = Duration::from_secs(5);
const DEV_HEALTH_REQUEST_TIMEOUT: Duration = Duration::from_millis(500);
const DEV_RESTART_DEBOUNCE: Duration = Duration::from_millis(300);
const DEV_CHILD_TERM_GRACE: Duration = Duration::from_secs(5);
const PROTECTED_ENV_KEYS: &[&str] = &["HOST", "PORT", "SOVEREIGN_DEV"];

#[derive(Clone)]
pub struct DevPlan {
    pub app_name: String,
    pub command: String,
    pub args: Vec<String>,
    pub port: u16,
    pub health_path: String,
    pub build_cmd: Option<String>,
    pub env: BTreeMap<String, String>,
    pub watch_roots: Vec<PathBuf>,
    pub ignored_dirs: Vec<&'static str>,
    pub warnings: Vec<String>,
    // Secret values are retained only in memory for output redaction.
    // This field is intentionally private and omitted by the Debug impl.
    redact_values: Vec<String>,
}

impl fmt::Debug for DevPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DevPlan")
            .field("app_name", &self.app_name)
            .field("command", &redact_text(&self.command, &self.redact_values))
            .field("args", &self.args.iter().map(|a| redact_text(a, &self.redact_values)).collect::<Vec<_>>())
            .field("port", &self.port)
            .field("health_path", &self.health_path)
            .field("build_cmd", &self.build_cmd.as_ref().map(|v| redact_text(v, &self.redact_values)))
            .field("environment_keys", &self.env_keys())
            .field("watch_roots", &self.watch_roots)
            .field("warnings", &self.warnings)
            .finish()
    }
}

impl DevPlan {
    /// Return environment names only; values can contain credentials.
    pub fn env_keys(&self) -> Vec<String> {
        self.env.keys().cloned().collect()
    }

    pub fn redacted_command(&self) -> String {
        let command = redact_text(&self.command, &self.redact_values);
        let args = self.args.iter().map(|a| redact_text(a, &self.redact_values)).collect::<Vec<_>>();
        if args.is_empty() { command } else { format!("{command} {}", args.join(" ")) }
    }
}

/// Resolve configuration before starting a build or child process. A locked or
/// absent vault does not prevent local development, but the omission is made
/// explicit and never silently treated as successful secret injection.
pub async fn resolve_dev_plan(
    dir: &Path,
    port_override: Option<u16>,
    no_secrets: bool,
    cmd_override: Option<String>,
    trailing_args: Vec<String>,
) -> Result<DevPlan, AppError> {
    let app_yaml_path = dir.join("app.yaml");
    if !app_yaml_path.is_file() {
        return Err(AppError::validation(
            "app.yaml not found in current directory. Run `sovereign init` first.",
        ));
    }

    let yaml_content = std::fs::read_to_string(&app_yaml_path)
        .map_err(|e| AppError::validation(format!("cannot read app.yaml: {e}")))?;
    let app_config: AppConfig = crate::app_yaml::validate(&yaml_content)
        .map_err(|errors| AppError::validation(format!("invalid app.yaml: {}", errors.join("; "))))?;

    let port = port_override.unwrap_or(if app_config.port == 0 {
        sovereign_core::domain::DEFAULT_APP_PORT
    } else {
        app_config.port
    });
    if port == 0 {
        return Err(AppError::validation("development port must be between 1 and 65535"));
    }

    let command = if let Some(value) = cmd_override {
        value
    } else if let Some(value) = app_config.run_cmd.as_ref() {
        value.clone()
    } else {
        let rows = collect_framework_rows();
        let matched = rows.iter().find(|row| {
            row.name.eq_ignore_ascii_case(&app_config.framework)
                || app_config.framework.to_lowercase().contains(&row.name.to_lowercase())
        });
        match matched {
            Some(row) if !row.run_cmd.trim().is_empty() => row.run_cmd.clone(),
            _ => return Err(AppError::validation(
                "no run command configured. Set `run_cmd` in app.yaml or pass `--cmd \"<command>\"`",
            )),
        }
    };
    if command.trim().is_empty() {
        return Err(AppError::validation("development command must not be empty"));
    }

    let health_path = normalize_health_path(&app_config.health_path)?;
    let mut env = BTreeMap::new();
    env.insert("HOST".to_string(), "127.0.0.1".to_string());
    env.insert("PORT".to_string(), port.to_string());
    env.insert("SOVEREIGN_DEV".to_string(), "1".to_string());

    let mut warnings = Vec::new();
    let mut redact_values = Vec::new();
    if !no_secrets {
        match load_secrets_for_app(&app_config.name).await {
            Ok(secrets) => {
                for (key, value) in secrets {
                    if !valid_env_key(&key) {
                        return Err(AppError::validation(format!(
                            "stored secret has invalid environment variable name `{key}`"
                        )));
                    }
                    if PROTECTED_ENV_KEYS.iter().any(|reserved| key.eq_ignore_ascii_case(reserved)) {
                        return Err(AppError::validation(format!(
                            "stored secret `{key}` cannot override a protected Sovereign development variable"
                        )));
                    }
                    if value.contains('\0') {
                        return Err(AppError::validation(format!(
                            "stored secret `{key}` contains a NUL byte and cannot be injected"
                        )));
                    }
                    if !value.is_empty() {
                        redact_values.push(value.clone());
                    }
                    env.insert(key, value);
                }
            }
            Err(_) => warnings.push(
                "app secrets were not loaded (app is unregistered or the vault is unavailable); the child environment is incomplete. Register the app and run `sovereign login` to unlock the vault before retrying.".to_string(),
            ),
        }
    }

    Ok(DevPlan {
        app_name: app_config.name,
        command,
        args: trailing_args,
        port,
        health_path,
        build_cmd: app_config.build_cmd,
        env,
        watch_roots: vec![dir.to_path_buf()],
        ignored_dirs: vec![".git", "target", "node_modules", ".venv", "dist", ".next"],
        warnings,
        redact_values,
    })
}

fn normalize_health_path(path: &str) -> Result<String, AppError> {
    let path = if path.trim().is_empty() { "/" } else { path.trim() };
    if !path.starts_with('/') || path.contains('\r') || path.contains('\n') {
        return Err(AppError::validation("app.yaml health_path must be an absolute URL path beginning with `/`"));
    }
    Ok(path.to_string())
}

fn valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    match chars.next() {
        Some(first) if first == '_' || first.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

fn redact_text(input: &str, values: &[String]) -> String {
    let mut output = input.to_string();
    // Longest first avoids replacing a short secret fragment before a longer one.
    let mut ordered = values.iter().filter(|value| !value.is_empty()).collect::<Vec<_>>();
    ordered.sort_by_key(|value| std::cmp::Reverse(value.len()));
    for value in ordered {
        output = output.replace(value, "[REDACTED]");
    }
    output
}

async fn load_secrets_for_app(app_name: &str) -> Result<Vec<(String, String)>, AppError> {
    let db_path = connect::default_db_path();
    let storage = SqliteState::open(&db_path).await?;
    let app = storage.get_app_by_name(app_name).await?
        .ok_or_else(|| AppError::not_found("registered app"))?;
    let secrets = connect::connect_secrets().await
        .ok_or_else(|| AppError::Unsupported("secret vault is unavailable or locked".to_string()))?;
    let app_state = sovereign_core::state::AppState {
        storage: Arc::new(storage),
        runtime: sovereign_core::state::no_runtime(),
        proxy: None,
        secrets: Some(secrets),
        backup: None,
        native: None,
        wake: Default::default(),
        db_path,
    };
    sovereign_core::use_cases::secret::env_for_deploy(&app_state, app.id).await
}

#[instrument(skip(out))]
pub async fn run(cli: &Cli, cmd: &Cmd, out: &Output) -> Dispatch {
    let (port_override, no_secrets, no_build, no_watch, cmd_override, trailing_args) = match cmd {
        Cmd::Dev { port, no_secrets, no_build, no_watch, cmd, args } => {
            (*port, *no_secrets, *no_build, *no_watch, cmd.clone(), args.clone())
        }
        _ => return Dispatch::Err(AppExit::Generic),
    };

    let cwd = match std::env::current_dir() {
        Ok(dir) => dir,
        Err(error) => return err(out, AppExit::Generic, &format!("failed to determine current directory: {error}")),
    };
    let plan = match resolve_dev_plan(&cwd, port_override, no_secrets, cmd_override, trailing_args).await {
        Ok(plan) => plan,
        Err(error) => return err(out, AppExit::Usage, &error.to_string()),
    };

    if cli.dry_run {
        let data = serde_json::json!({
            "app": plan.app_name,
            "command": plan.redacted_command(),
            "port": plan.port,
            "health_path": plan.health_path,
            "environment_keys": plan.env_keys(),
            "watch_roots": plan.watch_roots,
            "warnings": plan.warnings,
            "dry_run": true,
        });
        if out.format() == crate::output::Format::Text {
            let _ = out.text(&format!("would run: {}", plan.redacted_command()));
            let _ = out.text(&format!("port: {}", plan.port));
            let _ = out.text(&format!("environment keys: {:?}", plan.env_keys()));
            for warning in &plan.warnings { let _ = out.warn(warning); }
            let _ = out.text("(dry run: nothing was run)");
        } else {
            let _ = out.success(&Envelope::ok(data));
        }
        return Dispatch::Ok;
    }

    for warning in &plan.warnings { let _ = out.warn(warning); }
    if out.format() == crate::output::Format::Text {
        let _ = out.ok(&format!("sovereign dev: starting {} on http://127.0.0.1:{}", plan.app_name, plan.port));
    }

    let running = Arc::new(AtomicBool::new(true));
    let signal_state = running.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        signal_state.store(false, Ordering::SeqCst);
    });

    match dev_loop(plan, no_build, no_watch, running, out).await {
        Ok(()) => Dispatch::Ok,
        Err(error) => err(out, AppExit::Generic, &error.to_string()),
    }
}

async fn dev_loop(
    plan: DevPlan,
    no_build: bool,
    no_watch: bool,
    running: Arc<AtomicBool>,
    out: &Output,
) -> Result<(), AppError> {
    let (reload_tx, mut reload_rx) = tokio::sync::mpsc::channel::<()>(1);
    let watcher_failure = Arc::new(Mutex::new(None::<String>));
    let _watcher = if no_watch {
        None
    } else {
        let ignored = plan.ignored_dirs.clone();
        let event_tx = reload_tx.clone();
        let failure_slot = watcher_failure.clone();
        let event_running = running.clone();
        let mut watcher = RecommendedWatcher::new(
            move |result: Result<Event, notify::Error>| match result {
                Ok(event) => {
                    let relevant = event.paths.iter().any(|path| !is_ignored_path(path, &ignored));
                    if relevant { let _ = event_tx.try_send(()); }
                }
                Err(error) => {
                    let detail = format!("development file watcher reported an error: {error}");
                    warn!(error = %error, "development file watcher reported an error");
                    eprintln!("sovereign dev: {detail}");
                    if let Ok(mut failure) = failure_slot.lock() {
                        *failure = Some(detail);
                    }
                    // A watcher that cannot report changes is not a functioning
                    // dev loop. Stop the child and fail the command rather than
                    // pretending hot reload remains active.
                    event_running.store(false, Ordering::SeqCst);
                }
            },
            notify::Config::default(),
        ).map_err(|error| AppError::Upstream(format!("failed to initialize file watcher: {error}")))?;

        for root in &plan.watch_roots {
            watcher.watch(root, RecursiveMode::Recursive)
                .map_err(|error| AppError::Upstream(format!("failed to watch {}: {error}", root.display())))?;
        }
        Some(watcher)
    };

    'restart: loop {
        if !running.load(Ordering::SeqCst) { break; }

        if !no_build {
            if let Some(build_cmd) = plan.build_cmd.as_deref().filter(|cmd| !cmd.trim().is_empty()) {
                let _ = out.text("running app build step...");
                match run_shell_command(build_cmd, &plan.env, &plan.redact_values, &running).await? {
                    Some(status) if status.success() => {}
                    Some(status) => {
                        let _ = out.err(&format!("build step exited with {status}"));
                        if no_watch { return Err(AppError::Upstream("build command failed".to_string())); }
                        if !wait_for_reload_or_shutdown(&mut reload_rx, &running).await { return watcher_failure_result(&watcher_failure); }
                        continue 'restart;
                    }
                    None => break,
                }
            }
        }
        if !running.load(Ordering::SeqCst) { break; }

        let mut child = spawn_child_process(&plan.command, &plan.args, &plan.env)?;
        let pid = child.id();
        let stderr_lines = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
        stream_child_output(child.stdout.take(), child.stderr.take(), plan.redact_values.clone(), stderr_lines.clone());

        let health_plan = plan.clone();
        let mut health_task = tokio::spawn(async move {
            wait_for_local_health(health_plan.port, &health_plan.health_path, DEV_HEALTH_BUDGET).await
        });
        let mut health_reported = false;

        loop {
            tokio::select! {
                health = &mut health_task, if !health_reported => {
                    health_reported = true;
                    match health {
                        Ok(Ok(status)) => { let _ = out.ok(&format!("local health check passed ({status})")); }
                        Ok(Err(reason)) => { let _ = out.warn(&format!("local health check did not pass within 5s: {reason}")); }
                        Err(error) => { let _ = out.warn(&format!("local health probe task failed: {error}")); }
                    }
                }
                _ = reload_rx.recv(), if !no_watch => {
                    let _ = out.text("file change detected; restarting development process...");
                    tokio::time::sleep(DEV_RESTART_DEBOUNCE).await;
                    while reload_rx.try_recv().is_ok() {}
                    health_task.abort();
                    terminate_child(child).await;
                    continue 'restart;
                }
                status = child.wait() => {
                    health_task.abort();
                    let status = status.map_err(|error| AppError::Upstream(format!("failed waiting for development process: {error}")))?;
                    // Always reap any descendants still in this process group.
                    cleanup_process_group(pid).await;
                    if !status.success() {
                        let captured = stderr_lines.lock().await;
                        let hint = diagnose_failure(&captured, plan.port);
                        if let Some(hint) = hint { let _ = out.warn(&format!("hint: {hint}")); }
                        return Err(AppError::Upstream(format!("development process exited with {status}")));
                    }
                    if no_watch { return Ok(()); }
                    // Keep the watcher alive; a later source change starts a fresh process.
                    if !wait_for_reload_or_shutdown(&mut reload_rx, &running).await { return watcher_failure_result(&watcher_failure); }
                    continue 'restart;
                }
                _ = wait_for_shutdown(&running) => {
                    health_task.abort();
                    let _ = out.text("stopping development process...");
                    terminate_child(child).await;
                    break 'restart;
                }
            }
        }
    }
    watcher_failure_result(&watcher_failure)
}

fn watcher_failure_result(failure: &Mutex<Option<String>>) -> Result<(), AppError> {
    let detail = match failure.lock() {
        Ok(mut slot) => slot.take(),
        Err(_) => Some("file watcher failure state was poisoned".to_string()),
    };
    match detail {
        Some(detail) => Err(AppError::Upstream(detail)),
        None => Ok(()),
    }
}

async fn wait_for_shutdown(running: &AtomicBool) {
    while running.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Wait for a debounced file-change notification without making Ctrl+C wait
/// forever behind a receiver whose watcher sender remains alive.
async fn wait_for_reload_or_shutdown(
    reload_rx: &mut tokio::sync::mpsc::Receiver<()>,
    running: &AtomicBool,
) -> bool {
    if !running.load(Ordering::SeqCst) {
        return false;
    }
    tokio::select! {
        event = reload_rx.recv() => event.is_some() && running.load(Ordering::SeqCst),
        _ = wait_for_shutdown(running) => false,
    }
}

fn is_ignored_path(path: &Path, ignored: &[&str]) -> bool {
    path.components().any(|component| {
        let value = component.as_os_str();
        ignored.iter().any(|ignored| value == OsStr::new(ignored))
    })
}

async fn wait_for_local_health(port: u16, path: &str, budget: Duration) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .timeout(DEV_HEALTH_REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| format!("cannot create HTTP client: {error}"))?;
    let url = format!("http://127.0.0.1:{port}{path}");
    let deadline = tokio::time::Instant::now() + budget;
    let mut last_observation = "connection refused".to_string();
    loop {
        match client.get(&url).send().await {
            Ok(response) if response.status().is_success() => return Ok(format!("HTTP {}", response.status())),
            Ok(response) => last_observation = format!("HTTP {}", response.status()),
            Err(error) => last_observation = if error.is_timeout() { "request timed out".to_string() } else { "service not reachable yet".to_string() },
        }
        if tokio::time::Instant::now() >= deadline { return Err(last_observation); }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn stream_child_output(
    stdout: Option<tokio::process::ChildStdout>,
    stderr: Option<tokio::process::ChildStderr>,
    redactions: Vec<String>,
    captured_stderr: Arc<tokio::sync::Mutex<Vec<String>>>,
) {
    if let Some(stdout) = stdout {
        let values = redactions.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                println!("{}", redact_text(&line, &values));
            }
        });
    }
    if let Some(stderr) = stderr {
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let safe = redact_text(&line, &redactions);
                eprintln!("{safe}");
                let mut captured = captured_stderr.lock().await;
                if captured.len() >= 50 { captured.remove(0); }
                captured.push(safe);
            }
        });
    }
}

fn diagnose_failure(stderr_lines: &[String], port: u16) -> Option<String> {
    if stderr_lines.iter().any(|line| line.contains("EADDRINUSE") || line.contains("address already in use")) {
        Some(format!("is port {port} already in use by another application?"))
    } else { None }
}

fn configure_process_group(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.as_std_mut().process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.as_std_mut().creation_flags(CREATE_NEW_PROCESS_GROUP);
    }
}

fn spawn_child_process(
    command_text: &str,
    trailing_args: &[String],
    env: &BTreeMap<String, String>,
) -> Result<Child, AppError> {
    #[cfg(windows)]
    if !trailing_args.is_empty() {
        return Err(AppError::validation("trailing `--` arguments are currently supported only on Unix; use `--cmd` to provide Windows command arguments"));
    }
    let mut command = shell_command(command_text, trailing_args);
    configure_process_group(&mut command);
    command.envs(env).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    command.spawn().map_err(|error| AppError::Upstream(format!("failed to start development command: {error}")))
}

fn shell_command(command_text: &str, trailing_args: &[String]) -> Command {
    #[cfg(unix)]
    {
        let mut command = Command::new("sh");
        let script = if trailing_args.is_empty() {
            format!("exec {command_text}")
        } else {
            format!("exec {command_text} \"$@\"")
        };
        command.args(["-c", &script, "sovereign-dev"]);
        if !trailing_args.is_empty() { command.args(trailing_args); }
        command
    }
    #[cfg(windows)]
    {
        let mut command = Command::new("cmd.exe");
        // cmd.exe has no safe positional-argument equivalent. Refuse the
        // ambiguous case instead of concatenating user arguments into shell code.
        let _ = trailing_args;
        command.args(["/D", "/S", "/C", command_text]);
        command
    }
}

async fn run_shell_command(
    command_text: &str,
    env: &BTreeMap<String, String>,
    redactions: &[String],
    running: &AtomicBool,
) -> Result<Option<ExitStatus>, AppError> {
    let mut command = shell_command(command_text, &[]);
    configure_process_group(&mut command);
    command.envs(env).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let mut child = command.spawn().map_err(|error| AppError::Upstream(format!("failed to start build command: {error}")))?;
    let pid = child.id();
    stream_child_output(child.stdout.take(), child.stderr.take(), redactions.to_vec(), Arc::new(tokio::sync::Mutex::new(Vec::new())));
    loop {
        tokio::select! {
            status = child.wait() => {
                cleanup_process_group(pid).await;
                return status.map(Some).map_err(|error| AppError::Upstream(format!("failed waiting for build command: {error}")));
            }
            _ = wait_for_shutdown(running) => {
                terminate_child(child).await;
                return Ok(None);
            }
        }
    }
}

async fn terminate_child(mut child: Child) {
    let pid = child.id();
    #[cfg(unix)]
    if let Some(pid) = pid {
        use nix::sys::signal::{kill, Signal};
        use nix::unistd::Pid;
        let group = Pid::from_raw(-(pid as i32));
        let _ = kill(group, Signal::SIGTERM);
        let _ = tokio::time::timeout(DEV_CHILD_TERM_GRACE, child.wait()).await;
        // The shell may have exited while a framework child remains. Signal
        // the process group, not only the shell PID, to prevent orphan servers.
        if kill(group, None).is_ok() { let _ = kill(group, Signal::SIGKILL); }
        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
        return;
    }
    #[cfg(windows)]
    if let Some(pid) = pid {
        let pid_arg = pid.to_string();
        let _ = Command::new("taskkill").args(["/PID", &pid_arg, "/T", "/F"]).status().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
        return;
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
}

async fn cleanup_process_group(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        use nix::sys::signal::{kill, Signal};
        use nix::unistd::Pid;
        let group = Pid::from_raw(-(pid as i32));
        if kill(group, None).is_ok() { let _ = kill(group, Signal::SIGTERM); }
        tokio::time::sleep(Duration::from_millis(150)).await;
        if kill(group, None).is_ok() { let _ = kill(group, Signal::SIGKILL); }
    }
    #[cfg(windows)]
    if let Some(pid) = pid {
        let pid_arg = pid.to_string();
        let _ = Command::new("taskkill").args(["/PID", &pid_arg, "/T", "/F"]).status().await;
    }
    #[cfg(not(any(unix, windows)))]
    let _ = pid;
}

fn err(out: &Output, code: AppExit, msg: &str) -> Dispatch {
    if out.format() == crate::output::Format::Text {
        let _ = out.err(msg);
    } else {
        let env = Envelope::<serde_json::Value>::err(code, serde_json::json!({ "error": msg }), msg);
        let _ = out.error(&env);
    }
    Dispatch::Err(code)
}


#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_dev_plan_env_keys_never_expose_secrets() {
        let mut env = BTreeMap::new();
        env.insert("HOST".to_string(), "127.0.0.1".to_string());
        env.insert("PORT".to_string(), "8080".to_string());
        env.insert(
            "DATABASE_URL".to_string(),
            "postgres://user:supersecretpass@db/prod".to_string(),
        );
        env.insert("API_KEY".to_string(), "sk-super-secret-12345".to_string());

        let plan = DevPlan {
            app_name: "test-app".into(),
            command: "npm".into(),
            args: vec!["run".into(), "dev".into()],
            port: 8080,
            health_path: "/healthz".into(),
            build_cmd: None,
            env,
            watch_roots: vec![],
            ignored_dirs: vec![],
            warnings: vec![],
            redact_values: vec!["supersecretpass".into(), "sk-super-secret-12345".into()],
        };

        let keys = plan.env_keys();
        assert_eq!(keys, vec!["API_KEY", "DATABASE_URL", "HOST", "PORT"]);

        // Verify that none of the secret strings leak into env_keys
        for k in &keys {
            assert!(!k.contains("supersecretpass"));
            assert!(!k.contains("sk-super-secret"));
        }
    }

    #[tokio::test]
    async fn test_resolve_plan_app_yaml() {
        let dir = tempdir().expect("tempdir");
        let app_yaml_content = r#"
name: sample-app
framework: express
port: 4000
health_path: /health
run_cmd: npm start
"#;
        std::fs::write(dir.path().join("app.yaml"), app_yaml_content).expect("write app.yaml");

        let plan = resolve_dev_plan(dir.path(), None, true, None, vec!["--trace".into()])
            .await
            .expect("resolve plan");

        assert_eq!(plan.app_name, "sample-app");
        assert_eq!(plan.command, "npm start");
        assert_eq!(plan.port, 4000);
        assert_eq!(plan.health_path, "/health");
        assert_eq!(plan.args, vec!["--trace"]);
        assert_eq!(plan.env.get("PORT"), Some(&"4000".to_string()));
        assert_eq!(plan.env.get("HOST"), Some(&"127.0.0.1".to_string()));
        assert_eq!(plan.env.get("SOVEREIGN_DEV"), Some(&"1".to_string()));
    }

    #[tokio::test]
    async fn test_resolve_plan_port_and_cmd_override() {
        let dir = tempdir().expect("tempdir");
        let app_yaml_content = r#"
name: overridden-app
framework: generic
health_path: /healthz
port: 3000
run_cmd: npm start
"#;
        std::fs::write(dir.path().join("app.yaml"), app_yaml_content).expect("write app.yaml");

        let plan = resolve_dev_plan(
            dir.path(),
            Some(9090),
            true,
            Some("python main.py".into()),
            vec![],
        )
        .await
        .expect("resolve plan");

        assert_eq!(plan.app_name, "overridden-app");
        assert_eq!(plan.command, "python main.py");
        assert_eq!(plan.port, 9090);
        assert_eq!(plan.env.get("PORT"), Some(&"9090".to_string()));
    }

    #[test]
    fn debug_and_display_redact_secret_values() {
        assert_eq!(redact_text("x", &["x".to_string()]), "[REDACTED]");
        let plan = DevPlan {
            app_name: "safe-app".into(),
            command: "echo sk-secret-value".into(),
            args: vec!["secret-arg".into()],
            port: 8080,
            health_path: "/healthz".into(),
            build_cmd: Some("echo build-secret".into()),
            env: BTreeMap::from([
                ("HOST".into(), "127.0.0.1".into()),
                ("API_KEY".into(), "sk-secret-value".into()),
            ]),
            watch_roots: vec![],
            ignored_dirs: vec![],
            warnings: vec![],
            redact_values: vec!["sk-secret-value".into(), "secret-arg".into(), "build-secret".into()],
        };
        let debug = format!("{plan:?}");
        let command = plan.redacted_command();
        assert!(!debug.contains("sk-secret-value"));
        assert!(!debug.contains("secret-arg"));
        assert!(!debug.contains("build-secret"));
        assert!(!command.contains("sk-secret-value"));
        assert!(!command.contains("secret-arg"));
    }

    #[test]
    fn watcher_ignores_exact_directory_components_only() {
        let ignored = [".git", "node_modules", "target"];
        assert!(is_ignored_path(Path::new("/repo/node_modules/pkg/index.js"), &ignored));
        assert!(is_ignored_path(Path::new("/repo/.git/config"), &ignored));
        assert!(!is_ignored_path(Path::new("/repo/node_modules_backup/file.js"), &ignored));
        assert!(!is_ignored_path(Path::new("/repo/targeting/file.rs"), &ignored));
    }

    #[test]
    fn health_path_must_be_local_absolute_path() {
        assert!(normalize_health_path("healthz").is_err());
        assert_eq!(normalize_health_path("/healthz").unwrap(), "/healthz");
        assert!(normalize_health_path("/health\r\nX-Host: evil").is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_terminates_the_entire_child_process_group() {
        use nix::sys::signal::kill;
        use nix::unistd::Pid;

        let child = spawn_child_process(
            "sh -c 'sleep 30 & wait'",
            &[],
            &BTreeMap::new(),
        ).expect("spawn test child");
        let pid = child.id().expect("child pid");
        tokio::time::sleep(Duration::from_millis(100)).await;
        terminate_child(child).await;
        // ESRCH proves the process group no longer has a live member.
        assert!(kill(Pid::from_raw(-(pid as i32)), None).is_err());
    }

    #[test]
    fn protected_environment_names_cannot_be_replaced_by_secrets() {
        assert!(valid_env_key("DATABASE_URL"));
        assert!(valid_env_key("_PRIVATE_KEY"));
        assert!(!valid_env_key("9INVALID"));
        assert!(!valid_env_key("BAD-NAME"));
        assert!(PROTECTED_ENV_KEYS.iter().any(|key| key.eq_ignore_ascii_case("PORT")));
    }

}


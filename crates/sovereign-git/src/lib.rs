// sovereign-git — wraps the system `git` binary; every call is bounded and non-interactive.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;
use thiserror::Error;

const DEFAULT_CLONE_TIMEOUT: Duration = Duration::from_secs(120);
const DEFAULT_OP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024; // 8 MiB combined

#[derive(Debug, Error)]
pub enum GitError {
    #[error("git command failed: {0}")]
    CommandFailed(String),

    #[error("git command timed out after {0:?}")]
    Timeout(Duration),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("invalid URL: {0}")]
    InvalidUrl(String),

    #[error("invalid git reference or branch: {0}")]
    InvalidRef(String),

    #[error("branch not found: {0}")]
    BranchNotFound(String),
}

/// Build and configure a git Command without mutating the global environment (V8 fix).
pub fn build_git_command(
    args: &[&str],
    work_dir: Option<&Path>,
    ssh_key_path: Option<&Path>,
) -> Command {
    let mut cmd = Command::new("git");

    // Git global config flags (-c) must precede subcommands!
    cmd.arg("-c").arg("core.hooksPath=/dev/null");
    cmd.arg("-c").arg("core.fsmonitor=false");
    cmd.args(args);

    if let Some(dir) = work_dir {
        cmd.current_dir(dir);
    }

    // Isolate configuration and prevent interactive prompts or hooks
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.env("GCM_INTERACTIVE", "never");

    if let Some(key_path) = ssh_key_path {
        cmd.env(
            "GIT_SSH_COMMAND",
            format!(
                "ssh -i {} -o StrictHostKeyChecking=accept-new",
                key_path.display()
            ),
        );
    }

    cmd
}

/// Run a git command with timeout and bounded output size.
fn git_cmd(
    args: &[&str],
    work_dir: Option<&Path>,
    ssh_key_path: Option<&Path>,
    timeout: Duration,
) -> Result<String, GitError> {
    let mut cmd = build_git_command(args, work_dir, ssh_key_path);
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| {
        GitError::CommandFailed(format!("failed to spawn git: {e}"))
    })?;

    let start = std::time::Instant::now();
    loop {
        match child.try_wait()? {
            Some(status) => {
                let output = child.wait_with_output()?;
                let combined_len = output.stdout.len() + output.stderr.len();
                if combined_len > MAX_OUTPUT_BYTES {
                    return Err(GitError::CommandFailed(format!(
                        "git output exceeded {} bytes limit",
                        MAX_OUTPUT_BYTES
                    )));
                }

                if !status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    return Err(GitError::CommandFailed(format!(
                        "git {} failed (exit {}): {}",
                        args.first().unwrap_or(&"?"),
                        status.code().unwrap_or(-1),
                        stderr.trim()
                    )));
                }

                return Ok(String::from_utf8_lossy(&output.stdout).to_string());
            }
            None => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(GitError::Timeout(timeout));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

/// Validate branch / ref format using `check-ref-format`
pub fn validate_ref(refname: &str) -> Result<(), GitError> {
    let output = git_cmd(
        &["check-ref-format", "--branch", refname],
        None,
        None,
        DEFAULT_OP_TIMEOUT,
    );
    match output {
        Ok(_) => Ok(()),
        Err(_) => Err(GitError::InvalidRef(format!("invalid ref format: {refname}"))),
    }
}

/// Clone a repository (shallow, depth 1 by default).
pub fn clone(repo: &str, branch: &str, key: Option<&[u8]>, dest: &Path) -> Result<(), GitError> {
    let url = normalize_url(repo)?;
    validate_ref(branch)?;

    let _key_guard = if let Some(key_data) = key {
        Some(write_ssh_key_tempfile(key_data)?)
    } else {
        None
    };
    let ssh_key_path = _key_guard.as_ref().map(|g| g.path().join("deploy_key"));

    tracing::info!(repo = %url, branch, dest = %dest.display(), "git clone");
    std::fs::create_dir_all(dest)?;

    git_cmd(
        &[
            "clone",
            "--depth",
            "1",
            "--branch",
            branch,
            "--single-branch",
            "--no-tags",
            &url,
            &dest.to_string_lossy(),
        ],
        None,
        ssh_key_path.as_deref(),
        DEFAULT_CLONE_TIMEOUT,
    )?;

    tracing::info!(branch, "git clone complete");
    Ok(())
}

/// Fetch a commit and checkout detached in an existing repo.
pub fn fetch_checkout(path: &Path, commit: &str, key: Option<&[u8]>) -> Result<(), GitError> {
    let _key_guard = if let Some(key_data) = key {
        Some(write_ssh_key_tempfile(key_data)?)
    } else {
        None
    };
    let ssh_key_path = _key_guard.as_ref().map(|g| g.path().join("deploy_key"));

    tracing::info!(path = %path.display(), commit, "git fetch + checkout");

    git_cmd(
        &["fetch", "--depth", "1", "origin", commit],
        Some(path),
        ssh_key_path.as_deref(),
        DEFAULT_CLONE_TIMEOUT,
    )?;

    git_cmd(
        &["checkout", "--detach", "FETCH_HEAD"],
        Some(path),
        None,
        DEFAULT_OP_TIMEOUT,
    )?;

    Ok(())
}

/// Resolve a refspec into a full commit SHA (`git rev-parse <refspec>^{commit}`).
pub fn resolve_commit(path: &Path, refspec: &str) -> Result<String, GitError> {
    let target = format!("{refspec}^{{commit}}");
    let output = git_cmd(
        &["rev-parse", &target],
        Some(path),
        None,
        DEFAULT_OP_TIMEOUT,
    )?;
    Ok(output.trim().to_string())
}

/// Checkout a specific branch in an existing repo.
pub fn checkout(path: &Path, branch: &str) -> Result<(), GitError> {
    validate_ref(branch)?;
    tracing::info!(path = %path.display(), branch, "git checkout");
    git_cmd(&["checkout", branch], Some(path), None, DEFAULT_OP_TIMEOUT)?;
    Ok(())
}

/// List remote references (heads and tags).
pub fn ls_remote(repo: &str, key: Option<&[u8]>) -> Result<Vec<(String, String)>, GitError> {
    let url = normalize_url(repo)?;

    let _key_guard = if let Some(key_data) = key {
        Some(write_ssh_key_tempfile(key_data)?)
    } else {
        None
    };
    let ssh_key_path = _key_guard.as_ref().map(|g| g.path().join("deploy_key"));

    tracing::info!(repo = %url, "git ls-remote");

    let output = git_cmd(
        &["ls-remote", &url],
        None,
        ssh_key_path.as_deref(),
        DEFAULT_OP_TIMEOUT,
    )?;

    let mut refs = Vec::new();
    for line in output.lines() {
        let parts: Vec<&str> = line.splitn(2, '\t').collect();
        if parts.len() == 2 {
            refs.push((parts[1].to_string(), parts[0].to_string()));
        }
    }

    Ok(refs)
}

/// Get the latest commit SHA for the current HEAD.
pub fn latest_commit(path: &Path) -> Result<String, GitError> {
    let output = git_cmd(&["rev-parse", "HEAD"], Some(path), None, DEFAULT_OP_TIMEOUT)?;
    Ok(output.trim().to_string())
}

/// Check if `ancestor_commit` is an ancestor of `descendant_commit`.
pub fn is_ancestor(path: &Path, ancestor_commit: &str, descendant_commit: &str) -> Result<bool, GitError> {
    let mut cmd = build_git_command(
        &["merge-base", "--is-ancestor", ancestor_commit, descendant_commit],
        Some(path),
        None,
    );
    cmd.stdout(Stdio::null());
    cmd.stderr(Stdio::null());

    let status = cmd.status().map_err(|e| GitError::CommandFailed(format!("merge-base failed: {e}")))?;
    if status.success() {
        Ok(true)
    } else if status.code() == Some(1) {
        Ok(false)
    } else {
        Err(GitError::CommandFailed("git merge-base encountered an error".into()))
    }
}

/// Normalize the URL for auth (basic validation).
fn normalize_url(repo: &str) -> Result<String, GitError> {
    if repo.starts_with("https://")
        || repo.starts_with("http://")
        || repo.starts_with("git@")
        || (repo.contains('@')
            && repo.contains(':')
            && !repo.starts_with("http")
            && !repo.starts_with("ftp"))
    {
        Ok(repo.to_string())
    } else {
        Err(GitError::InvalidUrl(format!(
            "unsupported URL format: {repo}"
        )))
    }
}

/// Write an SSH private key to a temporary file with 600 permissions.
fn write_ssh_key_tempfile(key: &[u8]) -> Result<tempfile::TempDir, GitError> {
    let dir = tempfile::tempdir().map_err(GitError::Io)?;
    let key_path = dir.path().join("deploy_key");

    std::fs::write(&key_path, key)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600))?;
    }

    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_https_url() {
        let url = normalize_url("https://github.com/user/repo.git").unwrap();
        assert_eq!(url, "https://github.com/user/repo.git");
    }

    #[test]
    fn normalize_ssh_url() {
        let url = normalize_url("git@github.com:user/repo.git").unwrap();
        assert_eq!(url, "git@github.com:user/repo.git");
    }

    #[test]
    fn normalize_invalid_url() {
        let result = normalize_url("ftp://example.com");
        assert!(result.is_err());
    }

    #[test]
    fn git_command_env_isolation_no_global_set_var() {
        // Assert GIT_SSH_COMMAND is not in process env
        let initial_ssh_cmd = std::env::var("GIT_SSH_COMMAND");

        let p1 = Path::new("/tmp/key1");
        let p2 = Path::new("/tmp/key2");

        let cmd1 = build_git_command(&["status"], None, Some(p1));
        let cmd2 = build_git_command(&["status"], None, Some(p2));

        // Process env has not changed
        assert_eq!(std::env::var("GIT_SSH_COMMAND"), initial_ssh_cmd);

        // Individual commands have their isolated env set
        let envs1: std::collections::HashMap<_, _> = cmd1.get_envs().collect();
        let envs2: std::collections::HashMap<_, _> = cmd2.get_envs().collect();

        assert_eq!(
            envs1.get(std::ffi::OsStr::new("GIT_TERMINAL_PROMPT")),
            Some(&Some(std::ffi::OsStr::new("0")))
        );
        assert_eq!(
            envs2.get(std::ffi::OsStr::new("GIT_TERMINAL_PROMPT")),
            Some(&Some(std::ffi::OsStr::new("0")))
        );

        let ssh1 = envs1.get(std::ffi::OsStr::new("GIT_SSH_COMMAND")).unwrap().unwrap().to_str().unwrap();
        let ssh2 = envs2.get(std::ffi::OsStr::new("GIT_SSH_COMMAND")).unwrap().unwrap().to_str().unwrap();

        assert!(ssh1.contains("key1"));
        assert!(ssh2.contains("key2"));
        assert_ne!(ssh1, ssh2, "concurrent commands must have distinct ssh keys and no cross-talk");
    }

    #[test]
    fn ref_validation_refuses_malformed_refs() {
        assert!(validate_ref("main").is_ok() || validate_ref("refs/heads/main").is_ok());
        assert!(validate_ref("-bad-ref").is_err());
        assert!(validate_ref("..").is_err());
        assert!(validate_ref("branch with spaces").is_err());
    }
}

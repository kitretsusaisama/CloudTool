use async_trait::async_trait;
#[cfg(target_os = "linux")]
use std::os::unix::fs::PermissionsExt;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::str::FromStr;

use crate::check::{Check, CheckCategory, CheckContext, CheckResult};
use crate::fix::{DoctorFix, FixError, FixOutcome};

/// `master_key_present` — the master key file exists and is a
/// regular file. Missing master key means no app can decrypt its
/// secrets, so this is a `Fail` (not a `Warn`).
pub struct MasterKeyPresentCheck;

#[async_trait]
impl Check for MasterKeyPresentCheck {
    fn name(&self) -> &'static str {
        "master_key_present"
    }
    fn category(&self) -> CheckCategory {
        CheckCategory::Secrets
    }
    async fn run(&self, ctx: &CheckContext) -> CheckResult {
        let path = &ctx.master_key_path;
        match tokio::fs::metadata(path).await {
            Ok(meta) if meta.is_file() => {
                CheckResult::pass(format!("master key at {}", path.display()))
            }
            Ok(_) => CheckResult::fail(format!("{} is not a regular file", path.display())),
            Err(err) => {
                CheckResult::fail(format!("master key {} is missing: {}", path.display(), err))
                    .with_suggestion(
                    "reinitialise the secret store with `sovereign init` or restore from a backup",
                )
            }
        }
    }
}

/// `master_key_perms` — the master key file is `0600`. The fix is a
/// non-destructive `chmod`.
pub struct MasterKeyPermsCheck;

#[async_trait]
impl Check for MasterKeyPermsCheck {
    fn name(&self) -> &'static str {
        "master_key_perms"
    }
    fn category(&self) -> CheckCategory {
        CheckCategory::Secrets
    }
    async fn run(&self, ctx: &CheckContext) -> CheckResult {
        let path = &ctx.master_key_path;
        let meta = match tokio::fs::metadata(path).await {
            Ok(m) => m,
            Err(_) => {
                return CheckResult::skip("master key not present; master_key_present covers it")
            }
        };
        #[cfg(target_os = "linux")]
        {
            let mode = meta.permissions().mode() & 0o777;
            if mode == 0o600 {
                CheckResult::pass(format!("master key is 0600"))
            } else {
                CheckResult::fail(format!("master key is {:o}, expected 600", mode))
                    .with_suggestion("`chmod 0600 /var/lib/sovereign/master.key`")
                    .with_fix(Box::new(MasterKeyRepairPermsFix { path: path.clone() }))
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            // On non-Linux we cannot inspect POSIX mode bits. The
            // file is present, so we pass; ACL checks are a V1+
            // feature.
            let _ = meta;
            CheckResult::skip("perms check is Linux-only; non-Linux host detected")
        }
    }
}

/// DoctorFix: chmod 0600 the master key file. Regression
/// for audit item 2.16: the struct was previously a unit
/// (`struct MasterKeyRepairPermsFix;`) but constructed with a
/// `path: PathBuf` field and the `apply` body referenced an
/// undefined `path` symbol instead of `&_path`. The unit
/// declaration plus the `path: _` construction were a
/// dead-code suppressed compile error on Windows and a
/// silent-no-op chmod on Linux. Now: the struct carries the
/// path; construction populates it; apply uses &self.path.
#[allow(dead_code)]
struct MasterKeyRepairPermsFix {
    path: std::path::PathBuf,
}

#[async_trait]
impl DoctorFix for MasterKeyRepairPermsFix {
    fn id(&self) -> &'static str {
        "master_key_repair_perms"
    }
    fn description(&self) -> &'static str {
        "chmod 0600 the master key file (non-destructive)"
    }
    fn is_destructive(&self) -> bool {
        false
    }
    async fn apply(&self, _ctx: &CheckContext) -> Result<FixOutcome, FixError> {
        // Prefer the path captured at construction time (which
        // is the actual file we diagnosed); fall back to the
        // context's data_dir/master_key_filename combination if
        // for some reason the struct was built without a path.
        #[cfg(target_os = "linux")]
        {
            let target = if self.path.as_os_str().is_empty() {
                _ctx.data_dir.join(_ctx.master_key_filename)
            } else {
                self.path.clone()
            };
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600))
                .map_err(|e| FixError::Failed(e.to_string()))?;
            Ok(FixOutcome::Fixed {
                message: format!("chmod 0600 {}", target.display()),
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = _ctx;
            Ok(FixOutcome::Skipped {
                reason: "chmod 0600 is a no-op on non-Linux hosts".to_string(),
            })
        }
    }
}

/// `master_key_decrypts` — the master key is in a format the runtime
/// can actually read.
///
/// The key file has two valid on-disk formats:
///
///   * **V0.1.0** — a bare Bech32 age identity
///     (`AGE-SECRET-KEY-1...`). Readable as text.
///   * **V0.5+** — a passphrase-wrapped binary blob
///     (`AGE-SOVEREIGN-WRAPPED-V1`), the format `sovereign login`
///     writes today.
///
/// The check used to parse the file as a bare Bech32 identity and
/// nothing else, so on any host provisioned with the current
/// `sovereign login` the check *failed* — it read the binary magic
/// as text and reported "not a valid age x25519 identity" on a
/// perfectly good key. The doctor could therefore never return 0
/// issues, which is the Phase-0 definition of done.
///
/// For the wrapped format the basic level validates the header —
/// magic, and the Argon2id parameters — because the plaintext is
/// passphrase-protected and decrypting it is the `standard` level's
/// job.
pub struct MasterKeyDecryptsCheck;

#[async_trait]
impl Check for MasterKeyDecryptsCheck {
    fn name(&self) -> &'static str {
        "master_key_decrypts"
    }
    fn category(&self) -> CheckCategory {
        CheckCategory::Secrets
    }
    async fn run(&self, ctx: &CheckContext) -> CheckResult {
        let path = &ctx.master_key_path;
        let body = match tokio::fs::read(path).await {
            Ok(b) => b,
            Err(_) => {
                return CheckResult::skip("master key not present; master_key_present covers it")
            }
        };

        // V0.5+ wrapped key: validate the header.
        if sovereign_secrets_age::wrapped::is_wrapped_v1(&body) {
            return match wrapped_header(&body) {
                Ok(msg) => CheckResult::pass(format!(
                    "master key is a valid V0.5 wrapped key ({msg})"
                )),
                Err(reason) => CheckResult::fail(format!(
                    "master key at {} is a wrapped key with an invalid header: {reason}",
                    path.display()
                ))
                .with_suggestion(
                    "re-provision the master key with `sovereign login --migrate`, then re-encrypt the secrets",
                ),
            };
        }

        // V0.1.0 bare Bech32 identity.
        let text = String::from_utf8_lossy(&body);
        let trimmed = text.trim();
        match age::x25519::Identity::from_str(trimmed) {
            Ok(_identity) => CheckResult::pass(format!(
                "master key parses as age x25519 identity ({} bytes)",
                trimmed.len()
            )),
            Err(err) => CheckResult::fail(format!(
                "master key at {} is neither a wrapped key nor a valid age x25519 identity: {}",
                path.display(),
                err
            ))
            .with_suggestion(
                "rotate the master key with `sovereign secret rotate` and re-encrypt all secrets",
            ),
        }
    }
}

/// Validate the header of a V0.5 wrapped key: the magic (already
/// checked by the caller) plus the Argon2id parameters, which must be
/// present and within sane bounds. Returns a short human-readable
/// description of the parameters on success.
fn wrapped_header(body: &[u8]) -> Result<String, String> {
    use sovereign_secrets_age::wrapped;

    if body.len() < wrapped::HEADER_LEN {
        return Err(format!(
            "file is {} bytes, shorter than the {}-byte header",
            body.len(),
            wrapped::HEADER_LEN
        ));
    }
    // Header layout: magic | salt | m_cost | t_cost | p_cost | nonce | ciphertext
    // The KDF parameters start *after* the salt, not straight after
    // the magic.
    let base = wrapped::MAGIC.len() + wrapped::SALT_LEN;
    if body.len() < base + 12 {
        return Err(format!(
            "file is {} bytes, shorter than the {}-byte header",
            body.len(),
            wrapped::HEADER_LEN
        ));
    }
    let m_cost = u32::from_le_bytes([body[base], body[base + 1], body[base + 2], body[base + 3]]);
    let t_cost = u32::from_le_bytes([
        body[base + 4],
        body[base + 5],
        body[base + 6],
        body[base + 7],
    ]);
    let p_cost = u32::from_le_bytes([
        body[base + 8],
        body[base + 9],
        body[base + 10],
        body[base + 11],
    ]);
    if m_cost == 0 {
        return Err("argon2id m_cost is 0".to_string());
    }
    if t_cost == 0 {
        return Err("argon2id t_cost is 0".to_string());
    }
    if p_cost == 0 {
        return Err("argon2id p_cost is 0".to_string());
    }
    if m_cost > 1024 * 1024 {
        return Err(format!("argon2id m_cost {m_cost} KiB is implausibly large"));
    }
    if t_cost > 1_000_000 {
        return Err(format!("argon2id t_cost {t_cost} is implausibly large"));
    }
    if p_cost > 1024 {
        return Err(format!("argon2id p_cost {p_cost} is implausibly large"));
    }
    Ok(format!("argon2id m={m_cost}KiB t={t_cost} p={p_cost}"))
}

pub fn basic_checks() -> Vec<Box<dyn Check>> {
    vec![
        Box::new(MasterKeyPresentCheck),
        Box::new(MasterKeyPermsCheck),
        Box::new(MasterKeyDecryptsCheck),
    ]
}

#[cfg(target_os = "linux")]
fn _path_marker(_p: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn master_key_present_fails_when_missing() {
        let dir = tempdir().unwrap();
        let ctx = CheckContext::for_tests(dir.path().to_path_buf(), dir.path().join("sovereign"));
        let result = MasterKeyPresentCheck.run(&ctx).await;
        assert_eq!(result.status, crate::check::CheckStatus::Fail);
    }

    #[tokio::test]
    async fn master_key_present_passes_when_present() {
        let dir = tempdir().unwrap();
        let key = dir.path().join("master.key");
        tokio::fs::write(
            &key,
            b"AGE-SECRET-KEY-1QQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQ\n",
        )
        .await
        .unwrap();
        let ctx = CheckContext::for_tests(dir.path().to_path_buf(), dir.path().join("sovereign"));
        let result = MasterKeyPresentCheck.run(&ctx).await;
        assert_eq!(result.status, crate::check::CheckStatus::Pass);
    }

    #[tokio::test]
    async fn master_key_perms_skips_when_missing() {
        let dir = tempdir().unwrap();
        let ctx = CheckContext::for_tests(dir.path().to_path_buf(), dir.path().join("sovereign"));
        let result = MasterKeyPermsCheck.run(&ctx).await;
        assert_eq!(result.status, crate::check::CheckStatus::Skip);
    }

    #[test]
    fn basic_checks_returns_three() {
        assert_eq!(basic_checks().len(), 3);
    }

    /// A master key written by the *current* `sovereign login` is a
    /// passphrase-wrapped binary blob, not a bare Bech32 identity.
    /// The check used to parse the file as text and failed on a
    /// perfectly good key, so the doctor could never report 0 issues
    /// on a correctly provisioned host.
    #[tokio::test]
    async fn master_key_decrypts_accepts_a_wrapped_v1_key() {
        let dir = tempdir().unwrap();
        let key = dir.path().join("master.key");
        // A real wrapped key: 25-byte magic + 16-byte salt + 3x
        // u32 KDF params + 24-byte nonce + ciphertext.
        let mut body = Vec::new();
        body.extend_from_slice(sovereign_secrets_age::wrapped::MAGIC);
        body.extend_from_slice(&[7u8; 16]); // salt
        body.extend_from_slice(&(64 * 1024u32).to_le_bytes()); // m_cost
        body.extend_from_slice(&3u32.to_le_bytes()); // t_cost
        body.extend_from_slice(&1u32.to_le_bytes()); // p_cost
        body.extend_from_slice(&[9u8; 24]); // nonce
        body.extend_from_slice(&[0u8; 32]); // ciphertext + tag
        tokio::fs::write(&key, &body).await.unwrap();

        let mut ctx =
            CheckContext::for_tests(dir.path().to_path_buf(), dir.path().join("sovereign"));
        ctx.master_key_path = key;
        let result = MasterKeyDecryptsCheck.run(&ctx).await;
        assert_eq!(
            result.status,
            crate::check::CheckStatus::Pass,
            "a valid wrapped key must pass: {}",
            result.message
        );
    }

    /// A wrapped key with an impossible KDF parameter is corrupt and
    /// must be reported, not waved through.
    #[tokio::test]
    async fn master_key_decrypts_rejects_a_corrupt_wrapped_header() {
        let dir = tempdir().unwrap();
        let key = dir.path().join("master.key");
        let mut body = Vec::new();
        body.extend_from_slice(sovereign_secrets_age::wrapped::MAGIC);
        body.extend_from_slice(&[7u8; 16]);
        body.extend_from_slice(&0u32.to_le_bytes()); // m_cost = 0
        body.extend_from_slice(&3u32.to_le_bytes());
        body.extend_from_slice(&1u32.to_le_bytes());
        body.extend_from_slice(&[9u8; 24]);
        body.extend_from_slice(&[0u8; 32]);
        tokio::fs::write(&key, &body).await.unwrap();

        let mut ctx =
            CheckContext::for_tests(dir.path().to_path_buf(), dir.path().join("sovereign"));
        ctx.master_key_path = key;
        let result = MasterKeyDecryptsCheck.run(&ctx).await;
        assert_eq!(result.status, crate::check::CheckStatus::Fail);
    }

    /// The master key lives at its own path, which is not necessarily
    /// inside the data dir. The check must look where the key
    /// actually is.
    #[tokio::test]
    async fn master_key_present_uses_the_configured_path() {
        let dir = tempdir().unwrap();
        let elsewhere = tempdir().unwrap();
        let key = elsewhere.path().join("custom-master.key");
        tokio::fs::write(&key, b"not-an-identity").await.unwrap();

        let mut ctx =
            CheckContext::for_tests(dir.path().to_path_buf(), dir.path().join("sovereign"));
        ctx.master_key_path = key;
        let result = MasterKeyPresentCheck.run(&ctx).await;
        assert_eq!(
            result.status,
            crate::check::CheckStatus::Pass,
            "the check must find the key at the configured path: {}",
            result.message
        );
    }
}

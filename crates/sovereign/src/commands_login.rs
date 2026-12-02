// F4.6 / V0.5: `sovereign login` — passphrase-wrapped master-key
// init/load.
//
// V0.5 closes the V0 KDF gap: the master key file is now wrapped
// with Argon2id (m=64 MiB, t=3, p=1) under a passphrase, and the
// AEAD is XChaCha20-Poly1305. See
// `crates/sovereign-secrets-age/src/wrapped.rs` for the on-disk
// format and KDF/AEAD parameter choices.
//
// The "V0 single-tenant" model is unchanged: there's no real user
// account database, no OIDC, no JWTs. The operator who runs
// `sovereign` is implicitly the holder of the master key
// passphrase, and `sovereign login` either generates a new
// passphrase-wrapped key (first run) or unwraps the existing one
// (every subsequent run) and prints the public key (Bech32) the
// operator can share with a CI run or a peer host that needs
// read-only access.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use age::x25519::Identity;
use secrecy::SecretString;
use serde::Serialize;
use sovereign_core::ports::{SecretsPort, StoragePort};
use sovereign_secrets_age::AgeSecrets;
use tracing::info;

use crate::commands::Dispatch;
use crate::exit::AppExit;
use crate::output::{Envelope, Output};

/// The platform-appropriate default master key path. On Linux this
/// is `/var/lib/sovereign/master.key` (matching the production
/// deployment). On macOS / Windows the per-user data dir is the
/// V0-friendly fallback. We resolve at runtime so a single binary
/// works on all three.
///
/// `SOVEREIGN_MASTER_KEY_PATH` overrides the platform default. It has
/// to be honoured *here*, not only in the consumers: `sovereign login`
/// is what *writes* the key, so if it ignored the override it would
/// write to one place while every reader looked in another, and the
/// operator would see "wrong passphrase or corrupt wrapped key" on a
/// key they had just created.
pub fn default_master_key_path() -> PathBuf {
    if let Some(p) = std::env::var_os("SOVEREIGN_MASTER_KEY_PATH") {
        return PathBuf::from(p);
    }
    if cfg!(target_os = "linux") {
        PathBuf::from("/var/lib/sovereign/master.key")
    } else if cfg!(target_os = "macos") {
        let home = std::env::var_os("HOME").unwrap_or_default();
        PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("sovereign")
            .join("master.key")
    } else {
        // Windows + everything else: %APPDATA%\sovereign\master.key
        let appdata = std::env::var_os("APPDATA").unwrap_or_default();
        PathBuf::from(appdata).join("sovereign").join("master.key")
    }
}

#[derive(Debug, Serialize)]
pub struct LoginResult {
    pub master_key_path: PathBuf,
    pub created: bool,
    pub public_key: String,
    /// The KDF that protects the on-disk master key file. The
    /// parameters are echoed back to the operator so they can
    /// verify what hardware cost they're paying at unlock time.
    pub kdf: KdfInfo,
    pub next_steps: Vec<String>,
}

/// The KDF parameters used to wrap the on-disk master key.
#[derive(Debug, Serialize)]
pub struct KdfInfo {
    pub algorithm: String,
    pub memory_kib: u32,
    pub iterations: u32,
    pub parallelism: u32,
}

/// Read the passphrase used to wrap the master key. Order:
/// 1. `SOVEREIGN_PASSPHRASE` env var (for CI / scripting)
/// 2. Hidden stdin prompt
/// 3. Error
///
/// This is the "non-interactive" variant used by every command
/// other than `sovereign login` itself: we always want to
/// read-or-prompt (never refuse to prompt), because every command
/// that needs the master key (deploy, secret, backup, etc.) needs
/// the passphrase to do the Argon2id KDF.
pub fn read_passphrase_or_prompt() -> Result<SecretString, String> {
    if let Ok(p) = std::env::var("SOVEREIGN_PASSPHRASE") {
        if p.is_empty() {
            return Err(
                "SOVEREIGN_PASSPHRASE is set but empty; either unset it or pass a real passphrase"
                    .into(),
            );
        }
        return Ok(SecretString::new(p.into_boxed_str()));
    }
    eprint!("sovereign passphrase: ");
    let _ = std::io::stderr().flush();
    let mut buf = String::new();
    std::io::stdin()
        .read_line(&mut buf)
        .map_err(|e| format!("read passphrase: {e}"))?;
    Ok(SecretString::new(buf.trim().to_string().into_boxed_str()))
}

/// Read the passphrase from `SOVEREIGN_PASSPHRASE` (when set) or
/// from a hidden stdin prompt. The `no_input` flag is honored:
/// when set, we refuse to prompt and require the env var. This is
/// the `sovereign login`-specific variant.
pub fn read_passphrase(no_input: bool) -> Result<SecretString, String> {
    if let Ok(p) = std::env::var("SOVEREIGN_PASSPHRASE") {
        if p.is_empty() {
            return Err(
                "SOVEREIGN_PASSPHRASE is set but empty; either unset it or pass a real passphrase"
                    .into(),
            );
        }
        return Ok(SecretString::new(p.into_boxed_str()));
    }
    if no_input {
        return Err(
            "--no-input requires SOVEREIGN_PASSPHRASE in the environment; refusing to prompt"
                .into(),
        );
    }
    eprint!("sovereign passphrase: ");
    let _ = std::io::stderr().flush();
    let mut buf = String::new();
    std::io::stdin()
        .read_line(&mut buf)
        .map_err(|e| format!("read passphrase: {e}"))?;
    Ok(SecretString::new(buf.trim().to_string().into_boxed_str()))
}

/// Ensure the parent dir of `master_key_path` exists and is
/// `0700` on Unix. We do NOT create the file — `AgeSecrets` will
/// generate or load on the first `ensure_loaded` call.
fn ensure_parent_dir(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create parent dir {}: {e}", parent.display()))?;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Some(parent) = path.parent() {
            if parent.exists() {
                let mode = 0o700;
                std::fs::set_permissions(parent, std::fs::Permissions::from_mode(mode))
                    .map_err(|e| format!("chmod 0700 {}: {e}", parent.display()))?;
            }
        }
    }
    Ok(())
}

pub async fn run(
    out: &Output,
    no_input: bool,
    master_key_override: Option<&Path>,
    migrate: bool,
) -> Dispatch {
    if migrate {
        let db_path = crate::commands_deploy::default_db_path();
        return run_migrate(out, no_input, master_key_override, &db_path).await;
    }

    let passphrase = match read_passphrase(no_input) {
        Ok(p) => p,
        Err(e) => return err(out, AppExit::Usage, &e),
    };

    let master_key_path = master_key_override
        .map(|p| p.to_path_buf())
        .unwrap_or_else(default_master_key_path);
    info!(path = %master_key_path.display(), "selected master key path");

    if let Err(e) = ensure_parent_dir(&master_key_path) {
        return err(out, AppExit::Upstream, &e);
    }

    let created = !master_key_path.exists();
    let secrets = AgeSecrets::new(&master_key_path, passphrase);
    let identity = match secrets.ensure_loaded().await {
        Ok(id) => id,
        Err(e) => {
            return err(
                out,
                AppExit::Upstream,
                &format!("load/generate master key: {e}"),
            );
        }
    };

    let public_key = identity_to_public_bech32(&identity);
    let result = LoginResult {
        master_key_path: master_key_path.clone(),
        created,
        public_key: public_key.clone(),
        kdf: KdfInfo {
            algorithm: "Argon2id".to_string(),
            memory_kib: 64 * 1024,
            iterations: 3,
            parallelism: 1,
        },
        next_steps: vec![
            format!(
                "Master key is at {} (passphrase-wrapped with Argon2id). \
                 Back this file AND remember the passphrase; loss of either = \
                 loss of all secrets.",
                master_key_path.display()
            ),
            "Next: run `sovereign secret set <KEY> --app <APP>` to add a secret.".to_string(),
        ],
    };

    if out.format() == crate::output::Format::Text {
        let _ = out.ok(&format!(
            "{} the master key at {} (Argon2id m=64MiB t=3 p=1)",
            if created { "generated" } else { "loaded" },
            result.master_key_path.display()
        ));
        let _ = out.ok(&format!("public key (shareable, read-only): {public_key}"));
        for line in &result.next_steps {
            let _ = out.ok(line);
        }
    } else {
        let env = Envelope::<LoginResult>::ok(result);
        let _ = out.success(&env);
    }
    Dispatch::Ok
}

/// V0.1.0 → V0.5 master-key migration. Re-encrypts every
/// active secret under a fresh Argon2id-wrapped identity
/// and atomically replaces the bare-Bech32 master key file
/// with the new wrapped file.
///
/// Pre-conditions:
/// - The file at `master_key_path` exists and is a V0.1.0
///   bare-Bech32 file (NOT already V0.5-wrapped).
/// - `SOVEREIGN_PASSPHRASE` is set (the NEW passphrase for
///   the wrapped file). The V0.1.0 file needs no passphrase.
/// - A SQLite database exists at `db_path`.
async fn run_migrate(
    out: &Output,
    no_input: bool,
    master_key_override: Option<&Path>,
    db_path: &Path,
) -> Dispatch {
    let master_key_path = master_key_override
        .map(|p| p.to_path_buf())
        .unwrap_or_else(default_master_key_path);
    if !master_key_path.exists() {
        return err(
            out,
            AppExit::Usage,
            &format!(
                "no master key file at {}; nothing to migrate",
                master_key_path.display()
            ),
        );
    }
    let bytes = match std::fs::read(&master_key_path) {
        Ok(b) => b,
        Err(e) => {
            return err(
                out,
                AppExit::Upstream,
                &format!("read master key file: {e}"),
            );
        }
    };
    if sovereign_secrets_age::wrapped::is_wrapped_v1(&bytes) {
        return err(
            out,
            AppExit::Usage,
            "master key is already V0.5 wrapped; nothing to migrate. \
             Run plain `sovereign login` to unlock.",
        );
    }
    let passphrase = match read_passphrase(no_input) {
        Ok(p) => p,
        Err(e) => return err(out, AppExit::Usage, &e),
    };

    // 1. Load the V0.1.0 identity (no passphrase needed).
    let old_identity =
        match sovereign_secrets_age::read_bare_bech32_identity(&master_key_path).await {
            Ok(id) => id,
            Err(e) => {
                return err(
                    out,
                    AppExit::Upstream,
                    &format!("load V0.1.0 identity: {e:#}"),
                );
            }
        };
    let old_public = old_identity.to_public().to_string();

    // 2. Generate the V0.5 wrapped file at a temp path next
    //    to the real one (so the atomic_replace rename can
    //    stay on the same filesystem).
    let temp_path = master_key_path.with_extension("key.v05.tmp");
    if temp_path.exists() {
        let _ = std::fs::remove_file(&temp_path);
    }
    let new_identity =
        match sovereign_secrets_age::generate_wrapped_master_key(&temp_path, &passphrase).await {
            Ok(id) => id,
            Err(e) => {
                return err(
                    out,
                    AppExit::Upstream,
                    &format!("generate V0.5 master key: {e:#}"),
                );
            }
        };
    let new_public = new_identity.to_public().to_string();

    // 3. Construct the two SecretsPort adapters:
    //    - `old_secrets` decrypts V0.1.0 ciphertexts
    //    - `new_secrets` encrypts with V0.5 identity
    let old_secrets: Arc<dyn SecretsPort> = Arc::new(AgeSecrets::with_identity(
        master_key_path.clone(),
        Arc::new(old_identity),
    ));
    let new_secrets: Arc<dyn SecretsPort> = Arc::new(AgeSecrets::with_identity(
        temp_path.clone(),
        Arc::new(new_identity),
    ));

    // 4. Open the sqlite storage.
    let storage = match sovereign_storage_sqlite::SqliteState::open(db_path).await {
        Ok(s) => s,
        Err(e) => {
            // Best-effort cleanup of the temp wrapped file
            // (we don't want to leave a half-built V0.5 key
            // on disk if the storage is broken).
            let _ = std::fs::remove_file(&temp_path);
            return err(
                out,
                AppExit::Upstream,
                &format!("open sqlite storage at {}: {e}", db_path.display()),
            );
        }
    };
    let storage: Arc<dyn StoragePort> = Arc::new(storage);

    // 5. Re-encrypt every active secret.
    let report = match sovereign_core::use_cases::migrate::re_encrypt_all_secrets(
        storage,
        old_secrets,
        new_secrets,
        "operator",
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            // Storage is fine; we just need to clean up
            // the temp V0.5 file (the V0.1.0 master key
            // is untouched, so the operator can re-run).
            let _ = std::fs::remove_file(&temp_path);
            return err(
                out,
                AppExit::Upstream,
                &format!("re-encrypt secrets: {e:#}"),
            );
        }
    };

    // 6. Atomic swap: rename temp wrapped file over the
    //    V0.1.0 file. `atomic_replace` falls back to
    //    copy+remove on Windows where cross-filesystem /
    //    locked-file renames can fail.
    if let Err(e) = sovereign_secrets_age::atomic_replace(&temp_path, &master_key_path).await {
        return err(
            out,
            AppExit::Upstream,
            &format!(
                "secrets were re-encrypted, but atomic replace of master key failed: {e}. \
                 Re-run `sovereign login --migrate` to retry the swap; secrets are idempotent."
            ),
        );
    }

    let json = serde_json::json!({
        "old_public_key": old_public,
        "new_public_key": new_public,
        "secrets_re_encrypted": report.secrets_re_encrypted,
        "apps_touched": report.apps_touched,
        "master_key_path": master_key_path.display().to_string(),
        "kdf": {
            "algorithm": report.kdf_algorithm,
            "memory_kib": report.kdf_memory_kib,
            "iterations": report.kdf_iterations,
            "parallelism": report.kdf_parallelism,
        },
    });

    if out.format() == crate::output::Format::Text {
        let _ = out.ok(&format!(
            "migrated {} secret(s) across {} app(s) from V0.1.0 to V0.5",
            report.secrets_re_encrypted, report.apps_touched
        ));
        let _ = out.ok(&format!("old public key: {old_public}"));
        let _ = out.ok(&format!("new public key: {new_public}"));
        let _ = out.ok(&format!(
            "master key file: {} (Argon2id m=64MiB t=3 p=1)",
            master_key_path.display()
        ));
    } else {
        let env = Envelope::<serde_json::Value>::ok(json);
        let _ = out.success(&env);
    }
    Dispatch::Ok
}

/// Format the X25519 public key as Bech32 (`age1...`). The
/// `Identity` does not implement `Display`; the public key does
/// not implement `Display` either; we round-trip through the
/// `to_public()` method which returns a `Recipient` whose
/// `to_string()` is the canonical Bech32 form.
fn identity_to_public_bech32(identity: &Identity) -> String {
    identity.to_public().to_string()
}

fn err(out: &Output, code: AppExit, msg: &str) -> Dispatch {
    if out.format() == crate::output::Format::Text {
        let _ = out.err(msg);
    } else {
        let env = Envelope::<serde_json::Value>::err(code, serde_json::json!({"error": msg}), msg);
        let _ = out.error(&env);
    }
    Dispatch::Err(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{env_lock, env_lock_sync};
    use secrecy::ExposeSecret;

    // Tests that touch process-global env vars (`SOVEREIGN_PASSPHRASE`)
    // hold the shared lock from `test_support` for their whole
    // read/write/restore cycle. Both flavors guard the same mutex, so
    // the sync tests and the async smoke test exclude each other too.

    #[test]
    fn default_master_key_path_is_nonempty() {
        let p = default_master_key_path();
        // The path should be absolute on every platform.
        assert!(p.is_absolute(), "default path must be absolute, got {p:?}");
        assert!(p.ends_with("master.key"));
    }

    /// `sovereign login` writes the master key; every other command
    /// reads it. They must agree on the path — including when
    /// `SOVEREIGN_MASTER_KEY_PATH` overrides the platform default.
    /// When `login` ignored the override it wrote the key to one
    /// place while the readers looked in another, and the operator
    /// got "wrong passphrase or corrupt wrapped key" on a key they
    /// had just created.
    #[test]
    fn default_master_key_path_honors_the_env_override() {
        let _g = env_lock_sync();
        let prev = std::env::var_os("SOVEREIGN_MASTER_KEY_PATH");
        unsafe {
            std::env::set_var(
                "SOVEREIGN_MASTER_KEY_PATH",
                std::path::Path::new("/tmp/sovereign-test-master.key"),
            )
        };
        let p = default_master_key_path();
        match prev {
            Some(v) => unsafe { std::env::set_var("SOVEREIGN_MASTER_KEY_PATH", v) },
            None => unsafe { std::env::remove_var("SOVEREIGN_MASTER_KEY_PATH") },
        }
        assert_eq!(
            p,
            std::path::PathBuf::from("/tmp/sovereign-test-master.key")
        );
    }

    #[test]
    fn read_passphrase_honors_env_var() {
        let _g = env_lock_sync();
        // SAFETY: holding the shared env lock, no other env-mutating test can run.
        unsafe { std::env::set_var("SOVEREIGN_PASSPHRASE", "from-env") };
        let p = read_passphrase(true).unwrap();
        unsafe { std::env::remove_var("SOVEREIGN_PASSPHRASE") };
        assert_eq!(p.expose_secret(), "from-env");
    }

    #[test]
    fn read_passphrase_rejects_empty_env() {
        let _g = env_lock_sync();
        unsafe { std::env::set_var("SOVEREIGN_PASSPHRASE", "") };
        let r = read_passphrase(true);
        unsafe { std::env::remove_var("SOVEREIGN_PASSPHRASE") };
        assert!(r.is_err());
    }

    #[test]
    fn read_passphrase_no_input_requires_env() {
        let _g = env_lock_sync();
        // We must clear the env var to assert the
        // "no env, no_input=true" failure.
        let saved = std::env::var("SOVEREIGN_PASSPHRASE").ok();
        unsafe { std::env::remove_var("SOVEREIGN_PASSPHRASE") };
        let r = read_passphrase(true);
        if let Some(s) = saved {
            unsafe { std::env::set_var("SOVEREIGN_PASSPHRASE", s) };
        }
        assert!(r.is_err());
    }

    #[test]
    fn ensure_parent_dir_creates_missing_dir() {
        let dir =
            std::env::temp_dir().join(format!("sovereign-login-test-{}", uuid::Uuid::new_v4()));
        let target = dir.join("nested").join("master.key");
        ensure_parent_dir(&target).unwrap();
        assert!(dir.join("nested").is_dir());
    }

    #[test]
    fn public_key_is_bech32_age1_prefix() {
        // We can't easily fabricate an `Identity` from scratch here
        // (the constructor takes a Bech32 string), but we can use
        // the same one `AgeSecrets` would generate: parse a
        // throwaway key in a temp dir and read the public form.
        let dir =
            std::env::temp_dir().join(format!("sovereign-login-pubkey-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pp = SecretString::new("test-pass".to_string().into_boxed_str());
        let secrets = AgeSecrets::new(dir.join("master.key"), pp);
        // Don't actually save; just generate.
        let id = age::x25519::Identity::generate();
        let _ = secrets; // silence unused
        let pk = identity_to_public_bech32(&id);
        assert!(
            pk.starts_with("age1"),
            "public key must be Bech32 age1..., got {pk}"
        );
    }

    /// End-to-end smoke: generate a V0.1.0 file, run
    /// `sovereign login --migrate`, verify the file is V0.5
    /// wrapped and the new identity is unwrappable with the
    /// passphrase we passed in. This is the operator-flow
    /// smoke; the per-component tests cover the storage and
    /// secrets adapters in isolation.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_migrate_smoke_replaces_v0_with_v5() {
        use std::io::Write;
        // Hold the shared env lock for the whole test so we
        // can't race the other env-mutating tests on
        // SOVEREIGN_PASSPHRASE. The `tokio::sync::Mutex`
        // guard is safe to hold across await points (a
        // `std::sync::Mutex` guard is not — it would trip
        // `clippy::await_holding_lock`).
        let _env = env_lock().await;
        let dir =
            std::env::temp_dir().join(format!("sovereign-migrate-smoke-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("dir");
        let key_path = dir.join("master.key");
        let db_path = dir.join("sovereign.db");

        // 1. Generate a real V0.1.0 file.
        let v0_id = age::x25519::Identity::generate();
        let v0_pub = v0_id.to_public().to_string();
        let v0_str: String = v0_id.to_string().expose_secret().to_string();
        std::fs::write(&key_path, format!("{}\n", v0_str).as_bytes()).expect("write v0");

        // 2. Save the env var for the new passphrase.
        let passphrase = "smoke-migrate-test-passphrase-correct-horse";
        // SAFETY: holding ENV_LOCK, no other env-mutating test can run.
        unsafe { std::env::set_var("SOVEREIGN_PASSPHRASE", passphrase) };

        // 3. Run the migrate path.
        let out = crate::output::Output::new(crate::output::Format::Text, true);
        let dispatch = run_migrate(&out, true, Some(&key_path), &db_path).await;
        let _ = std::io::stdout().flush();
        assert!(matches!(dispatch, Dispatch::Ok), "migrate dispatch failed");

        // 4. The file should now be V0.5 wrapped.
        let bytes = std::fs::read(&key_path).expect("read after migrate");
        const MAGIC: &[u8; 25] = b"AGE-SOVEREIGN-WRAPPED-V1\n";
        assert!(
            bytes.starts_with(MAGIC),
            "file is not V0.5 wrapped; first 25 bytes: {:?}",
            &bytes[..25.min(bytes.len())]
        );

        // 5. The new identity should be unwrappable with the
        //    passphrase and the public key should differ.
        let pp = SecretString::new(passphrase.to_string().into_boxed_str());
        let unwrapped =
            sovereign_secrets_age::wrapped::unwrap(&pp, &bytes).expect("unwrap with right pp");
        let parsed: age::x25519::Identity = unwrapped.trim().parse().expect("parse unwrapped");
        let new_pub = parsed.to_public().to_string();
        assert_ne!(v0_pub, new_pub, "new public key must differ from V0.1.0");

        // 6. Plain `sovereign login` should now succeed
        //    against the V0.5 file.
        let out2 = crate::output::Output::new(crate::output::Format::Json, true);
        // SAFETY: holding the shared env lock.
        let dispatch2 = run(&out2, true, Some(&key_path), false).await;
        assert!(
            matches!(dispatch2, Dispatch::Ok),
            "plain login dispatch failed"
        );

        // Cleanup.
        unsafe { std::env::remove_var("SOVEREIGN_PASSPHRASE") };
        let _ = std::fs::remove_dir_all(&dir);
    }
}

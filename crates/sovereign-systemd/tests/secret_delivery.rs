// T2: secret delivery — values go to a 0600 EnvironmentFile, never
// into the world-readable systemd unit.

#![allow(clippy::await_holding_lock)]

use std::path::Path;

use sovereign_systemd::native;

fn creds_guard(tmp: &Path) -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: the integration test binary is single-purpose; the lock
    // serializes every mutation of SOVEREIGN_CREDS_DIR in this process.
    unsafe {
        std::env::set_var("SOVEREIGN_CREDS_DIR", tmp);
    }
    guard
}

#[tokio::test]
async fn secret_values_never_land_in_the_unit() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let _guard = creds_guard(tmp.path());

    let secret = "s3cr3t-value-must-not-leak";
    let env = vec![
        ("DATABASE_URL".to_string(), secret.to_string()),
        ("QUOTED".to_string(), "a \"b\" c".to_string()),
    ];

    let path = native::write_env_file("myapp", &env)
        .await
        .expect("write env file");
    assert_eq!(path, tmp.path().join("sovereign-myapp.env"));
    assert_eq!(native::env_file_path("myapp"), path);

    // File exists, is 0600 and contains the quoted values.
    let body = tokio::fs::read_to_string(&path).await.expect("read env");
    assert!(body.starts_with("DATABASE_URL=\"s3cr3t-value-must-not-leak\"\n"));
    assert!(body.contains("QUOTED=\"a \\\"b\\\" c\"\n"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path)
            .expect("stat env file")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "credential file must not be group/world readable");

        let dir_mode = std::fs::metadata(tmp.path())
            .expect("stat creds dir")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "creds dir must be private");
    }

    // The rendered unit references the file and contains no secret.
    let unit = native::render_unit(
        "myapp",
        "/opt/sovereign/apps/myapp/bin/myapp",
        "sovereign-myapp",
        Some(&path),
        None,
    );
    assert!(unit.contains(&format!("EnvironmentFile={}", path.display())));
    assert!(!unit.contains(secret));
    assert!(!unit.contains("Environment=DATABASE_URL"));

    // Removal cleans the credential file up.
    native::remove_env_file("myapp").await.expect("remove env");
    assert!(!path.exists());
    // Idempotent.
    native::remove_env_file("myapp").await.expect("remove twice");
}

#[tokio::test]
async fn invalid_env_values_are_rejected() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let _guard = creds_guard(tmp.path());

    let err = native::write_env_file(
        "bad app",
        &[("NEWLINE".to_string(), "a\nb".to_string())],
    )
    .await;
    assert!(err.is_err());
    assert!(!native::env_file_path("bad app").exists());
}

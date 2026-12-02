//! P19 migration safety lint. Destructive historical migrations are
//! grandfathered by exact SHA-256, not by filename alone.

use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

const HEAD: i64 = 62;
const HISTORICAL_GAPS: &[i64] = &[6, 10, 11, 12, 13, 34, 35];
const REBUILD_ALLOWLIST: &[(&str, &str)] = &[
    ("0005_secret_partial_unique.sql", "af3d1258814cfdd2900b94b28f5f62046b27e8528e1b74d0e6bb0b8a9a36e1b5"),
    ("0008_native_deploy_mode.sql", "09d8e86161eb48cd30387e441b3d0197755cda14cd0035e65b710c3a7bc886ae"),
    ("0015_servers_cloud.sql", "6fbbdea1d0eaca381ba999900728e83e01f92182a50bd5adbe320973dbfc145f"),
    ("0051_agent_command_step_key.sql", "aa78f1ee908c1b919b14bf1b7ee380f1dbf84f97b02f3cdba9e81a162b9718e4"),
];
const FOREIGN_KEY_PRAGMA_ALLOWLIST: &[(&str, &str)] = &[
    ("0005_secret_partial_unique.sql", "af3d1258814cfdd2900b94b28f5f62046b27e8528e1b74d0e6bb0b8a9a36e1b5"),
    ("0008_native_deploy_mode.sql", "09d8e86161eb48cd30387e441b3d0197755cda14cd0035e65b710c3a7bc886ae"),
    ("0029_orchestrator.sql", "37d9740eba1f3962581e1bcba8c21b7e18773cbd74384071300e34a7399efefc"),
];

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn strip_comments(source: &str) -> String {
    let mut output = String::with_capacity(source.len());
    let mut chars = source.chars().peekable();
    let mut block = false;
    while let Some(ch) = chars.next() {
        if block {
            if ch == '*' && chars.peek() == Some(&'/') {
                chars.next();
                block = false;
            } else if ch == '\n' {
                output.push('\n');
            }
            continue;
        }
        if ch == '-' && chars.peek() == Some(&'-') {
            chars.next();
            while let Some(next) = chars.next() {
                if next == '\n' {
                    output.push('\n');
                    break;
                }
            }
            continue;
        }
        if ch == '/' && chars.peek() == Some(&'*') {
            chars.next();
            block = true;
            continue;
        }
        output.push(ch);
    }
    output
}

fn exact_allowlisted(name: &str, digest: &str, list: &[(&str, &str)]) -> bool {
    list.iter().any(|(expected_name, expected_hash)| *expected_name == name && *expected_hash == digest)
}

fn validate_migrations(directory: &Path) -> Result<BTreeMap<i64, String>, String> {
    let mut versions = BTreeMap::new();
    for entry in fs::read_dir(directory).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) != Some("sql") {
            continue;
        }
        let name = path.file_name().and_then(|value| value.to_str()).ok_or("migration filename is not UTF-8")?;
        let (version_text, suffix) = name.split_once('_').ok_or_else(|| format!("invalid migration filename: {name}"))?;
        if version_text.len() != 4
            || !version_text.bytes().all(|byte| byte.is_ascii_digit())
            || suffix.is_empty()
            || suffix.strip_suffix(".sql").unwrap_or("").is_empty()
            || !suffix.strip_suffix(".sql").unwrap_or("").bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
        {
            return Err(format!("migration filename does not match NNNN_snake_case.sql: {name}"));
        }
        let version = version_text.parse::<i64>().map_err(|error| error.to_string())?;
        if versions.insert(version, name.to_string()).is_some() {
            return Err(format!("duplicate migration version {version}"));
        }

        let bytes = fs::read(&path).map_err(|error| error.to_string())?;
        let digest = sha256(&bytes);
        let sql = strip_comments(std::str::from_utf8(&bytes).map_err(|error| error.to_string())?).to_ascii_uppercase();
        let has_drop_table = sql.contains("DROP TABLE");
        let has_drop_column = sql.contains("DROP COLUMN");
        let has_rename = sql.contains("RENAME TO");
        let has_foreign_key_pragma = sql.contains("PRAGMA FOREIGN_KEYS");
        let has_non_add_alter = sql.lines().any(|line| {
            let line = line.trim_start();
            line.starts_with("ALTER TABLE") && !line.contains(" ADD COLUMN ")
        });

        let rebuild_file = exact_allowlisted(name, &digest, REBUILD_ALLOWLIST);
        if (has_drop_table || has_drop_column || has_rename || has_non_add_alter) && !rebuild_file {
            return Err(format!("unapproved destructive DDL in {name} (sha256 {digest})"));
        }
        if has_foreign_key_pragma && !exact_allowlisted(name, &digest, FOREIGN_KEY_PRAGMA_ALLOWLIST) {
            return Err(format!("unapproved PRAGMA foreign_keys in {name} (sha256 {digest})"));
        }
    }

    let actual: Vec<i64> = versions.keys().copied().collect();
    let max = actual.last().copied().ok_or("no SQL migrations found")?;
    if max != HEAD {
        return Err(format!("migration head is {max}, expected {HEAD}; update P19 head deliberately"));
    }
    let actual_gaps: Vec<i64> = (1..=HEAD).filter(|version| !versions.contains_key(version)).collect();
    if actual_gaps != HISTORICAL_GAPS {
        return Err(format!("migration gap set changed: {actual_gaps:?}; expected {HISTORICAL_GAPS:?}"));
    }
    Ok(versions)
}

#[test]
fn migrations_have_safe_ddl_and_historical_exceptions_are_exact() {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    let versions = validate_migrations(&directory).expect("migration lint must pass");
    let expected_allowlist: Vec<&str> = REBUILD_ALLOWLIST.iter().map(|(name, _)| *name).collect();
    let mut actual_allowlist: Vec<&str> = versions.values().filter(|name| {
        REBUILD_ALLOWLIST.iter().any(|(expected, _)| *expected == name.as_str())
    }).map(|name| name.as_str()).collect();
    actual_allowlist.sort_unstable();
    let mut expected_allowlist = expected_allowlist;
    expected_allowlist.sort_unstable();
    assert_eq!(actual_allowlist, expected_allowlist, "rebuild exception set is append-only and review-gated");
}

#[test]
fn linter_rejects_a_new_destructive_migration() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("0001_init.sql"), "CREATE TABLE ok (id INTEGER);\n").unwrap();
    fs::write(directory.path().join("0002_bad.sql"), "DROP TABLE ok;\n").unwrap();
    let error = validate_migrations(directory.path()).unwrap_err();
    assert!(error.contains("unapproved destructive DDL"), "{error}");
}

#[test]
fn linter_rejects_pragma_foreign_keys_outside_historical_exceptions() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("0001_init.sql"), "PRAGMA foreign_keys=OFF;\n").unwrap();
    let error = validate_migrations(directory.path()).unwrap_err();
    assert!(error.contains("unapproved PRAGMA foreign_keys"), "{error}");
}

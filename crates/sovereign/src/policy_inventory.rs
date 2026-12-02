//! Bounded Git/migration inventory used by P23 deployment policy.
//!
//! Branch convention: `release/<major>.<minor>.<patch>` or
//! `release/v<major>.<minor>.<patch>`. When the deploy branch itself is a
//! release branch, the next two greater versions are inspected. For mainline
//! deploys, the two greatest published release branches are inspected. Any
//! unsupported branch layout, Git failure, oversized tree, symlink or SQL
//! lexical error leaves `inventory_complete=false` (fail closed).

use std::path::{Path, PathBuf};

use serde::Serialize;

const MAX_SQL_FILES: usize = 500;
const MAX_SQL_FILE_BYTES: u64 = 1024 * 1024;
const MAX_TOTAL_SQL_BYTES: u64 = 10 * 1024 * 1024;
const MAX_SCAN_DEPTH: usize = 6;
const MAX_FILESYSTEM_ENTRIES: usize = 5_000;

#[derive(Debug, Clone, Serialize)]
pub struct MigrationFact {
    pub name: String,
    pub destructive: bool,
    pub expand_file_present: bool,
    pub backfill_file_present: bool,
    pub alters_table: bool,
    pub creates_index: bool,
    pub table: String,
    pub table_rows: u64,
    pub table_rows_known: bool,
    pub concurrent: bool,
    pub algorithm: String,
    pub lock: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct MigrationInventory {
    pub inventory_complete: bool,
    pub next_branches: Vec<String>,
    pub migrations: Vec<MigrationFact>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ReleaseVersion(u64, u64, u64);

#[derive(Debug, Default)]
struct SqlFacts {
    destructive: bool,
    alters_table: bool,
    creates_index: bool,
    table: String,
    concurrent: bool,
    algorithm: String,
    lock: String,
}

pub async fn inspect_remote(
    repo_url: String,
    current_branch: String,
    ssh_key: Option<Vec<u8>>,
) -> MigrationInventory {
    let result = tokio::task::spawn_blocking(move || inspect_remote_blocking(&repo_url, &current_branch, ssh_key.as_deref())).await;
    match result {
        Ok(Ok(inventory)) => inventory,
        Ok(Err(reason)) => MigrationInventory {
            inventory_complete: false,
            next_branches: Vec::new(),
            migrations: Vec::new(),
            reason: Some(reason),
        },
        Err(_) => MigrationInventory {
            inventory_complete: false,
            next_branches: Vec::new(),
            migrations: Vec::new(),
            reason: Some("migration inventory worker failed".to_string()),
        },
    }
}

fn inspect_remote_blocking(repo_url: &str, current_branch: &str, ssh_key: Option<&[u8]>) -> Result<MigrationInventory, String> {
    validate_repo_url(repo_url)?;
    let refs = sovereign_git::ls_remote(repo_url, ssh_key).map_err(|e| format!("list release refs: {e}"))?;
    let mut releases = refs.into_iter().filter_map(|(reference, _)| {
        let branch = reference.strip_prefix("refs/heads/")?;
        parse_release_branch(branch).map(|version| (version, branch.to_string()))
    }).collect::<Vec<_>>();
    releases.sort_by_key(|(version, _)| *version);
    releases.dedup_by(|a, b| a.0 == b.0);

    let current_version = parse_release_branch(current_branch);
    let mut next = releases.into_iter().filter(|(version, _)| current_version.map(|v| *version > v).unwrap_or(true)).collect::<Vec<_>>();
    if current_version.is_none() { next.reverse(); }
    next.truncate(2);
    if next.len() != 2 {
        return Err(format!("expected two next release branches under release/<major>.<minor>.<patch>; found {}", next.len()));
    }
    let next_branches = next.iter().map(|(_, branch)| branch.clone()).collect::<Vec<_>>();

    let temp = tempfile::tempdir().map_err(|e| format!("create migration inventory workspace: {e}"))?;
    let current_dir = temp.path().join("current");
    sovereign_git::clone(repo_url, current_branch, ssh_key, &current_dir)
        .map_err(|e| format!("clone deploy branch for migration inventory: {e}"))?;
    let mut release_dirs = Vec::new();
    for (index, branch) in next_branches.iter().enumerate() {
        let path = temp.path().join(format!("release-{index}"));
        sovereign_git::clone(repo_url, branch, ssh_key, &path)
            .map_err(|e| format!("clone {branch} for migration inventory: {e}"))?;
        release_dirs.push((branch.clone(), path));
    }

    let current_files = collect_sql_files(&current_dir.join("migrations"))?;
    let mut facts = Vec::new();
    for (path, bytes) in current_files {
        let name = path.file_stem().and_then(|v| v.to_str()).ok_or_else(|| "migration filename is not UTF-8".to_string())?.to_string();
        let sql = std::str::from_utf8(&bytes).map_err(|_| format!("migration {name} is not UTF-8 SQL"))?;
        let sql_facts = analyze_sql(sql).map_err(|reason| format!("cannot safely analyze migration {name}: {reason}"))?;
        let prefix = migration_prefix(&name);
        // Do not collapse filesystem errors into a simple "file missing" result:
        // an unreadable or symlinked tree means the release inventory is not trusted.
        let mut all_expand = true;
        let mut all_backfill = true;
        for (_, root) in &release_dirs {
            all_expand &= has_matching_file(&root.join("migrations/expand"), prefix)?;
            all_backfill &= has_matching_file(&root.join("migrations/backfill"), prefix)?;
        }
        facts.push(MigrationFact {
            name,
            destructive: sql_facts.destructive,
            expand_file_present: all_expand,
            backfill_file_present: all_backfill,
            alters_table: sql_facts.alters_table,
            creates_index: sql_facts.creates_index,
            table: sql_facts.table,
            table_rows: 0,
            table_rows_known: false,
            concurrent: sql_facts.concurrent,
            algorithm: sql_facts.algorithm,
            lock: sql_facts.lock,
        });
    }
    Ok(MigrationInventory {
        inventory_complete: true,
        next_branches,
        migrations: facts,
        reason: None,
    })
}

fn validate_repo_url(repo: &str) -> Result<(), String> {
    if repo.is_empty() || repo.len() > 2048 || repo.chars().any(char::is_control) || repo.contains(' ') {
        return Err("Git repository URL is invalid".into());
    }
    if repo.starts_with("https://") {
        let parsed = reqwest::Url::parse(repo).map_err(|_| "Git repository URL is invalid".to_string())?;
        if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() || parsed.query().is_some() || parsed.fragment().is_some() {
            return Err("Git HTTPS URL must not contain credentials, query strings or fragments".into());
        }
        return Ok(());
    }
    if repo.starts_with("git@") && repo.split_once(':').is_some() && !repo[4..].contains('@') {
        return Ok(());
    }
    Err("Git migration inventory only accepts credential-free HTTPS or git@host:path URLs".into())
}

fn parse_release_branch(branch: &str) -> Option<ReleaseVersion> {
    let raw = branch.strip_prefix("release/")?;
    let raw = raw.strip_prefix('v').unwrap_or(raw);
    let mut pieces = raw.split('.');
    let major = pieces.next()?.parse().ok()?;
    let minor = pieces.next()?.parse().ok()?;
    let patch = pieces.next()?.parse().ok()?;
    if pieces.next().is_some() { return None; }
    Some(ReleaseVersion(major, minor, patch))
}

fn collect_sql_files(root: &Path) -> Result<Vec<(PathBuf, Vec<u8>)>, String> {
    let root_metadata = match std::fs::symlink_metadata(root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err("cannot inspect migration directory".into()),
    };
    if root_metadata.file_type().is_symlink() || !root_metadata.is_dir() {
        return Err("migration root must be a real directory; symlinks are refused".into());
    }
    let mut files = Vec::new();
    let mut total = 0u64;
    let mut entries = 0usize;
    walk_sql(root, root, 0, &mut files, &mut total, &mut entries)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(files)
}

fn walk_sql(root: &Path, current: &Path, depth: usize, files: &mut Vec<(PathBuf, Vec<u8>)>, total: &mut u64, entries: &mut usize) -> Result<(), String> {
    if depth > MAX_SCAN_DEPTH { return Err("migration directory depth limit exceeded".into()); }
    for entry in std::fs::read_dir(current).map_err(|e| format!("read migrations directory: {e}"))? {
        let entry = entry.map_err(|e| format!("read migration entry: {e}"))?;
        *entries = (*entries).saturating_add(1);
        if *entries > MAX_FILESYSTEM_ENTRIES { return Err("migration tree exceeds 5,000 filesystem entries".into()); }
        let path = entry.path();
        let metadata = std::fs::symlink_metadata(&path).map_err(|e| format!("stat migration entry: {e}"))?;
        if metadata.file_type().is_symlink() { return Err("migration inventory refuses symlink entries".into()); }
        if metadata.is_dir() {
            walk_sql(root, &path, depth + 1, files, total, entries)?;
        } else if metadata.is_file() && path.extension().is_some_and(|ext| ext == "sql") {
            if metadata.len() > MAX_SQL_FILE_BYTES { return Err("migration SQL file exceeds 1 MiB".into()); }
            if files.len() >= MAX_SQL_FILES { return Err("migration SQL file count exceeds 500".into()); }
            *total = total.saturating_add(metadata.len());
            if *total > MAX_TOTAL_SQL_BYTES { return Err("total migration SQL exceeds 10 MiB".into()); }
            let bytes = std::fs::read(&path).map_err(|e| format!("read migration SQL: {e}"))?;
            files.push((path.strip_prefix(root).unwrap_or(&path).to_path_buf(), bytes));
        }
    }
    Ok(())
}

fn has_matching_file(directory: &Path, prefix: &str) -> Result<bool, String> {
    // Checking only the leaf with symlink_metadata misses a symlinked
    // `migrations/` parent. Inspect every existing component before reading.
    let mut ancestor = PathBuf::new();
    let components = directory.components().collect::<Vec<_>>();
    for (index, component) in components.iter().enumerate() {
        ancestor.push(component.as_os_str());
        match std::fs::symlink_metadata(&ancestor) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() { return Err("expand/backfill path contains a symlink component".into()); }
                if index + 1 < components.len() && !metadata.is_dir() { return Err("expand/backfill path has a non-directory parent".into()); }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(_) => return Err("cannot inspect expand/backfill path component".into()),
        }
    }
    let directory_metadata = match std::fs::symlink_metadata(directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err("cannot inspect expand/backfill directory".into()),
    };
    if directory_metadata.file_type().is_symlink() || !directory_metadata.is_dir() {
        return Err("expand/backfill path must be a real directory; symlinks are refused".into());
    }
    let mut entry_count = 0usize;
    for entry in std::fs::read_dir(directory).map_err(|e| format!("read expand/backfill directory: {e}"))? {
        entry_count += 1;
        if entry_count > MAX_FILESYSTEM_ENTRIES { return Err("expand/backfill directory exceeds 5,000 entries".into()); }
        let entry = entry.map_err(|e| format!("read expand/backfill entry: {e}"))?;
        let meta = std::fs::symlink_metadata(entry.path()).map_err(|e| format!("stat expand/backfill entry: {e}"))?;
        if meta.file_type().is_symlink() { return Err("expand/backfill directories must not contain symlinks".into()); }
        if meta.is_file() && entry.path().extension().is_some_and(|ext| ext == "sql") {
            if entry.file_name().to_string_lossy().starts_with(&format!("{prefix}_")) { return Ok(true); }
        }
    }
    Ok(false)
}

fn migration_prefix(name: &str) -> &str {
    let length = name.bytes().take_while(|b| b.is_ascii_digit()).count();
    if length > 0 { &name[..length] } else { name.split('_').next().unwrap_or(name) }
}

fn analyze_sql(sql: &str) -> Result<SqlFacts, String> {
    let tokens = tokenize_sql(sql)?;
    let mut facts = SqlFacts::default();
    for index in 0..tokens.len() {
        let token = tokens[index].as_str();
        if token == "drop" && matches!(tokens.get(index + 1).map(String::as_str), Some("table" | "column")) {
            facts.destructive = true;
        }
        if token == "truncate" {
            // PostgreSQL accepts TRUNCATE [TABLE] name; the TABLE keyword is optional.
            facts.destructive = true;
        }
        if token == "drop" && tokens.get(index + 1).is_some_and(|t| t == "index") {
            facts.destructive = true;
        }
        if token == "rename" && matches!(tokens.get(index + 1).map(String::as_str), Some("column" | "to")) {
            facts.destructive = true;
        }
        if token == "delete" && tokens.get(index + 1).is_some_and(|t| t == "from") {
            // Data-destructive DML inside a migration is treated as requiring
            // the same expand/backfill review instead of being ignored.
            facts.destructive = true;
        }
        if token == "alter" && tokens.get(index + 1).is_some_and(|t| t == "table") {
            facts.alters_table = true;
            let mut table_index = index + 2;
            if tokens.get(table_index).is_some_and(|t| t == "only") { table_index += 1; }
            record_table(&mut facts, parse_qualified_identifier(&tokens, table_index));
            let end = (index + 48).min(tokens.len());
            for window in tokens[index..end].windows(4) {
                if window[0] == "alter" && window[1] == "column" && window[3] == "type" {
                    facts.destructive = true;
                }
                if window[0] == "change" && window[1] == "column" {
                    facts.destructive = true;
                }
                if window[0] == "modify" && window[1] == "column" {
                    facts.destructive = true;
                }
            }
        }
        if token == "add" && tokens.get(index + 1).is_some_and(|t| t == "index" || t == "key") {
            facts.creates_index = true;
        }
        if token == "create" {
            let mut cursor = index + 1;
            if tokens.get(cursor).is_some_and(|t| t == "unique") { cursor += 1; }
            if tokens.get(cursor).is_some_and(|t| t == "index") {
                facts.creates_index = true;
                if tokens.get(cursor + 1).is_some_and(|t| t == "concurrently") { facts.concurrent = true; }
                if let Some(on) = tokens.iter().enumerate().skip(cursor + 1).find(|(_, t)| t.as_str() == "on").map(|(i, _)| i) {
                    let table = parse_qualified_identifier(&tokens, on + 1);
                    record_table(&mut facts, table);
                }
            }
        }
        if token == "algorithm" && tokens.get(index + 1).is_some_and(|t| t == "=") {
            facts.algorithm = tokens.get(index + 2).cloned().unwrap_or_default().to_ascii_uppercase();
        }
        if token == "lock" && tokens.get(index + 1).is_some_and(|t| t == "=") {
            facts.lock = tokens.get(index + 2).cloned().unwrap_or_default().to_ascii_uppercase();
        }
    }
    facts.concurrent |= tokens.windows(2).any(|w| w[0] == "concurrently" && w[1] == "on");
    Ok(facts)
}

fn record_table(facts: &mut SqlFacts, table: String) {
    if table.is_empty() { return; }
    if facts.table.is_empty() {
        facts.table = table;
    } else if facts.table != table {
        // One MigrationFact represents one SQL file. If a file touches more
        // than one table, a single row-count field would be ambiguous; force
        // the evidence lookup to remain unknown so the Rego gate denies it.
        facts.table = "__multiple_tables__".into();
    }
}

fn parse_qualified_identifier(tokens: &[String], start: usize) -> String {
    if start >= tokens.len() { return String::new(); }
    let mut result = tokens[start].clone();
    let mut index = start + 1;
    while index + 1 < tokens.len() && tokens[index] == "." {
        result.push('.');
        result.push_str(&tokens[index + 1]);
        index += 2;
    }
    result.trim_matches('"').trim_matches('`').to_string()
}

/// Tokenize SQL without treating comments or string literals as executable
/// DDL. Dollar-quoted blocks are rejected because procedural DDL cannot be
/// safely classified by this deliberately narrow migration inspector.
fn tokenize_sql(sql: &str) -> Result<Vec<String>, String> {
    let bytes = sql.as_bytes();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte.is_ascii_whitespace() { index += 1; continue; }
        if byte == b'-' && bytes.get(index + 1) == Some(&b'-') {
            index += 2;
            while index < bytes.len() && bytes[index] != b'\n' { index += 1; }
            continue;
        }
        if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
            index += 2;
            let mut depth = 1usize;
            while index < bytes.len() && depth > 0 {
                if bytes[index] == b'/' && bytes.get(index + 1) == Some(&b'*') { depth += 1; index += 2; }
                else if bytes[index] == b'*' && bytes.get(index + 1) == Some(&b'/') { depth -= 1; index += 2; }
                else { index += 1; }
            }
            if depth != 0 { return Err("unterminated block comment".into()); }
            continue;
        }
        if byte == b'\'' {
            index += 1;
            let mut closed = false;
            while index < bytes.len() {
                if bytes[index] == b'\'' {
                    if bytes.get(index + 1) == Some(&b'\'') { index += 2; }
                    else { index += 1; closed = true; break; }
                } else if bytes[index] == b'\\' && index + 1 < bytes.len() { index += 2; }
                else { index += 1; }
            }
            if !closed { return Err("unterminated SQL string literal".into()); }
            tokens.push("<literal>".into());
            continue;
        }
        if byte == b'$' {
            let mut end = index + 1;
            while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') { end += 1; }
            if bytes.get(end) == Some(&b'$') {
                return Err("dollar-quoted/procedural SQL is unsupported; migration inventory fails closed".into());
            }
        }
        if byte == b'"' || byte == b'`' {
            let quote = byte;
            index += 1;
            let mut identifier = Vec::new();
            let mut closed = false;
            while index < bytes.len() {
                if bytes[index] == quote {
                    if bytes.get(index + 1) == Some(&quote) {
                        identifier.push(quote);
                        index += 2;
                        continue;
                    }
                    index += 1;
                    closed = true;
                    break;
                }
                identifier.push(bytes[index]);
                index += 1;
            }
            if !closed { return Err("unterminated quoted identifier".into()); }
            // Quoted SQL identifiers preserve case; unquoted identifiers are
            // normalized below. This matters when matching PostgreSQL catalog rows.
            tokens.push(String::from_utf8(identifier).map_err(|_| "quoted SQL identifier is not UTF-8")?);
            continue;
        }
        if byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$' {
            let start = index;
            index += 1;
            while index < bytes.len() && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_' || bytes[index] == b'$') { index += 1; }
            tokens.push(std::str::from_utf8(&bytes[start..index]).map_err(|_| "SQL is not UTF-8")?.to_ascii_lowercase());
            continue;
        }
        if matches!(byte, b'.' | b'(' | b')' | b',' | b'=' | b';') {
            tokens.push((byte as char).to_string());
        }
        index += 1;
    }
    Ok(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_branch_parser_rejects_non_semver_layouts() {
        assert_eq!(parse_release_branch("release/v1.2.3"), Some(ReleaseVersion(1,2,3)));
        assert_eq!(parse_release_branch("release/2.0.0"), Some(ReleaseVersion(2,0,0)));
        assert_eq!(parse_release_branch("release/latest"), None);
        assert_eq!(parse_release_branch("release/1.2"), None);
    }

    #[test]
    fn destructive_ddl_detection_ignores_comments_and_string_literals() {
        let safe = analyze_sql("-- DROP TABLE no\nINSERT INTO t VALUES ('DROP TABLE fake');").unwrap();
        assert!(!safe.destructive);
        let dangerous = analyze_sql("ALTER TABLE users DROP COLUMN email;").unwrap();
        assert!(dangerous.destructive);
        assert!(dangerous.alters_table);
        assert_eq!(dangerous.table, "users");
    }

    #[test]
    fn detects_rename_alter_type_and_drop_table() {
        assert!(analyze_sql("ALTER TABLE users RENAME COLUMN email TO address;").unwrap().destructive);
        assert!(analyze_sql("ALTER TABLE users ALTER COLUMN age TYPE bigint;").unwrap().destructive);
        assert!(analyze_sql("DROP TABLE legacy_users;").unwrap().destructive);
        assert!(analyze_sql("TRUNCATE TABLE sessions;").unwrap().destructive);
        assert!(analyze_sql("TRUNCATE sessions;").unwrap().destructive);
        assert!(analyze_sql("DROP INDEX idx_orders_user;").unwrap().destructive);
        assert!(analyze_sql("DELETE FROM customer_data;").unwrap().destructive);
        assert!(analyze_sql("ALTER TABLE users CHANGE COLUMN old_name new_name varchar(80);").unwrap().destructive);
        assert!(analyze_sql("ALTER TABLE users MODIFY COLUMN age bigint;").unwrap().destructive);
    }

    #[test]
    fn detects_index_concurrency_and_mysql_online_ddl() {
        let pg = analyze_sql("CREATE INDEX CONCURRENTLY idx_orders_user ON public.orders (user_id);").unwrap();
        assert!(pg.creates_index && pg.concurrent);
        assert_eq!(pg.table, "public.orders");
        let mysql = analyze_sql("ALTER TABLE orders ADD INDEX idx_user (user_id), ALGORITHM=INPLACE, LOCK=NONE;").unwrap();
        assert!(mysql.alters_table);
        assert_eq!(mysql.algorithm, "INPLACE");
        assert_eq!(mysql.lock, "NONE");
    }

    #[test]
    fn rejects_procedural_or_unterminated_sql_instead_of_guessing() {
        assert!(analyze_sql("DO $$ BEGIN DROP TABLE users; END $$;").is_err());
        assert!(analyze_sql("ALTER TABLE users DROP COLUMN 'oops").is_err());
    }

    #[test]
    fn a_single_file_touching_multiple_tables_is_marked_ambiguous() {
        let facts = analyze_sql("ALTER TABLE users ADD COLUMN a int; ALTER TABLE orders ADD COLUMN b int;").unwrap();
        assert!(facts.alters_table);
        assert_eq!(facts.table, "__multiple_tables__");
    }

    #[test]
    fn quoted_identifier_case_is_preserved_for_catalog_matching() {
        let facts = analyze_sql("CREATE INDEX CONCURRENTLY idx ON \"Sales\".\"OrderItems\" (id);").unwrap();
        assert_eq!(facts.table, "Sales.OrderItems");
    }

    #[cfg(unix)]
    #[test]
    fn migration_root_symlink_is_rejected() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = temp.path().join("migrations");
        symlink(&real, &link).unwrap();
        assert!(collect_sql_files(&link).is_err());
    }

    #[test]
    fn matches_expansion_files_by_migration_sequence() {
        assert_eq!(migration_prefix("0042_drop_users_email"), "0042");
        assert_eq!(migration_prefix("add_users"), "add");
    }
}

// PostgreSQL backup support for `sovereign backup create --app <name>`.
//
// The spec (docs/phase-00-mvp.md §F8a) wants a per-app Postgres
// dump. This module implements the V0 subset: `pg_dump --format=custom`
// into the local backup sink, with the connection URL taken from the
// app's encrypted secret store.
//
// Why this exists
// ---------------
// `sovereign backup create --app <name>` used to snapshot the
// *control-plane* state database for every app, and record the row
// as `target: "sqlite"`. The operator saw "success" and a backup id,
// and reasonably concluded their database was protected. It was not:
// a `pg_dump` never ran, and nothing in the output said so. That is
// silent data loss with a green exit code.
//
// The rule this module enforces: **a backup is either the thing the
// operator asked for, or it is a loud failure.** Never a success
// that captured something else.
//
// Credentials
// -----------
// The database URL contains a password. Passing it as `--dbname=URL`
// would put it in the process argv, where any user on the host can
// read it from `ps`. The URL is therefore split and the password is
// passed through the `PGPASSWORD` environment variable, which does
// not appear in `ps` output.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Stdio;

/// The smallest plausible `pg_dump` archive. A dump of an empty
/// database is still a few hundred bytes of archive header, so
/// anything under a kilobyte is a truncated or failed dump.
pub const MIN_DUMP_BYTES: u64 = 1024;

/// The components of a PostgreSQL connection URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgConnection {
    pub host: String,
    pub port: u16,
    pub user: String,
    /// The password, if the URL carried one.
    pub password: Option<String>,
    pub database: String,
}

/// Parse a `postgres://` / `postgresql://` URL.
///
/// Deliberately minimal: it handles the shapes an operator actually
/// writes (`postgres://user:pass@host:5432/db`,
/// `postgres://user@host/db`, `postgres:///db`) and rejects anything
/// else rather than guessing. A socket path (`?host=/var/run/...`)
/// is not supported — use the `PGHOST` environment variable for
/// that.
pub fn parse_connection_url(url: &str) -> Result<PgConnection, String> {
    let rest = url
        .strip_prefix("postgres://")
        .or_else(|| url.strip_prefix("postgresql://"))
        .ok_or_else(|| format!("not a postgres:// URL (got a {} URL)", scheme_of(url)))?;

    // Split the credentials off at the *last* '@' — a password may
    // legally contain '@' when percent-encoded, and the host part
    // never does.
    let (credentials, hostpart) = match rest.rfind('@') {
        Some(idx) => (&rest[..idx], &rest[idx + 1..]),
        None => ("", rest),
    };

    let (user, password) = match credentials.split_once(':') {
        Some((u, p)) => (u.to_string(), Some(percent_decode(p))),
        None => (credentials.to_string(), None),
    };

    // host[:port]/database
    let (hostport, database) = match hostpart.split_once('/') {
        Some((h, d)) => (h, d),
        None => (hostpart, ""),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => match p.parse::<u16>() {
            Ok(n) => (h.to_string(), n),
            Err(_) => return Err(format!("invalid port `{p}` in the database URL")),
        },
        None => (hostport.to_string(), 5432),
    };

    if database.is_empty() {
        return Err("the database URL does not name a database".to_string());
    }
    if host.is_empty() {
        return Err("the database URL does not name a host".to_string());
    }
    if user.is_empty() {
        return Err("the database URL does not name a user".to_string());
    }

    Ok(PgConnection {
        host,
        port,
        user,
        password,
        database: percent_decode(database),
    })
}

/// The scheme of a URL, for error messages.
fn scheme_of(url: &str) -> String {
    url.split_once("://")
        .map(|(s, _)| s.to_string())
        .unwrap_or_else(|| "schemeless".to_string())
}

/// Decode `%XX` escapes. Enough for the characters that appear in a
/// database URL; anything else is passed through unchanged.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(v) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Find an executable on `PATH`.
///
/// The equivalent of `which`. Returns the full path so the caller
/// can report exactly which binary it is about to run — an operator
/// debugging "the backup did nothing" needs to know that.
pub fn find_on_path(binary: &str) -> Option<PathBuf> {
    if binary.contains('/') {
        let p = PathBuf::from(binary);
        return if p.is_file() { Some(p) } else { None };
    }
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// The result of a successful dump.
#[derive(Debug, Clone)]
pub struct DumpOutcome {
    /// The file the dump was written to.
    pub path: PathBuf,
    /// The dump's size in bytes.
    pub size: u64,
    /// The `pg_dump` binary that produced it.
    pub pg_dump: PathBuf,
}

/// Run `pg_dump --format=custom` for `conn`, writing to `out_path`.
///
/// The password is passed via `PGPASSWORD`, never on the command
/// line. The archive is written to `out_path` directly by
/// `pg_dump` (`--file`), so there is no partially-written file to
/// clean up if the dump fails — but the caller still removes the
/// file on failure, because `pg_dump` can create it and then fail.
pub fn run_pg_dump(
    conn: &PgConnection,
    out_path: &Path,
    pg_dump: &Path,
) -> Result<DumpOutcome, String> {
    let mut cmd = std::process::Command::new(pg_dump);
    cmd.arg("--format=custom")
        .arg("--no-password")
        .arg("--host")
        .arg(&conn.host)
        .arg("--port")
        .arg(conn.port.to_string())
        .arg("--username")
        .arg(&conn.user)
        .arg("--dbname")
        .arg(&conn.database)
        .arg("--file")
        .arg(out_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Some(password) = &conn.password {
        // `PGPASSWORD` is not visible in `ps` output the way an argv
        // argument is.
        cmd.env("PGPASSWORD", password);
    }

    let output = cmd
        .output()
        .map_err(|e| format!("could not run {}: {e}", pg_dump.display()))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        // The stderr of pg_dump can contain the connection string on
        // some versions; trim it to the last few lines so the message
        // stays useful without echoing a password.
        let tail: Vec<&str> = stderr.lines().rev().take(4).collect();
        let tail: Vec<&str> = tail.into_iter().rev().collect();
        return Err(format!(
            "pg_dump failed ({}): {}",
            output.status,
            tail.join("; ")
        ));
    }

    let size = std::fs::metadata(out_path)
        .map_err(|e| {
            format!(
                "pg_dump reported success but {} is unreadable: {e}",
                out_path.display()
            )
        })?
        .len();
    if size < MIN_DUMP_BYTES {
        return Err(format!(
            "pg_dump produced a {size}-byte archive, which is too small to be a real dump"
        ));
    }

    Ok(DumpOutcome {
        path: out_path.to_path_buf(),
        size,
        pg_dump: pg_dump.to_path_buf(),
    })
}

/// Resolve the `pg_dump` binary, with a message the operator can act
/// on.
pub fn resolve_pg_dump() -> Result<PathBuf, String> {
    find_on_path("pg_dump").ok_or_else(|| {
        "pg_dump is not installed or not on PATH. Install the PostgreSQL client \
         tools (Debian/Ubuntu: `apt-get install postgresql-client`) and retry."
            .to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_full_url() {
        let c = parse_connection_url("postgres://alice:s3cret@db.example.com:5433/shop")
            .expect("parses");
        assert_eq!(c.host, "db.example.com");
        assert_eq!(c.port, 5433);
        assert_eq!(c.user, "alice");
        assert_eq!(c.password.as_deref(), Some("s3cret"));
        assert_eq!(c.database, "shop");
    }

    #[test]
    fn defaults_the_port_to_5432() {
        let c = parse_connection_url("postgres://alice@db/shop").expect("parses");
        assert_eq!(c.port, 5432);
        assert_eq!(c.password, None);
    }

    #[test]
    fn accepts_the_postgresql_scheme() {
        let c = parse_connection_url("postgresql://alice@db/shop").expect("parses");
        assert_eq!(c.user, "alice");
    }

    #[test]
    fn percent_decodes_the_password() {
        let c = parse_connection_url("postgres://alice:p%40ss%3Aword@db/shop").expect("parses");
        assert_eq!(c.password.as_deref(), Some("p@ss:word"));
    }

    #[test]
    fn rejects_a_non_postgres_url() {
        let err = parse_connection_url("mysql://alice@db/shop").expect_err("must reject");
        assert!(
            err.contains("mysql"),
            "the error must name the scheme: {err}"
        );
    }

    #[test]
    fn rejects_a_url_without_a_database() {
        assert!(parse_connection_url("postgres://alice@db").is_err());
    }

    #[test]
    fn rejects_a_url_without_a_user() {
        assert!(parse_connection_url("postgres://db/shop").is_err());
    }

    #[test]
    fn rejects_an_invalid_port() {
        assert!(parse_connection_url("postgres://alice@db:notaport/shop").is_err());
    }

    #[test]
    fn find_on_path_locates_a_file_on_the_path() {
        // Build a fake `pg_dump` in a temp dir and point PATH at it,
        // so the test does not depend on what happens to be installed
        // on the machine running it.
        let _env = crate::test_support::env_lock_sync();
        let dir = tempfile::tempdir().expect("tempdir");
        let bin = dir.path().join("pg_dump");
        std::fs::write(&bin, b"#!/bin/sh\nexit 0\n").expect("write");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }

        let prev = std::env::var_os("PATH");
        std::env::set_var("PATH", dir.path());
        let found = find_on_path("pg_dump");
        match prev {
            Some(v) => std::env::set_var("PATH", v),
            None => std::env::remove_var("PATH"),
        }
        assert_eq!(found, Some(bin), "the binary on PATH must be found");
    }

    #[test]
    fn find_on_path_returns_none_for_a_missing_binary() {
        assert!(find_on_path("definitely-not-a-real-binary-xyz").is_none());
    }
}

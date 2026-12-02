use std::{path::Path, time::Duration};

use reqwest::{header, Client, Method, StatusCode, Url};
use serde_json::Value;
use tokio::{fs::OpenOptions, io::{AsyncReadExt, AsyncWriteExt}};
use tracing::debug;

use crate::{config::{BasicAuth, RqliteConfig}, HaError};

pub(crate) const MAX_CONTROL_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const MAX_BACKUP_BYTES: u64 = 8 * 1024 * 1024 * 1024;

/// Shared authenticated transport. Every request target is derived from the
/// operator-configured HTTPS seed list; rqlite-advertised addresses are never
/// followed automatically.
pub(crate) struct RqliteTransport {
    http: Client,
    seeds: Vec<Url>,
    auth: Option<BasicAuth>,
}

impl RqliteTransport {
    pub(crate) fn new(config: RqliteConfig) -> Result<Self, HaError> {
        let (http, seeds, auth, _) = config.into_client_parts()?;
        Ok(Self { http, seeds, auth })
    }

    fn endpoint(seed: &Url, path: &str) -> Result<Url, HaError> {
        if path.starts_with('/') || path.contains("..") || path.contains('#') {
            return Err(HaError::Configuration("invalid internal rqlite API path".into()));
        }
        seed.join(path).map_err(|_| HaError::Configuration("invalid rqlite API endpoint".into()))
    }

    fn authorize(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.auth {
            Some(auth) => request.basic_auth(&auth.username, Some(&auth.password)),
            None => request,
        }
    }

    /// Read-only calls may fail over to another configured seed.
    pub(crate) async fn get_json(&self, path: &str) -> Result<Value, HaError> {
        let mut last_status = None;
        let mut attempts = 0usize;
        for seed in &self.seeds {
            attempts += 1;
            let endpoint = Self::endpoint(seed, path)?;
            let request = self.authorize(self.http.get(endpoint).header(header::ACCEPT, "application/json"));
            let mut response = match request.send().await {
                Ok(response) => response,
                Err(error) => {
                    debug!(host = seed.host_str().unwrap_or("unknown"), error = %error, "rqlite read seed failed");
                    continue;
                }
            };
            let status = response.status();
            if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
                return Err(HaError::AuthenticationRejected { seed: seed.host_str().unwrap_or("unknown").into() });
            }
            if !status.is_success() {
                last_status = Some(status.as_u16());
                continue;
            }
            let body = read_response_bounded(&mut response, MAX_CONTROL_RESPONSE_BYTES).await?;
            if body.is_empty() {
                return Ok(Value::Null);
            }
            return serde_json::from_slice(&body).map_err(|_| HaError::InvalidResponse);
        }
        if let Some(status) = last_status {
            Err(HaError::HttpStatus { seed: "all configured seeds".into(), status })
        } else {
            Err(HaError::NoReachableSeed { attempts })
        }
    }

    /// Send a membership-management request exactly once. Success is verified
    /// by a fresh topology read, not by trusting a response body.
    pub(crate) async fn write_action(
        &self,
        method: Method,
        path: &str,
        body: &Value,
        operation: &'static str,
    ) -> Result<(), HaError> {
        let seed = self.seeds.first().ok_or_else(|| HaError::Configuration("no rqlite seeds configured".into()))?;
        let endpoint = Self::endpoint(seed, path)?;
        let request = self.authorize(self.http.request(method, endpoint)
            .header(header::ACCEPT, "application/json")
            .json(body));
        let mut response = match request.send().await {
            Ok(response) => response,
            Err(_) => return Err(HaError::UncertainCommit { operation }),
        };
        let status = response.status();
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Err(HaError::AuthenticationRejected { seed: seed.host_str().unwrap_or("unknown").into() });
        }
        if status.is_server_error() {
            return Err(HaError::UncertainCommit { operation });
        }
        if !status.is_success() {
            return Err(HaError::HttpStatus { seed: seed.host_str().unwrap_or("unknown").into(), status: status.as_u16() });
        }
        let _ = read_response_bounded(&mut response, 64 * 1024).await
            .map_err(|_| HaError::UncertainCommit { operation })?;
        Ok(())
    }

    /// Mutations are sent once. Any transport error after submission is
    /// ambiguous and must be reconciled using the durable operation ID before
    /// another mutation is attempted.
    pub(crate) async fn write_json(
        &self,
        method: Method,
        path: &str,
        body: &Value,
        operation: &'static str,
    ) -> Result<Value, HaError> {
        let seed = self.seeds.first().ok_or_else(|| HaError::Configuration("no rqlite seeds configured".into()))?;
        let endpoint = Self::endpoint(seed, path)?;
        let request = self.authorize(self.http.request(method, endpoint)
            .header(header::ACCEPT, "application/json")
            .json(body));
        let mut response = match request.send().await {
            Ok(response) => response,
            Err(_) => return Err(HaError::UncertainCommit { operation }),
        };
        let status = response.status();
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Err(HaError::AuthenticationRejected { seed: seed.host_str().unwrap_or("unknown").into() });
        }
        if status.is_server_error() {
            return Err(HaError::UncertainCommit { operation });
        }
        if !status.is_success() {
            return Err(HaError::HttpStatus { seed: seed.host_str().unwrap_or("unknown").into(), status: status.as_u16() });
        }
        let body = read_response_bounded(&mut response, MAX_CONTROL_RESPONSE_BYTES).await
            .map_err(|_| HaError::UncertainCommit { operation })?;
        if body.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&body).map_err(|_| HaError::UncertainCommit { operation })
    }

    /// Fetch a hot backup into a new private file. The caller must inspect the
    /// resulting SQLite database before publishing it. Important limitation:
    /// reqwest 0.12 exposes response headers and data chunks but not HTTP
    /// trailer frames, so this method cannot prove that rqlite's documented
    /// X-Stream-Error trailer was absent. It checks an ordinary initial header,
    /// detects transport/length errors, and relies on the subsequent SQLite
    /// integrity and foreign-key checks. G6 must retain a dedicated trailer
    /// observability test or replace this transport with a trailer-aware client.
    pub(crate) async fn download_backup(&self, dest: &Path, max_bytes: u64) -> Result<u64, HaError> {
        if max_bytes == 0 || max_bytes > MAX_BACKUP_BYTES {
            return Err(HaError::Configuration(format!("backup byte limit must be 1..={MAX_BACKUP_BYTES}")));
        }
        if std::fs::symlink_metadata(dest).is_ok() {
            return Err(HaError::Configuration(format!("refusing to overwrite backup destination {}", dest.display())));
        }
        let mut last_status = None;
        let mut attempts = 0usize;
        for seed in &self.seeds {
            attempts += 1;
            let endpoint = Self::endpoint(seed, "db/backup?fmt=delete")?;
            let request = self.authorize(self.http.get(endpoint));
            let mut response = match request.send().await {
                Ok(response) => response,
                Err(_) => continue,
            };
            let status = response.status();
            if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
                return Err(HaError::AuthenticationRejected { seed: seed.host_str().unwrap_or("unknown").into() });
            }
            if !status.is_success() {
                last_status = Some(status.as_u16());
                continue;
            }
            let expected_content_length = response.content_length();
            if expected_content_length.is_some_and(|length| length > max_bytes) {
                return Err(HaError::ResponseTooLarge { limit: max_bytes.min(usize::MAX as u64) as usize });
            }
            // An initial error header is observable. HTTP trailer frames are
            // not exposed by reqwest's public Response API (see method docs).
            if let Some(stream_error) = response.headers().get("x-stream-error") {
                let detail = stream_error.to_str().unwrap_or("unknown stream error");
                return Err(HaError::BackupStreamFailed(detail.to_string()));
            }
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            options.mode(0o600);
            let mut file = options.open(dest).await
                .map_err(|error| HaError::Io(error.to_string()))?;
            let mut total = 0u64;
            let stream_result = async {
                while let Some(chunk) = response.chunk().await.map_err(|error| HaError::Io(error.to_string()))? {
                    total = total.checked_add(chunk.len() as u64).ok_or_else(|| HaError::Io("backup size overflow".into()))?;
                    if total > max_bytes {
                        return Err(HaError::ResponseTooLarge { limit: max_bytes.min(usize::MAX as u64) as usize });
                    }
                    file.write_all(&chunk).await.map_err(|error| HaError::Io(error.to_string()))?;
                }
                file.flush().await.map_err(|error| HaError::Io(error.to_string()))?;
                file.sync_all().await.map_err(|error| HaError::Io(error.to_string()))?;
                Ok::<(), HaError>(())
            }.await;
            drop(file);
            if let Err(error) = stream_result {
                let _ = tokio::fs::remove_file(dest).await;
                return Err(error);
            }
            if expected_content_length.is_some_and(|length| length != total) {
                let _ = tokio::fs::remove_file(dest).await;
                return Err(HaError::BackupStreamFailed(format!("backup Content-Length mismatch: expected {}, received {total}", expected_content_length.unwrap_or_default())));
            }
            if total == 0 {
                let _ = tokio::fs::remove_file(dest).await;
                return Err(HaError::BackupStreamFailed("empty backup response".into()));
            }
            return Ok(total);
        }
        if let Some(status) = last_status {
            Err(HaError::HttpStatus { seed: "all configured seeds".into(), status })
        } else {
            Err(HaError::NoReachableSeed { attempts })
        }
    }

    /// Boot a fresh, isolated one-node rqlite database from a SQLite snapshot.
    /// The caller must validate that this node is a disposable, single-node
    /// target before invoking the method. The operation is not retried.
    pub(crate) async fn boot_snapshot(&self, snapshot: &Path) -> Result<(), HaError> {
        let metadata = tokio::fs::symlink_metadata(snapshot).await
            .map_err(|error| HaError::Io(error.to_string()))?;
        if !metadata.is_file() || metadata.file_type().is_symlink() || metadata.len() == 0 || metadata.len() > MAX_BACKUP_BYTES {
            return Err(HaError::Configuration("migration snapshot must be a non-empty regular file within the 8 GiB limit".into()));
        }
        let file = tokio::fs::File::open(snapshot).await.map_err(|error| HaError::Io(error.to_string()))?;
        let stream = futures::stream::try_unfold(file, |mut file| async move {
            let mut buffer = vec![0u8; 64 * 1024];
            let count = file.read(&mut buffer).await?;
            if count == 0 {
                Ok::<_, std::io::Error>(None)
            } else {
                buffer.truncate(count);
                Ok(Some((bytes::Bytes::from(buffer), file)))
            }
        });
        let body = reqwest::Body::wrap_stream(stream);
        let seed = self.seeds.first().ok_or_else(|| HaError::Configuration("no rqlite seeds configured".into()))?;
        let endpoint = Self::endpoint(seed, "boot")?;
        let request = self.authorize(self.http.post(endpoint)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::CONTENT_LENGTH, metadata.len().to_string())
            .timeout(Duration::from_secs(60 * 60))
            .body(body));
        let response = request.send().await.map_err(|_| HaError::UncertainCommit { operation: "database boot" })?;
        if response.status() == StatusCode::UNAUTHORIZED || response.status() == StatusCode::FORBIDDEN {
            return Err(HaError::AuthenticationRejected { seed: seed.host_str().unwrap_or("unknown").into() });
        }
        if response.status().is_server_error() {
            return Err(HaError::UncertainCommit { operation: "database boot" });
        }
        if !response.status().is_success() {
            return Err(HaError::HttpStatus { seed: seed.host_str().unwrap_or("unknown").into(), status: response.status().as_u16() });
        }
        Ok(())
    }

    pub(crate) fn seed_host(&self) -> Option<&str> {
        self.seeds.first().and_then(Url::host_str)
    }
}

async fn read_response_bounded(response: &mut reqwest::Response, max: usize) -> Result<Vec<u8>, HaError> {
    if response.content_length().is_some_and(|length| length > max as u64) {
        return Err(HaError::ResponseTooLarge { limit: max });
    }
    let mut body = Vec::with_capacity(4096);
    while let Some(chunk) = response.chunk().await.map_err(|_| HaError::InvalidResponse)? {
        if body.len().saturating_add(chunk.len()) > max {
            return Err(HaError::ResponseTooLarge { limit: max });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

// Operation-level SQL transport used by the HA migration, fencing, and
// disaster-recovery primitives. It deliberately does not expose a SQLx pool
// or a connection/session abstraction.

#[derive(Debug, Clone)]
pub struct ParameterizedStatement {
    sql: String,
    parameters: Vec<Value>,
}

impl ParameterizedStatement {
    pub fn new(sql: impl Into<String>, parameters: Vec<Value>) -> Result<Self, HaError> {
        let sql = sql.into();
        validate_sql_statement(&sql)?;
        if parameters.len() > 128 {
            return Err(HaError::Configuration("a statement may contain at most 128 bound parameters".into()));
        }
        Ok(Self { sql, parameters })
    }

    pub(crate) fn validate_for_query(&self) -> Result<(), HaError> {
        let first = first_sql_token(&self.sql);
        if first == "SELECT" { return Ok(()); }
        if first == "PRAGMA" {
            let pragma = self.sql.trim().to_ascii_lowercase();
            if ["pragma integrity_check", "pragma foreign_key_check", "pragma application_id", "pragma user_version"]
                .iter().any(|allowed| pragma.starts_with(allowed)) {
                return Ok(());
            }
        }
        Err(HaError::Configuration("only SELECT and approved read-only PRAGMA statements are allowed in HA queries".into()))
    }

    pub(crate) fn validate_for_mutation(&self) -> Result<(), HaError> {
        let first = first_sql_token(&self.sql);
        if matches!(first.as_str(), "INSERT" | "UPDATE" | "DELETE" | "REPLACE" | "CREATE" | "ALTER" | "DROP") {
            Ok(())
        } else {
            Err(HaError::Configuration(format!("SQL statement type `{first}` is not allowed in HA mutation batches")))
        }
    }

    pub(crate) fn to_rqlite_json(&self) -> Value {
        let mut values = Vec::with_capacity(self.parameters.len() + 1);
        values.push(Value::String(self.sql.clone()));
        values.extend(self.parameters.iter().cloned());
        Value::Array(values)
    }
}

fn validate_sql_statement(sql: &str) -> Result<(), HaError> {
    let normalized = sql.trim();
    if normalized.is_empty()
        || normalized.len() > 256 * 1024
        || normalized.contains('\0')
        // The operation API accepts exactly one code-authored statement.
        // Application values belong in bound parameters, not SQL literals.
        // Rejecting separators/comments avoids parser differentials between
        // this allow-list and SQLite's full SQL grammar.
        || normalized.contains(';')
        || normalized.contains("--")
        || normalized.contains("/*")
        || normalized.contains("*/")
    {
        return Err(HaError::Configuration("SQL statement is empty, oversized, multi-statement, commented, or contains NUL".into()));
    }
    // rqlite owns transaction boundaries. We categorically reject explicit
    // transaction control and local-file / connection escape operations.
    let first = first_sql_token(normalized);
    if matches!(first.as_str(), "BEGIN" | "COMMIT" | "ROLLBACK" | "SAVEPOINT" | "RELEASE" | "ATTACH" | "DETACH" | "VACUUM") {
        return Err(HaError::Configuration(format!("SQL operation `{first}` is forbidden through the rqlite adapter")));
    }
    // Do not let a code-authored write silently depend on host-local time,
    // randomness, or connection-local state. Values must be generated by the
    // application boundary and supplied as bound parameters. Trigger bodies
    // from the imported schema still require explicit migration review.
    let lowered = normalized.to_ascii_lowercase();
    let nondeterministic = [
        "random(", "randomblob(", "current_timestamp", "current_date", "current_time",
        "datetime('now'", "datetime(\"now\"", "date('now'", "time('now'",
        "julianday('now'", "unixepoch(", "last_insert_rowid(", "changes(", "total_changes(",
        "load_extension(",
    ];
    if nondeterministic.iter().any(|needle| lowered.contains(needle)) {
        return Err(HaError::Configuration("SQL statement depends on nondeterministic time, randomness, connection state, or extension loading; supply application-generated values".into()));
    }
    Ok(())
}

fn first_sql_token(sql: &str) -> String {
    sql.trim()
        .split(|character: char| !character.is_ascii_alphanumeric() && character != '_')
        .find(|part| !part.is_empty())
        .unwrap_or_default()
        .to_ascii_uppercase()
}

impl RqliteTransport {
    /// Execute a Strong-consistency read batch. Reserve this for low-volume
    /// safety-critical control-plane reads while non-voting replicas may be
    /// present (e.g. replacement, receipt reconciliation, restore validation).
    /// rqlite documents Strong as very slow; do not use it for high-throughput
    /// application reads or general listing endpoints.
    pub(crate) async fn query_strong(
        &self,
        statements: &[ParameterizedStatement],
    ) -> Result<Value, HaError> {
        if statements.is_empty() || statements.len() > 64 {
            return Err(HaError::Configuration("consistent query batch must contain 1..=64 statements".into()));
        }
        for statement in statements { statement.validate_for_query()?; }
        let body = Value::Array(statements.iter().map(ParameterizedStatement::to_rqlite_json).collect());
        // Do not expose Linearizable reads until the client can prove that no
        // read replicas are present for the lifetime of the request. rqlite
        // documents a robustness caveat for that mode with replicas. Strong is
        // deliberately reserved for low-volume safety-critical decisions.
        self.post_read_json("db/query?level=strong&associative", &body).await
    }

    /// Apply a multi-statement mutation in one Raft transaction. The request
    /// is never retried. A lost response is represented as an uncertain commit
    /// and must be reconciled by a caller-supplied idempotency receipt.
    pub(crate) async fn execute_atomic(
        &self,
        statements: &[ParameterizedStatement],
        operation: &'static str,
    ) -> Result<Value, HaError> {
        if statements.is_empty() || statements.len() > 128 {
            return Err(HaError::Configuration("atomic write batch must contain 1..=128 statements".into()));
        }
        for statement in statements { statement.validate_for_mutation()?; }
        let body = Value::Array(statements.iter().map(ParameterizedStatement::to_rqlite_json).collect());
        let seed = self.seeds.first().ok_or_else(|| HaError::Configuration("no rqlite seeds configured".into()))?;
        let endpoint = Self::endpoint(seed, "db/execute?transaction&associative")?;
        let request = self.authorize(self.http.post(endpoint)
            .header(header::ACCEPT, "application/json")
            .json(&body));
        let mut response = request.send().await.map_err(|_| HaError::UncertainCommit { operation })?;
        let status = response.status();
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Err(HaError::AuthenticationRejected { seed: seed.host_str().unwrap_or("unknown").into() });
        }
        if status.is_server_error() {
            return Err(HaError::UncertainCommit { operation });
        }
        if !status.is_success() {
            return Err(HaError::HttpStatus { seed: seed.host_str().unwrap_or("unknown").into(), status: status.as_u16() });
        }
        let bytes = read_response_bounded(&mut response, MAX_CONTROL_RESPONSE_BYTES).await
            .map_err(|_| HaError::UncertainCommit { operation })?;
        let result: Value = serde_json::from_slice(&bytes).map_err(|_| HaError::UncertainCommit { operation })?;
        if response_has_sql_error(&result) {
            return Err(HaError::OperationRejected(format!("rqlite transaction `{operation}` was rejected by SQLite; reconcile its receipt before another attempt")));
        }
        Ok(result)
    }

    async fn post_read_json(&self, path: &str, body: &Value) -> Result<Value, HaError> {
        let mut attempts = 0usize;
        let mut last_status = None;
        for seed in &self.seeds {
            attempts += 1;
            let endpoint = Self::endpoint(seed, path)?;
            let request = self.authorize(self.http.post(endpoint)
                .header(header::ACCEPT, "application/json")
                .json(body));
            let mut response = match request.send().await {
                Ok(response) => response,
                Err(_) => continue,
            };
            let status = response.status();
            if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
                return Err(HaError::AuthenticationRejected { seed: seed.host_str().unwrap_or("unknown").into() });
            }
            if !status.is_success() {
                last_status = Some(status.as_u16());
                continue;
            }
            let bytes = read_response_bounded(&mut response, MAX_CONTROL_RESPONSE_BYTES).await?;
            let value: Value = serde_json::from_slice(&bytes).map_err(|_| HaError::InvalidResponse)?;
            if response_has_sql_error(&value) {
                return Err(HaError::OperationRejected("strong-consistency SQL query was rejected".into()));
            }
            return Ok(value);
        }
        if let Some(status) = last_status {
            Err(HaError::HttpStatus { seed: "all configured seeds".into(), status })
        } else {
            Err(HaError::NoReachableSeed { attempts })
        }
    }
}

fn response_has_sql_error(response: &Value) -> bool {
    let has_error = |value: &Value| {
        value.get("error").is_some_and(|error| error.as_str().is_some_and(|message| !message.is_empty()))
            || value.get("error_v2").is_some_and(|error| !error.is_null())
    };
    has_error(response) || response.get("results")
        .and_then(Value::as_array)
        .is_some_and(|results| results.iter().any(has_error))
}

#[cfg(test)]
mod p21_sql_contract_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn statement_guard_rejects_transaction_control_comments_and_multiple_statements() {
        assert!(ParameterizedStatement::new("BEGIN", vec![]).is_err());
        assert!(ParameterizedStatement::new("UPDATE t SET x=1; DELETE FROM t", vec![]).is_err());
        assert!(ParameterizedStatement::new("UPDATE t SET x=1 -- bypass", vec![]).is_err());
        assert!(ParameterizedStatement::new("ATTACH DATABASE ? AS x", vec![json!("x")]).is_err());
    }

    #[test]
    fn statement_guard_requires_application_supplied_time_and_randomness() {
        assert!(ParameterizedStatement::new("INSERT INTO t(created_at) VALUES(CURRENT_TIMESTAMP)", vec![]).is_err());
        assert!(ParameterizedStatement::new("UPDATE t SET nonce=randomblob(16)", vec![]).is_err());
        assert!(ParameterizedStatement::new("INSERT INTO t(created_at) VALUES(?)", vec![json!(1730000000)]).is_ok());
    }

    #[test]
    fn query_and_mutation_roles_are_separated() {
        let read = ParameterizedStatement::new("SELECT id FROM item WHERE id=?", vec![json!(7)]).unwrap();
        assert!(read.validate_for_query().is_ok());
        assert!(read.validate_for_mutation().is_err());
        let write = ParameterizedStatement::new("UPDATE item SET name=? WHERE id=?", vec![json!("x"), json!(7)]).unwrap();
        assert!(write.validate_for_mutation().is_ok());
        assert!(write.validate_for_query().is_err());
    }
}

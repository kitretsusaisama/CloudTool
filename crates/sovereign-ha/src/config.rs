use std::{env, fs, path::Path, time::Duration};

use reqwest::{Certificate, Client, Identity, Url};

use crate::HaError;

/// P21's supported production topology is three voting nodes.
pub const EXPECTED_VOTERS: usize = 3;
const MAX_SEEDS: usize = 3;
const MAX_PEM_BYTES: u64 = 1024 * 1024;

/// Basic authentication credentials. Intentionally not `Debug` or `Serialize`.
#[derive(Clone)]
pub(crate) struct BasicAuth {
    pub(crate) username: String,
    pub(crate) password: String,
}

/// Validated client configuration. Secrets are never included in diagnostics.
pub struct RqliteConfig {
    pub(crate) seed_urls: Vec<Url>,
    pub(crate) basic_auth: Option<BasicAuth>,
    pub(crate) ca_certificate: Option<Certificate>,
    pub(crate) client_identity: Option<Identity>,
    pub(crate) request_timeout: Duration,
    pub expected_voters: usize,
}

impl RqliteConfig {
    /// Read P21 settings from the process environment.
    ///
    /// Required:
    /// - `SOVEREIGN_HA_SEEDS`: comma-separated HTTPS API origins (one to three).
    /// - `SOVEREIGN_HA_USERNAME` and `SOVEREIGN_HA_PASSWORD`: dedicated status ACL
    ///   identity; the server-side deployment enables ACL authentication.
    /// - `SOVEREIGN_HA_CLIENT_IDENTITY`: PEM file containing the client certificate
    ///   and private key; the server-side deployment requires mTLS.
    /// - `SOVEREIGN_HA_CA_CERT`: PEM CA bundle used to validate the server chain.
    pub fn from_env() -> Result<Self, HaError> {
        Self::from_env_with_prefix("SOVEREIGN_HA")
    }

    /// Load an independently credentialed operator identity. The common seed
    /// list and private CA remain shared, while username, password, and client
    /// identity are scoped to the caller's role prefix.
    pub fn admin_from_env() -> Result<Self, HaError> {
        Self::from_env_with_prefix("SOVEREIGN_HA_ADMIN")
    }

    pub fn membership_from_env() -> Result<Self, HaError> {
        Self::from_env_with_prefix("SOVEREIGN_HA_MEMBERSHIP")
    }

    pub fn load_from_env() -> Result<Self, HaError> {
        Self::from_env_with_prefix("SOVEREIGN_HA_LOAD")
    }

    pub fn backup_from_env() -> Result<Self, HaError> {
        Self::from_env_with_prefix("SOVEREIGN_HA_BACKUP")
    }

    pub fn data_from_env() -> Result<Self, HaError> {
        Self::from_env_with_prefix("SOVEREIGN_HA_DATA")
    }

    fn from_env_with_prefix(prefix: &str) -> Result<Self, HaError> {
        let raw_seeds = env::var("SOVEREIGN_HA_SEEDS").map_err(|_| {
            HaError::Configuration("SOVEREIGN_HA_SEEDS is required".to_string())
        })?;
        // P21's supplied rqlite service template enables both ACL authentication
        // and HTTP mTLS. Requiring both here prevents a configuration that can
        // satisfy only one half of the server's authentication contract.
        let seed_urls = parse_seed_urls(&raw_seeds)?;
        let username_key = format!("{prefix}_USERNAME");
        let password_key = format!("{prefix}_PASSWORD");
        let identity_key = format!("{prefix}_CLIENT_IDENTITY");
        let username = env::var(&username_key).map_err(|_| {
            HaError::Configuration(format!("{username_key} is required"))
        })?;
        let password = env::var(&password_key).map_err(|_| {
            HaError::Configuration(format!("{password_key} is required"))
        })?;
        if username.trim().is_empty()
            || username != username.trim()
            || username.len() > 256
            || username.contains(':')
            || username.chars().any(char::is_control)
            || password.is_empty()
            || password.len() > 4096
            || password.chars().any(char::is_control)
        {
            return Err(HaError::Configuration(
                "SOVEREIGN_HA_USERNAME must be a valid Basic Auth user ID and credentials "
                    .to_string()
                    + "must be within configured bounds",
            ));
        }
        let basic_auth = Some(BasicAuth { username, password });

        let identity_path = env::var(&identity_key).map_err(|_| {
            HaError::Configuration(format!("{identity_key} is required for HTTP mTLS"))
        })?;
        let pem = read_bounded_file(&identity_path, "client identity")?;
        let client_identity = Some(
            Identity::from_pem(&pem).map_err(|error| HaError::Tls(error.to_string()))?,
        );

        let ca_path = env::var("SOVEREIGN_HA_CA_CERT").map_err(|_| {
            HaError::Configuration(
                "SOVEREIGN_HA_CA_CERT is required for private-PKI verification".into(),
            )
        })?;
        let ca_pem = read_bounded_file(&ca_path, "CA certificate")?;
        let ca_certificate = Some(
            Certificate::from_pem(&ca_pem).map_err(|error| HaError::Tls(error.to_string()))?,
        );

        Ok(Self {
            seed_urls,
            basic_auth,
            ca_certificate,
            client_identity,
            request_timeout: Duration::from_secs(5),
            expected_voters: EXPECTED_VOTERS,
        })
    }

    pub(crate) fn into_client_parts(
        self,
    ) -> Result<(Client, Vec<Url>, Option<BasicAuth>, usize), HaError> {
        let mut builder = Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .timeout(self.request_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("sovereign-ha/", env!("CARGO_PKG_VERSION")));
        if let Some(certificate) = self.ca_certificate {
            builder = builder.add_root_certificate(certificate);
        }
        if let Some(identity) = self.client_identity {
            builder = builder.identity(identity);
        }
        let http = builder.build().map_err(|error| HaError::Tls(error.to_string()))?;
        Ok((http, self.seed_urls, self.basic_auth, self.expected_voters))
    }
}

fn read_bounded_file(path: &str, label: &str) -> Result<Vec<u8>, HaError> {
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        HaError::Configuration(format!(
            "cannot read {label} file {}: {error}",
            Path::new(path).display()
        ))
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_PEM_BYTES {
        return Err(HaError::Configuration(format!(
            "{label} file must be a non-empty regular file no larger than {MAX_PEM_BYTES} bytes"
        )));
    }

    #[cfg(unix)]
    if label == "client identity" {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(HaError::Configuration(
                "client identity file permissions must not grant group or other access (use chmod 0600)".into(),
            ));
        }
    }

    fs::read(path).map_err(|error| {
        HaError::Configuration(format!(
            "cannot read {label} file {}: {error}",
            Path::new(path).display()
        ))
    })
}

fn parse_seed_urls(raw: &str) -> Result<Vec<Url>, HaError> {
    let entries: Vec<&str> = raw.split(',').map(str::trim).collect();
    if entries.is_empty()
        || entries.len() > MAX_SEEDS
        || entries.iter().any(|item| item.is_empty())
    {
        return Err(HaError::Configuration(format!(
            "SOVEREIGN_HA_SEEDS must contain one to {MAX_SEEDS} unique endpoints"
        )));
    }

    let mut urls = Vec::with_capacity(entries.len());
    for entry in entries {
        let url = Url::parse(entry).map_err(|_| {
            HaError::Configuration(format!("invalid rqlite seed URL `{entry}`"))
        })?;
        if !url.username().is_empty() || url.password().is_some() {
            return Err(HaError::Configuration(
                "credentials must not be embedded in rqlite seed URLs".into(),
            ));
        }
        if url.query().is_some() || url.fragment().is_some() || url.path() != "/" {
            return Err(HaError::Configuration(
                "rqlite seed URLs must be origin-only (no path, query, or fragment)".into(),
            ));
        }
        if url.port().is_none() {
            return Err(HaError::Configuration(
                "every rqlite seed URL must include an explicit port".into(),
            ));
        }
        if url.scheme() != "https" {
            return Err(HaError::Configuration(
                "rqlite seed URLs must use HTTPS; plaintext HA inspection is forbidden".into(),
            ));
        }
        if urls.iter().any(|existing: &Url| existing == &url) {
            return Err(HaError::Configuration(
                "duplicate rqlite seed endpoint".into(),
            ));
        }
        urls.push(url);
    }
    Ok(urls)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_https_seed_urls_are_accepted() {
        assert!(parse_seed_urls("https://ha-1.internal:4001").is_ok());
        assert!(parse_seed_urls("http://127.0.0.1:4001").is_err());
        assert!(parse_seed_urls("http://10.0.0.1:4001").is_err());
    }

    #[test]
    fn seed_urls_reject_credentials_paths_queries_and_duplicates() {
        assert!(parse_seed_urls("https://user:pass@ha-1.internal:4001").is_err());
        assert!(parse_seed_urls("https://ha-1.internal:4001/private").is_err());
        assert!(parse_seed_urls("https://ha-1.internal:4001?token=x").is_err());
        assert!(parse_seed_urls(
            "https://ha-1.internal:4001,https://ha-1.internal:4001"
        )
        .is_err());
    }

    #[test]
    fn seed_count_is_bounded_and_empty_entries_are_rejected() {
        assert!(parse_seed_urls(
            "https://a.internal:4001,https://b.internal:4001,https://c.internal:4001,https://d.internal:4001"
        )
        .is_err());
        assert!(parse_seed_urls("https://a.internal:4001,").is_err());
        assert!(parse_seed_urls("https://a.internal:4001,,https://b.internal:4001").is_err());
        assert!(parse_seed_urls(" ").is_err());
    }
}

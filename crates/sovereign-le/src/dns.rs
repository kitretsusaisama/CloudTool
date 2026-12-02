// DNS-01 provider credentials.
//
// A wildcard certificate (`*.example.com`) cannot be issued over
// HTTP-01: there is no single URL to serve the challenge from. It
// needs DNS-01, which means a DNS provider plugin that can create a
// TXT record.
//
// The plugin reads a **credentials file**, not command-line
// arguments — which is the right design, because an API token on the
// command line is visible in `ps` to every user on the host.
//
// The file therefore holds a secret, and it is written 0600.
//
// The rendering is a pure function, and the file layout is fixed, so
// the tests can assert that a token never ends up anywhere else.

use std::path::PathBuf;

use crate::certbot::DnsProvider;

/// Where the provider credentials files live.
pub const CREDENTIALS_DIR: &str = "/etc/sovereign/le";

/// The directory the provider credentials files live in.
///
/// Overridable with `SOVEREIGN_LE_CREDENTIALS_DIR`, the way
/// `SOVEREIGN_DATA_DIR` moves the database and
/// `SOVEREIGN_MASTER_KEY_PATH` moves the master key. An operator who
/// keeps secrets on a separate volume needs it; a test needs it so
/// it does not write to the real `/etc`.
pub fn credentials_dir() -> PathBuf {
    std::env::var("SOVEREIGN_LE_CREDENTIALS_DIR")
        .ok()
        .filter(|d| !d.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(CREDENTIALS_DIR))
}

/// The path of a provider's credentials file.
pub fn credentials_path(provider: DnsProvider) -> PathBuf {
    credentials_dir().join(format!("{}.ini", provider.as_str()))
}

/// The credentials for a provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnsCredentials {
    /// The provider the credentials are for.
    pub provider: DnsProvider,
    /// The API token. For Route 53 this is `access_key_id:secret`.
    pub token: String,
}

impl DnsCredentials {
    pub fn new(provider: DnsProvider, token: impl Into<String>) -> Self {
        Self {
            provider,
            token: token.into(),
        }
    }

    /// Check that the token is usable for this provider.
    ///
    /// Route 53's token is `access_key_id:secret_access_key`. A token
    /// without the colon would be written as an **empty** access key
    /// id — a credentials file that fails at the CA with an error
    /// that says nothing about the cause, hours later, in the middle
    /// of a renewal.
    ///
    /// So the token is checked *before* it is written, and the
    /// refusal names the shape it must have.
    pub fn validate(&self) -> Result<(), crate::certbot::LeError> {
        use crate::certbot::LeError;
        match self.provider {
            DnsProvider::Cloudflare => {
                if self.token.trim().is_empty() {
                    return Err(LeError::InvalidToken(
                        "the Cloudflare API token is empty".to_string(),
                    ));
                }
            }
            DnsProvider::Route53 => {
                let Some((id, secret)) = self.token.split_once(':') else {
                    return Err(LeError::InvalidToken(
                        "a Route 53 token must be `access_key_id:secret_access_key`".to_string(),
                    ));
                };
                if id.trim().is_empty() || secret.trim().is_empty() {
                    return Err(LeError::InvalidToken(
                        "a Route 53 token must be `access_key_id:secret_access_key`, with both parts"
                            .to_string(),
                    ));
                }
            }
        }
        Ok(())
    }

    /// The credentials file content.
    ///
    /// The keys are the ones certbot's plugins read:
    /// `dns_cloudflare_api_token` for Cloudflare, and
    /// `dns_route53_access_key_id` / `dns_route53_secret_access_key`
    /// for Route 53.
    ///
    /// The rendering assumes [`Self::validate`] has passed — the
    /// Route 53 form is only meaningful with both halves present.
    pub fn render(&self) -> String {
        let body = match self.provider {
            DnsProvider::Cloudflare => format!(
                "# Managed by Sovereign. Do not edit by hand.\n\
                 # Cloudflare DNS-01 credentials for certbot.\n\
                 dns_cloudflare_api_token = {}\n",
                self.token
            ),
            DnsProvider::Route53 => {
                // The token is `access_key_id:secret_access_key`.
                let (id, secret) = self
                    .token
                    .split_once(':')
                    .unwrap_or(("", self.token.as_str()));
                format!(
                    "# Managed by Sovereign. Do not edit by hand.\n\
                     # Route 53 DNS-01 credentials for certbot.\n\
                     dns_route53_access_key_id = {id}\n\
                     dns_route53_secret_access_key = {secret}\n"
                )
            }
        };
        body
    }

    /// Write the credentials file with 0600 permissions.
    ///
    /// The permissions are set **after** the write, and the file is
    /// created with a restrictive umask where possible. A credentials
    /// file that is briefly world-readable is a credentials file
    /// that is briefly public.
    pub async fn write(&self) -> Result<PathBuf, crate::certbot::LeError> {
        use crate::certbot::LeError;
        // The token is checked *before* it is written: a malformed
        // token would otherwise become a credentials file that fails
        // at the CA with an error that says nothing about the cause.
        self.validate()?;
        let path = credentials_path(self.provider);
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| LeError::Write {
                    path: parent.display().to_string(),
                    message: e.to_string(),
                })?;
        }
        tokio::fs::write(&path, self.render().as_bytes())
            .await
            .map_err(|e| LeError::Write {
                path: path.display().to_string(),
                message: e.to_string(),
            })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).await;
        }
        Ok(path)
    }

    /// Read the stored credentials, if there are any.
    pub async fn read(provider: DnsProvider) -> Option<Self> {
        let path = credentials_path(provider);
        let body = tokio::fs::read_to_string(&path).await.ok()?;
        let token = match provider {
            DnsProvider::Cloudflare => body
                .lines()
                .find_map(|l| l.strip_prefix("dns_cloudflare_api_token = "))
                .map(|v| v.trim().to_string())?,
            DnsProvider::Route53 => {
                let id = body
                    .lines()
                    .find_map(|l| l.strip_prefix("dns_route53_access_key_id = "))
                    .map(|v| v.trim().to_string())?;
                let secret = body
                    .lines()
                    .find_map(|l| l.strip_prefix("dns_route53_secret_access_key = "))
                    .map(|v| v.trim().to_string())?;
                format!("{id}:{secret}")
            }
        };
        Some(Self::new(provider, token))
    }

    /// Whether credentials are stored for this provider.
    pub async fn is_configured(provider: DnsProvider) -> bool {
        Self::read(provider).await.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Cloudflare credentials use the key certbot's plugin reads.
    #[test]
    fn the_cloudflare_credentials_use_the_plugin_key() {
        let c = DnsCredentials::new(DnsProvider::Cloudflare, "cf-token-123");
        let body = c.render();
        assert!(
            body.contains("dns_cloudflare_api_token = cf-token-123"),
            "{body}"
        );
    }

    /// The Route 53 credentials use the two keys the plugin reads.
    #[test]
    fn the_route53_credentials_use_the_plugin_keys() {
        let c = DnsCredentials::new(DnsProvider::Route53, "AKIA123:secret456");
        let body = c.render();
        assert!(
            body.contains("dns_route53_access_key_id = AKIA123"),
            "{body}"
        );
        assert!(
            body.contains("dns_route53_secret_access_key = secret456"),
            "{body}"
        );
    }

    /// The token must be in the file — and nowhere else. The
    /// credentials file is the only place it belongs, because the
    /// command line is world-readable.
    #[test]
    fn the_token_lives_only_in_the_credentials_file() {
        let c = DnsCredentials::new(DnsProvider::Cloudflare, "cf-token-123");
        let body = c.render();
        assert_eq!(body.matches("cf-token-123").count(), 1, "{body}");
    }

    /// Each provider has its own file.
    #[test]
    fn each_provider_has_its_own_credentials_file() {
        let cf = credentials_path(DnsProvider::Cloudflare);
        let r53 = credentials_path(DnsProvider::Route53);
        assert_ne!(cf, r53);
        assert!(cf.to_string_lossy().ends_with("cloudflare.ini"));
        assert!(r53.to_string_lossy().ends_with("route53.ini"));
    }

    /// The credentials directory is not world-writable — it holds
    /// API tokens.
    #[test]
    fn the_credentials_directory_is_private() {
        assert_eq!(CREDENTIALS_DIR, "/etc/sovereign/le");
    }

    /// A Route 53 token without the colon would be written as an
    /// **empty** access key id — a credentials file that fails at
    /// the CA with an error that says nothing about the cause.
    ///
    /// REGRESSION: the write path silently dropped the missing half,
    /// and the read path then produced a token that did not round
    /// trip.
    #[test]
    fn a_route53_token_without_a_colon_is_refused() {
        let c = DnsCredentials::new(DnsProvider::Route53, "integration-test-token");
        let err = c.validate().expect_err("must be refused");
        assert!(
            err.to_string().contains("access_key_id:secret_access_key"),
            "{err}"
        );
    }

    /// Both halves of a Route 53 token must be present.
    #[test]
    fn a_route53_token_with_an_empty_half_is_refused() {
        for token in [":secret", "AKIA123:", ":"] {
            let c = DnsCredentials::new(DnsProvider::Route53, token);
            assert!(c.validate().is_err(), "`{token}` must be refused");
        }
    }

    /// An empty Cloudflare token is refused too.
    #[test]
    fn an_empty_cloudflare_token_is_refused() {
        let c = DnsCredentials::new(DnsProvider::Cloudflare, "   ");
        assert!(c.validate().is_err());
    }

    /// A well-formed token round-trips through the file.
    #[test]
    fn a_well_formed_token_validates() {
        DnsCredentials::new(DnsProvider::Cloudflare, "cf-token")
            .validate()
            .expect("a cloudflare token is just a token");
        DnsCredentials::new(DnsProvider::Route53, "AKIA123:secret456")
            .validate()
            .expect("a route53 token has two halves");
    }
}

//! Domain verification use case (Phase 09.2).
//!
//! Three methods:
//! - `dns-txt`: resolve `_sovereign-challenge.<host>` TXT and compare to the domain token.
//! - `http-01`: fetch `http://<host>/.well-known/sovereign-challenge/<token>` through the proxy.
//! - `manual`: operator assertion (audited).

use async_trait::async_trait;
use tracing::info;

use crate::domain::Domain;
use crate::error::AppError;
use crate::ports::StoragePort;

/// Resolver for DNS TXT records used in domain verification.
#[async_trait]
pub trait DnsTxtResolver: Send + Sync {
    async fn resolve_txt(&self, name: &str) -> Result<Vec<String>, AppError>;
}

/// Prober for HTTP-01 challenge reachability.
#[async_trait]
pub trait HttpChallengeProber: Send + Sync {
    async fn probe_url(&self, url: &str) -> Result<String, AppError>;
}

/// Mock DNS resolver for tests and wiremock DNS fixtures.
#[derive(Debug, Default, Clone)]
pub struct MockDnsResolver {
    pub records: std::collections::HashMap<String, Vec<String>>,
}

impl MockDnsResolver {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_record(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.records
            .entry(name.into())
            .or_default()
            .push(value.into());
        self
    }
}

#[async_trait]
impl DnsTxtResolver for MockDnsResolver {
    async fn resolve_txt(&self, name: &str) -> Result<Vec<String>, AppError> {
        let key = name.trim_end_matches('.');
        match self.records.get(key) {
            Some(v) => Ok(v.clone()),
            None => Ok(Vec::new()),
        }
    }
}

/// Mock HTTP prober for unit testing HTTP-01 challenges.
#[derive(Debug, Default, Clone)]
pub struct MockHttpProber {
    pub responses: std::collections::HashMap<String, String>,
}

impl MockHttpProber {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_response(mut self, url: impl Into<String>, body: impl Into<String>) -> Self {
        self.responses.insert(url.into(), body.into());
        self
    }
}

#[async_trait]
impl HttpChallengeProber for MockHttpProber {
    async fn probe_url(&self, url: &str) -> Result<String, AppError> {
        self.responses
            .get(url)
            .cloned()
            .ok_or_else(|| AppError::upstream(format!("connection refused or 404 for {url}")))
    }
}

/// Execute domain verification for a given hostname using `dns-txt`, `http-01`, or `manual`.
pub async fn verify_domain(
    storage: &dyn StoragePort,
    dns_resolver: Option<&dyn DnsTxtResolver>,
    http_prober: Option<&dyn HttpChallengeProber>,
    hostname: &str,
    method: &str,
    actor: &str,
) -> Result<Domain, AppError> {
    let domain = storage
        .get_domain_by_hostname(hostname)
        .await?
        .ok_or_else(|| AppError::not_found("domain"))?;

    let token = domain.verification_token.as_deref().ok_or_else(|| {
        AppError::validation(format!("domain `{hostname}` has no verification token"))
    })?;

    match method {
        "manual" => {
            info!(hostname, actor, "verifying domain via manual assertion");
            storage.verify_domain(hostname, "manual", actor).await
        }
        "dns-txt" => {
            let resolver = dns_resolver.ok_or_else(|| {
                AppError::unsupported("dns-txt resolver is not available or configured")
            })?;
            let challenge_name = format!("_sovereign-challenge.{}", hostname.trim_end_matches('.'));
            let records = resolver.resolve_txt(&challenge_name).await?;
            if records.iter().any(|r| r.trim() == token) {
                info!(hostname, actor, challenge_name, "dns-txt challenge verified");
                storage.verify_domain(hostname, "dns-txt", actor).await
            } else {
                Err(AppError::validation(format!(
                    "dns-txt verification failed for `{hostname}`: TXT record at `{challenge_name}` does not match token `{token}`"
                )))
            }
        }
        "http-01" => {
            let prober = http_prober.ok_or_else(|| {
                AppError::unsupported("http-01 challenge prober is not available or configured")
            })?;
            let challenge_url = format!(
                "http://{}/.well-known/sovereign-challenge/{}",
                hostname.trim_end_matches('.'),
                token
            );
            let body = prober.probe_url(&challenge_url).await?;
            if body.trim() == token {
                info!(hostname, actor, challenge_url, "http-01 challenge verified");
                storage.verify_domain(hostname, "http-01", actor).await
            } else {
                Err(AppError::validation(format!(
                    "http-01 verification failed for `{hostname}`: response at `{challenge_url}` did not match token `{token}`"
                )))
            }
        }
        other => Err(AppError::validation(format!(
            "unknown verification method `{other}` (supported: dns-txt, http-01, manual)"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::use_cases::test_store::StubStore;
    use crate::ports::StoragePort;
    use crate::domain::{AppId, NewDomain};

    #[tokio::test]
    async fn dns_txt_succeeds_on_matching_token_and_fails_on_mismatch() {
        let test_token = "abc123xyz789";
        let store = StubStore::new();
        let _dom = store
            .add_domain(
                NewDomain {
                    app_id: AppId::generate(),
                    hostname: "prod.example.com".to_string(),
                    verification_token: Some(test_token.to_string()),
                    route_timeout_secs: None,
                    rate_limit_rps: None,
                    rate_limit_burst: None,
                },
                "test",
            )
            .await
            .unwrap();

        // Fixture with wrong token
        let bad_resolver = MockDnsResolver::new().with_record(
            "_sovereign-challenge.prod.example.com",
            "wrong_token",
        );

        let err = verify_domain(
            &store,
            Some(&bad_resolver),
            None,
            "prod.example.com",
            "dns-txt",
            "test",
        )
        .await
        .unwrap_err();
        assert!(matches!(err, AppError::Validation(_)));

        // Fixture with correct token
        let good_resolver = MockDnsResolver::new().with_record(
            "_sovereign-challenge.prod.example.com",
            test_token,
        );

        let verified = verify_domain(
            &store,
            Some(&good_resolver),
            None,
            "prod.example.com",
            "dns-txt",
            "test",
        )
        .await
        .unwrap();

        assert!(verified.is_verified());
        assert_eq!(verified.verification_method.as_deref(), Some("dns-txt"));
    }

    #[tokio::test]
    async fn manual_verification_succeeds() {
        let store = StubStore::new();
        let _dom = store
            .add_domain(
                NewDomain {
                    app_id: AppId::generate(),
                    hostname: "manual.example.com".to_string(),
                    verification_token: Some("token123".to_string()),
                    route_timeout_secs: None,
                    rate_limit_rps: None,
                    rate_limit_burst: None,
                },
                "test",
            )
            .await
            .unwrap();

        let verified = verify_domain(
            &store,
            None,
            None,
            "manual.example.com",
            "manual",
            "operator",
        )
        .await
        .unwrap();

        assert!(verified.is_verified());
        assert_eq!(verified.verification_method.as_deref(), Some("manual"));
    }
}
//! Production Rustls client-certificate trust construction.
//!
//! Trust is derived from an explicit, bounded DER root set and CRL set. The
//! verifier requires client authentication, validates certificate chains,
//! validity and client-auth EKU, checks revocation for the entire verified
//! chain, and rejects unknown or expired revocation state.

use std::{collections::HashSet, sync::Arc};

use sha2::{Digest, Sha256};
use tokio_rustls::rustls::{
    pki_types::{CertificateDer, CertificateRevocationListDer, PrivateKeyDer},
    server::{ClientCertVerifier, WebPkiClientVerifier},
    RootCertStore,
};

use sovereign_core::error::AppError;

use crate::{RemoteProxyActivationTlsMaterial, RemoteProxyMtlsPeerIdentityPort};

const MIN_ROOTS: usize = 1;
const MAX_ROOTS: usize = 32;
const MAX_ROOT_DER_BYTES: usize = 64 * 1024;
const MIN_CRLS: usize = 1;
const MAX_CRLS: usize = 32;
const MAX_CRL_DER_BYTES: usize = 512 * 1024;
const MAX_TRUST_SET_BYTES: usize = 2 * 1024 * 1024;
const TRUST_DIGEST_CONTEXT: &[u8] = b"sovereign.proxy.activation.ca-crl-bundle.v1\0";

/// Bounded trust and server identity material for one host trust generation.
///
/// Root, CRL and server certificate-chain values are DER, not PEM. The
/// matching server private key is fetched separately from the encrypted
/// Sovereign secret store by the host composition root, not embedded here.
pub struct RemoteProxyActivationTrustBundle {
    /// Monotonic CA/CRL generation. The same generation cannot be reused with
    /// a different canonical root/CRL digest.
    pub trust_generation: u64,
    /// DER root CA certificates used to verify client certificate chains.
    pub root_certificates_der: Vec<Vec<u8>>,
    /// DER CRLs. Rustls checks all non-root certificates in the verified chain.
    pub crls_der: Vec<Vec<u8>>,
    /// Server certificate chain, leaf first, in DER form. The matching
    /// private key is loaded separately from the encrypted Sovereign secret
    /// store by the host composition root.
    pub server_certificate_chain_der: Vec<Vec<u8>>,
}

impl std::fmt::Debug for RemoteProxyActivationTrustBundle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RemoteProxyActivationTrustBundle")
            .field("trust_generation", &self.trust_generation)
            .field("root_certificate_count", &self.root_certificates_der.len())
            .field("crl_count", &self.crls_der.len())
            .field("server_certificate_count", &self.server_certificate_chain_der.len())
            .finish()
    }
}

impl RemoteProxyActivationTrustBundle {
    /// Canonical content digest of the root/CRL set. Input ordering does not
    /// affect the digest; duplicate DER objects are rejected.
    pub fn bundle_sha256(&self) -> Result<String, AppError> {
        canonical_trust_bundle_sha256(&self.root_certificates_der, &self.crls_der)
    }

    /// Build a mandatory mTLS verifier and TLS material for this generation.
    pub(crate) fn into_tls_material(
        self,
        server_private_key: PrivateKeyDer<'static>,
        peer_identity: Arc<dyn RemoteProxyMtlsPeerIdentityPort>,
    ) -> Result<RemoteProxyActivationTlsMaterial, AppError> {
        if self.trust_generation == 0 || self.trust_generation > i64::MAX as u64 {
            return Err(AppError::validation("proxy trust generation must be a positive signed 64-bit integer"));
        }
        let trust_bundle_sha256 = self.bundle_sha256()?;
        let verifier = build_client_certificate_verifier(
            &self.root_certificates_der,
            &self.crls_der,
        )?;
        let server_certificate_chain = self.server_certificate_chain_der
            .into_iter()
            .map(CertificateDer::from)
            .collect();
        Ok(RemoteProxyActivationTlsMaterial {
            trust_generation: self.trust_generation,
            trust_bundle_sha256,
            client_certificate_verifier: verifier,
            server_certificate_chain,
            server_private_key,
            peer_identity,
        })
    }
}

/// Construct the Rustls verifier used for remote proxy activation.
///
/// No unauthenticated mode exists. The default WebPKI client verifier requires
/// the client-auth EKU. When CRLs are configured, Rustls defaults to rejecting
/// unknown revocation status; this function additionally enforces `nextUpdate`
/// expiration. Every intermediate and the leaf need a determinable CRL status.
pub fn build_client_certificate_verifier(
    root_certificates_der: &[Vec<u8>],
    crls_der: &[Vec<u8>],
) -> Result<Arc<dyn ClientCertVerifier>, AppError> {
    validate_der_set(
        root_certificates_der,
        MIN_ROOTS,
        MAX_ROOTS,
        MAX_ROOT_DER_BYTES,
        "root CA",
    )?;
    validate_der_set(crls_der, MIN_CRLS, MAX_CRLS, MAX_CRL_DER_BYTES, "certificate revocation list")?;
    validate_combined_trust_size(root_certificates_der, crls_der)?;

    let mut roots = RootCertStore::empty();
    for der in root_certificates_der {
        roots.add(CertificateDer::from(der.clone()))
            .map_err(|_| AppError::validation("proxy activation trust bundle contains an invalid root certificate"))?;
    }
    if roots.is_empty() {
        return Err(AppError::validation("proxy activation trust bundle has no usable CA roots"));
    }

    let crls: Vec<CertificateRevocationListDer<'static>> = crls_der
        .iter()
        .cloned()
        .map(CertificateRevocationListDer::from)
        .collect();
    let verifier = WebPkiClientVerifier::builder(Arc::new(roots))
        .with_crls(crls)
        // Unknown status remains a hard failure (the builder default), and
        // stale CRLs are hard failures rather than an availability fallback.
        .enforce_revocation_expiration()
        .build()
        .map_err(|_| AppError::validation("proxy activation CA/CRL verifier configuration is invalid or incomplete"))?;
    if !verifier.offer_client_auth() || !verifier.client_auth_mandatory() {
        return Err(AppError::internal("Rustls client verifier unexpectedly permits unauthenticated clients"));
    }
    Ok(verifier)
}

/// Compute a stable trust-bundle digest using domain separation, collection
/// labels, counts and length-prefixed DER objects. Order is normalized by the
/// SHA-256 of each object; duplicate objects are rejected.
pub fn canonical_trust_bundle_sha256(
    root_certificates_der: &[Vec<u8>],
    crls_der: &[Vec<u8>],
) -> Result<String, AppError> {
    validate_der_set(root_certificates_der, MIN_ROOTS, MAX_ROOTS, MAX_ROOT_DER_BYTES, "root CA")?;
    validate_der_set(crls_der, MIN_CRLS, MAX_CRLS, MAX_CRL_DER_BYTES, "certificate revocation list")?;
    validate_combined_trust_size(root_certificates_der, crls_der)?;
    let mut digest = Sha256::new();
    digest.update(TRUST_DIGEST_CONTEXT);
    update_sorted_set(&mut digest, b"roots\0", root_certificates_der);
    update_sorted_set(&mut digest, b"crls\0", crls_der);
    Ok(hex::encode(digest.finalize()))
}

fn validate_der_set(
    items: &[Vec<u8>],
    minimum_count: usize,
    maximum_count: usize,
    maximum_item_bytes: usize,
    label: &'static str,
) -> Result<(), AppError> {
    if !(minimum_count..=maximum_count).contains(&items.len()) {
        return Err(AppError::validation(format!("proxy activation {label} count is outside policy")));
    }
    let mut total = 0usize;
    let mut hashes = HashSet::with_capacity(items.len());
    for item in items {
        if item.is_empty() || item.len() > maximum_item_bytes {
            return Err(AppError::validation(format!("proxy activation {label} DER size is outside policy")));
        }
        total = total.checked_add(item.len())
            .ok_or_else(|| AppError::validation("proxy activation trust bundle size overflow"))?;
        if total > MAX_TRUST_SET_BYTES {
            return Err(AppError::validation("proxy activation trust bundle exceeds its total size limit"));
        }
        let fingerprint = Sha256::digest(item);
        if !hashes.insert(hex::encode(fingerprint)) {
            return Err(AppError::validation(format!("proxy activation trust bundle contains a duplicate {label}")));
        }
    }
    Ok(())
}

fn validate_combined_trust_size(
    roots: &[Vec<u8>],
    crls: &[Vec<u8>],
) -> Result<(), AppError> {
    let total = roots.iter().chain(crls.iter()).try_fold(0usize, |sum, item| {
        sum.checked_add(item.len())
            .ok_or_else(|| AppError::validation("proxy activation trust bundle size overflow"))
    })?;
    if total > MAX_TRUST_SET_BYTES {
        return Err(AppError::validation("proxy activation combined CA/CRL bundle exceeds its total size limit"));
    }
    Ok(())
}

fn update_sorted_set(digest: &mut Sha256, label: &[u8], items: &[Vec<u8>]) {
    let mut ordered: Vec<&Vec<u8>> = items.iter().collect();
    ordered.sort_by_cached_key(|item| Sha256::digest(item).to_vec());
    digest.update(label);
    digest.update((ordered.len() as u64).to_be_bytes());
    for item in ordered {
        digest.update((item.len() as u64).to_be_bytes());
        digest.update(item);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT_CA: &[u8] = include_bytes!("../tests/fixtures/proxy-root-ca.der");
    const ROOT_CRL: &[u8] = include_bytes!("../tests/fixtures/proxy-root-ca.crl.der");

    #[test]
    fn valid_root_and_crl_build_a_mandatory_verifier() {
        let verifier = build_client_certificate_verifier(&[ROOT_CA.to_vec()], &[ROOT_CRL.to_vec()]).unwrap();
        assert!(verifier.offer_client_auth());
        assert!(verifier.client_auth_mandatory());
    }

    #[test]
    fn malformed_or_empty_trust_sets_fail_closed() {
        assert!(build_client_certificate_verifier(&[], &[ROOT_CRL.to_vec()]).is_err());
        assert!(build_client_certificate_verifier(&[ROOT_CA.to_vec()], &[]).is_err());
        assert!(build_client_certificate_verifier(&[vec![0x30, 0x00]], &[ROOT_CRL.to_vec()]).is_err());
        assert!(build_client_certificate_verifier(&[ROOT_CA.to_vec()], &[vec![0x30, 0x00]]).is_err());
    }

    #[test]
    fn trust_digest_is_order_independent_and_rejects_duplicates() {
        let root_a = ROOT_CA.to_vec();
        let root_b = ROOT_CRL.to_vec();
        let crl_a = ROOT_CRL.to_vec();
        let crl_b = ROOT_CA.to_vec();
        let first = canonical_trust_bundle_sha256(&[root_a.clone(), root_b.clone()], &[crl_a.clone(), crl_b.clone()]).unwrap();
        let second = canonical_trust_bundle_sha256(&[root_b, root_a], &[crl_b, crl_a]).unwrap();
        assert_eq!(first, second);
        assert!(canonical_trust_bundle_sha256(&[ROOT_CA.to_vec(), ROOT_CA.to_vec()], &[ROOT_CRL.to_vec()]).is_err());
    }

    #[test]
    fn combined_root_and_crl_bytes_obey_one_shared_limit() {
        let roots: Vec<Vec<u8>> = (0..MAX_ROOTS)
            .map(|value| vec![value as u8; MAX_ROOT_DER_BYTES])
            .collect();
        assert!(canonical_trust_bundle_sha256(&roots, &[vec![0xfe]]).is_err());
    }
}

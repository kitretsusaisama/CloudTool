//! Registry-backed SPIFFE URI SAN validation for activation mTLS peers.
//!
//! Rustls performs certificate-chain, validity and client-auth EKU checks.
//! This module adds exact URI SAN parsing plus a generation-bound enrollment
//! and revocation lookup. It intentionally accepts only the proxy identity
//! namespace and rejects ambiguous/multiple URI SANs.

use std::sync::Arc;

use async_trait::async_trait;
use sha2::{Digest, Sha256};
use sovereign_core::{
    error::AppError,
    ports::RemoteProxyPeerCertificateRegistryPort,
};

use super::RemoteProxyMtlsPeerIdentityPort;

const MAX_LEAF_DER_BYTES: usize = 32 * 1024;
const MAX_CERT_CHAIN_BYTES: usize = 128 * 1024;
const MAX_URI_SAN_BYTES: usize = 256;
const MAX_TBS_FIELDS: usize = 16;
const MAX_EXTENSIONS: usize = 64;

/// Concrete identity resolver backed by Sovereign's enrolled certificate
/// registry. It validates the exact URI SAN and certificate fingerprint on
/// every new connection; trust-chain verification remains Rustls' job.
pub struct RegistryBackedRemoteProxyMtlsPeerIdentityResolver {
    registry: Arc<dyn RemoteProxyPeerCertificateRegistryPort>,
}

impl std::fmt::Debug for RegistryBackedRemoteProxyMtlsPeerIdentityResolver {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RegistryBackedRemoteProxyMtlsPeerIdentityResolver")
            .field("registry", &"[CERTIFICATE REGISTRY]")
            .finish_non_exhaustive()
    }
}

impl RegistryBackedRemoteProxyMtlsPeerIdentityResolver {
    /// Construct with the durable registry used by the host composition root.
    pub fn new(registry: Arc<dyn RemoteProxyPeerCertificateRegistryPort>) -> Self {
        Self { registry }
    }
}

#[async_trait]
impl RemoteProxyMtlsPeerIdentityPort for RegistryBackedRemoteProxyMtlsPeerIdentityResolver {
    async fn verify_peer_identity(
        &self,
        certificate_chain_der: &[Vec<u8>],
        leaf_certificate_sha256: &str,
        trust_generation: u64,
        now_unix: i64,
    ) -> Result<String, AppError> {
        if certificate_chain_der.is_empty()
            || certificate_chain_der.len() > 8
            || certificate_chain_der.iter().any(|certificate| certificate.is_empty() || certificate.len() > MAX_LEAF_DER_BYTES)
            || certificate_chain_der.iter().map(Vec::len).sum::<usize>() > MAX_CERT_CHAIN_BYTES
            || leaf_certificate_sha256.len() != 64
            || !leaf_certificate_sha256.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            || trust_generation == 0
            || now_unix <= 0
        {
            return Err(AppError::Unauthenticated("proxy peer certificate material is invalid".into()));
        }

        let leaf = &certificate_chain_der[0];
        let computed_fingerprint = hex::encode(Sha256::digest(leaf));
        if computed_fingerprint != leaf_certificate_sha256 {
            return Err(AppError::Unauthenticated("proxy peer certificate fingerprint mismatch".into()));
        }

        let uri_san = extract_single_uri_san(leaf)
            .map_err(|_| AppError::Unauthenticated("proxy peer certificate URI SAN is invalid or ambiguous".into()))?;
        if !uri_san.starts_with("spiffe://sovereign/proxy/")
            || uri_san.len() > MAX_URI_SAN_BYTES
            || uri_san.chars().any(|character| matches!(character, '?' | '#' | '\\'))
        {
            return Err(AppError::Unauthenticated("proxy peer certificate is outside the Sovereign proxy identity namespace".into()));
        }

        let record = self.registry
            .get_remote_proxy_peer_certificate(&computed_fingerprint)
            .await?
            .ok_or_else(|| AppError::Unauthenticated("proxy peer certificate is not enrolled".into()))?;
        record.validate_for(&computed_fingerprint, trust_generation, now_unix)?;
        let expected_spiffe_id = record.expected_spiffe_id();
        if uri_san != expected_spiffe_id {
            return Err(AppError::Unauthenticated("proxy peer certificate URI SAN does not match its enrolled server".into()));
        }
        Ok(expected_spiffe_id)
    }
}

/// Extract exactly one URI GeneralName from the leaf certificate's
/// subjectAltName extension. The certificate structure is parsed with strict
/// definite-length DER bounds; cryptographic validation is delegated to TLS.
fn extract_single_uri_san(certificate_der: &[u8]) -> Result<String, DerError> {
    if certificate_der.is_empty() || certificate_der.len() > MAX_LEAF_DER_BYTES {
        return Err(DerError::Bounds);
    }
    let (certificate_tag, certificate, trailing) = read_tlv(certificate_der)?;
    if certificate_tag != 0x30 || !trailing.is_empty() {
        return Err(DerError::Structure);
    }
    let (tbs_tag, tbs, rest) = read_tlv(certificate)?;
    if tbs_tag != 0x30 {
        return Err(DerError::Structure);
    }
    let (signature_tag, _signature_algorithm, rest) = read_tlv(rest)?;
    let (signature_value_tag, signature_value, trailing) = read_tlv(rest)?;
    if signature_tag != 0x30 || signature_value_tag != 0x03 || signature_value.is_empty() || !trailing.is_empty() {
        return Err(DerError::Structure);
    }

    let mut fields = tbs;
    let mut extensions: Option<&[u8]> = None;
    let mut count = 0usize;
    while !fields.is_empty() {
        count += 1;
        if count > MAX_TBS_FIELDS {
            return Err(DerError::Bounds);
        }
        let (tag, value, rest) = read_tlv(fields)?;
        if tag == 0xa3 {
            if extensions.replace(value).is_some() {
                return Err(DerError::Structure);
            }
        }
        fields = rest;
    }
    let extension_block = extensions.ok_or(DerError::MissingSan)?;
    let (sequence_tag, extension_sequence, trailing) = read_tlv(extension_block)?;
    if sequence_tag != 0x30 || !trailing.is_empty() {
        return Err(DerError::Structure);
    }

    let mut cursor = extension_sequence;
    let mut extension_count = 0usize;
    let mut san_seen = false;
    let mut uri_value: Option<String> = None;
    while !cursor.is_empty() {
        extension_count += 1;
        if extension_count > MAX_EXTENSIONS {
            return Err(DerError::Bounds);
        }
        let (extension_tag, extension, rest) = read_tlv(cursor)?;
        if extension_tag != 0x30 {
            return Err(DerError::Structure);
        }
        cursor = rest;

        let (oid_tag, oid, extension_rest) = read_tlv(extension)?;
        if oid_tag != 0x06 {
            return Err(DerError::Structure);
        }
        let (value_tag, value, trailing_after_value) = if extension_rest.first() == Some(&0x01) {
            let (critical_tag, critical, remaining) = read_tlv(extension_rest)?;
            if critical_tag != 0x01 || critical.len() != 1 || !matches!(critical[0], 0x00 | 0xff) {
                return Err(DerError::Structure);
            }
            read_tlv(remaining)?
        } else {
            read_tlv(extension_rest)?
        };
        if value_tag != 0x04 || !trailing_after_value.is_empty() {
            return Err(DerError::Structure);
        }
        let is_san = oid == [0x55, 0x1d, 0x11];
        if is_san {
            if san_seen {
                return Err(DerError::DuplicateSan);
            }
            san_seen = true;
            uri_value = Some(parse_san_uri(value)?);
        }
    }
    uri_value.ok_or(DerError::MissingSan)
}


fn parse_san_uri(san_der: &[u8]) -> Result<String, DerError> {
    let (sequence_tag, names, trailing) = read_tlv(san_der)?;
    if sequence_tag != 0x30 || !trailing.is_empty() {
        return Err(DerError::Structure);
    }
    let mut cursor = names;
    let mut uri: Option<String> = None;
    while !cursor.is_empty() {
        let (tag, value, rest) = read_tlv(cursor)?;
        cursor = rest;
        if tag == 0x86 {
            if uri.is_some() || value.is_empty() || value.len() > MAX_URI_SAN_BYTES
                || !value.iter().all(|byte| (0x21..=0x7e).contains(byte))
            {
                return Err(DerError::AmbiguousUri);
            }
            let value = std::str::from_utf8(value).map_err(|_| DerError::InvalidText)?;
            uri = Some(value.to_owned());
        }
    }
    uri.ok_or(DerError::MissingSan)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DerError {
    Bounds,
    Structure,
    MissingSan,
    DuplicateSan,
    AmbiguousUri,
    InvalidText,
}

/// Read one low-tag-number DER element. Indefinite, overlong, high-tag-number,
/// non-minimal and >32-bit lengths are rejected.
fn read_tlv(input: &[u8]) -> Result<(u8, &[u8], &[u8]), DerError> {
    if input.len() < 2 {
        return Err(DerError::Structure);
    }
    let tag = input[0];
    if tag & 0x1f == 0x1f {
        return Err(DerError::Structure);
    }
    let first_length = input[1];
    let (header_len, value_len) = if first_length & 0x80 == 0 {
        (2usize, usize::from(first_length))
    } else {
        let count = usize::from(first_length & 0x7f);
        if count == 0 || count > 4 || input.len() < 2 + count || input[2] == 0 {
            return Err(DerError::Bounds);
        }
        let mut length = 0usize;
        for byte in &input[2..2 + count] {
            length = length.checked_mul(256).and_then(|current| current.checked_add(usize::from(*byte)))
                .ok_or(DerError::Bounds)?;
        }
        if length < 128 {
            return Err(DerError::Structure);
        }
        (2 + count, length)
    };
    if value_len > MAX_LEAF_DER_BYTES {
        return Err(DerError::Bounds);
    }
    let end = header_len.checked_add(value_len).ok_or(DerError::Bounds)?;
    if end > input.len() {
        return Err(DerError::Structure);
    }
    Ok((tag, &input[header_len..end], &input[end..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn der(tag: u8, value: &[u8]) -> Vec<u8> {
        let mut result = vec![tag];
        if value.len() < 128 {
            result.push(value.len() as u8);
        } else {
            let bytes = (value.len() as u32).to_be_bytes();
            let first = bytes.iter().position(|byte| *byte != 0).unwrap();
            let length = &bytes[first..];
            result.push(0x80 | length.len() as u8);
            result.extend_from_slice(length);
        }
        result.extend_from_slice(value);
        result
    }

    fn cert_with_sans(uri_sans: &[&str]) -> Vec<u8> {
        let mut names = Vec::new();
        for uri in uri_sans {
            names.extend(der(0x86, uri.as_bytes()));
        }
        let general_names = der(0x30, &names);
        let octets = der(0x04, &general_names);
        let mut extension = der(0x06, &[0x55, 0x1d, 0x11]);
        extension.extend(octets);
        let extension = der(0x30, &extension);
        let extensions = der(0x30, &extension);
        let explicit_extensions = der(0xa3, &extensions);

        let mut tbs = Vec::new();
        tbs.extend(der(0x02, &[1]));
        tbs.extend(der(0x30, &[])); // signature algorithm
        tbs.extend(der(0x30, &[])); // issuer
        tbs.extend(der(0x30, &[])); // validity
        tbs.extend(der(0x30, &[])); // subject
        tbs.extend(der(0x30, &[])); // subjectPublicKeyInfo
        tbs.extend(explicit_extensions);
        let tbs = der(0x30, &tbs);
        let signature_algorithm = der(0x30, &[]);
        let signature_value = der(0x03, &[0]);
        let mut certificate = tbs;
        certificate.extend(signature_algorithm);
        certificate.extend(signature_value);
        der(0x30, &certificate)
    }

    #[test]
    fn accepts_exactly_one_uri_san() {
        let expected = "spiffe://sovereign/proxy/00000000-0000-0000-0000-000000000001";
        assert_eq!(extract_single_uri_san(&cert_with_sans(&[expected])).unwrap(), expected);
    }

    #[test]
    fn rejects_multiple_uri_sans() {
        let cert = cert_with_sans(&[
            "spiffe://sovereign/proxy/00000000-0000-0000-0000-000000000001",
            "spiffe://sovereign/proxy/00000000-0000-0000-0000-000000000002",
        ]);
        assert_eq!(extract_single_uri_san(&cert), Err(DerError::AmbiguousUri));
    }

    #[test]
    fn rejects_missing_san() {
        let mut cert = cert_with_sans(&[]);
        // Empty URI SAN is rejected as ambiguous, which is fail-closed.
        assert_eq!(extract_single_uri_san(&cert), Err(DerError::MissingSan));
        cert.truncate(cert.len() - 1);
        assert!(extract_single_uri_san(&cert).is_err());
    }

    #[test]
    fn rejects_trailing_bytes_and_non_minimal_der_lengths() {
        let mut cert = cert_with_sans(&["spiffe://sovereign/proxy/00000000-0000-0000-0000-000000000001"]);
        cert.push(0);
        assert_eq!(extract_single_uri_san(&cert), Err(DerError::Structure));
        assert_eq!(read_tlv(&[0x04, 0x81, 0x01, 0xaa]), Err(DerError::Structure));
        assert_eq!(read_tlv(&[0x04, 0x80]), Err(DerError::Bounds));
    }

    struct FixedRegistry(RemoteProxyPeerCertificateRecord);

    #[async_trait]
    impl RemoteProxyPeerCertificateRegistryPort for FixedRegistry {
        async fn get_remote_proxy_peer_certificate(
            &self,
            certificate_sha256: &str,
        ) -> Result<Option<RemoteProxyPeerCertificateRecord>, AppError> {
            Ok((self.0.certificate_sha256 == certificate_sha256).then(|| self.0.clone()))
        }
    }

    fn enrolled_record(certificate: &[u8], server_id: sovereign_core::domain::ServerId) -> RemoteProxyPeerCertificateRecord {
        RemoteProxyPeerCertificateRecord {
            server_id,
            certificate_sha256: hex::encode(Sha256::digest(certificate)),
            trust_generation: 9,
            not_before_unix: 100,
            not_after_unix: 500,
            revoked_at_unix: None,
        }
    }

    #[tokio::test]
    async fn registry_resolver_binds_der_fingerprint_spiffe_and_generation() {
        let server_id = sovereign_core::domain::ServerId::from(
            uuid::Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap()
        );
        let expected = format!("spiffe://sovereign/proxy/{server_id}");
        let certificate = cert_with_sans(&[&expected]);
        let record = enrolled_record(&certificate, server_id);
        let fingerprint = record.certificate_sha256.clone();
        let resolver = RegistryBackedRemoteProxyMtlsPeerIdentityResolver::new(Arc::new(FixedRegistry(record)));
        let identity = resolver.verify_peer_identity(&[certificate.clone()], &fingerprint, 9, 200).await.unwrap();
        assert_eq!(identity, expected);
        assert!(resolver.verify_peer_identity(&[certificate.clone()], &fingerprint, 10, 200).await.is_err());
        assert!(resolver.verify_peer_identity(&[certificate], &"f".repeat(64), 9, 200).await.is_err());
    }

    #[tokio::test]
    async fn registry_resolver_rejects_revoked_or_wrong_spiffe_certificate() {
        let server_id = sovereign_core::domain::ServerId::from(
            uuid::Uuid::parse_str("00000000-0000-0000-0000-000000000002").unwrap()
        );
        let other_id = sovereign_core::domain::ServerId::from(
            uuid::Uuid::parse_str("00000000-0000-0000-0000-000000000003").unwrap()
        );
        let other_spiffe = format!("spiffe://sovereign/proxy/{other_id}");
        let certificate = cert_with_sans(&[&other_spiffe]);
        let mut record = enrolled_record(&certificate, server_id);
        let fingerprint = record.certificate_sha256.clone();
        let resolver = RegistryBackedRemoteProxyMtlsPeerIdentityResolver::new(Arc::new(FixedRegistry(record.clone())));
        assert!(resolver.verify_peer_identity(&[certificate.clone()], &fingerprint, 9, 200).await.is_err());
        record.revoked_at_unix = Some(150);
        let resolver = RegistryBackedRemoteProxyMtlsPeerIdentityResolver::new(Arc::new(FixedRegistry(record)));
        assert!(resolver.verify_peer_identity(&[certificate], &fingerprint, 9, 200).await.is_err());
    }

}

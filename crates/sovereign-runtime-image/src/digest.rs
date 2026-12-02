use serde::{Deserialize, Serialize};
use std::fmt;
use thiserror::Error;

/// A validated SHA-256 content digest in OCI's `sha256:<hex>` form.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Digest(String);

/// Failure parsing or validating an OCI content digest.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum DigestError {
    /// The digest is not in the supported algorithm form.
    #[error("only sha256 digests are supported")]
    UnsupportedAlgorithm,
    /// The hexadecimal component is not exactly 64 hexadecimal characters.
    #[error("sha256 digest must contain exactly 64 hexadecimal characters")]
    InvalidEncoding,
}

impl Digest {
    /// Parse and canonicalize a SHA-256 digest.
    pub fn parse(value: &str) -> Result<Self, DigestError> {
        let (algorithm, encoded) = value.split_once(':').ok_or(DigestError::UnsupportedAlgorithm)?;
        if algorithm != "sha256" {
            return Err(DigestError::UnsupportedAlgorithm);
        }
        if encoded.len() != 64 || !encoded.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(DigestError::InvalidEncoding);
        }
        Ok(Self(format!("sha256:{}", encoded.to_ascii_lowercase())))
    }

    /// Construct a digest from raw SHA-256 bytes.
    pub fn from_bytes(bytes: &[u8]) -> Self {
        Self(format!("sha256:{}", hex::encode(bytes)))
    }

    /// Return the canonical digest string.
    pub fn as_str(&self) -> &str { &self.0 }

    /// Return the 64-character hexadecimal component.
    pub fn hex(&self) -> &str { &self.0[7..] }
}

impl TryFrom<String> for Digest {
    type Error = DigestError;
    fn try_from(value: String) -> Result<Self, Self::Error> { Self::parse(&value) }
}

impl From<Digest> for String {
    fn from(value: Digest) -> Self { value.0 }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(&self.0) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_canonicalizes_sha256() {
        let digest = Digest::parse(&format!("sha256:{}", "A".repeat(64))).unwrap();
        assert_eq!(digest.as_str(), format!("sha256:{}", "a".repeat(64)));
    }

    #[test]
    fn rejects_path_like_and_wrong_algorithm_digests() {
        for value in ["sha256:../etc/passwd", "sha256:short", "sha512:aaaaaaaa", "sha256:"] {
            assert!(Digest::parse(value).is_err(), "{value}");
        }
    }
}

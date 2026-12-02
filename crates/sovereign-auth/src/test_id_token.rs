//! Test-only RS256 signing helper (feature `testing`).
//!
//! The daemon's OIDC tests must produce ID tokens that the *real*
//! verifier accepts, so they need a throwaway key. Generating one per
//! test process costs ~100 ms; the key never touches a production
//! build (`#[cfg(any(test, feature = "testing"))]` in `lib.rs`).

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rsa::pkcs1v15::SigningKey;
use rsa::sha2::Sha256;
use rsa::signature::{SignatureEncoding, Signer};
use rsa::traits::PublicKeyParts;
use rsa::{RsaPrivateKey, RsaPublicKey};

pub struct TestSigner {
    key: RsaPrivateKey,
    kid: String,
}

impl TestSigner {
    /// Generate a fresh 2048-bit signing key.
    pub fn new(kid: &str) -> TestSigner {
        let mut rng = rand::rngs::OsRng;
        let key = RsaPrivateKey::new(&mut rng, 2048).expect("RSA key generation");
        TestSigner {
            key,
            kid: kid.to_string(),
        }
    }

    /// The public half as a JWKS document (`{"keys":[...]}`).
    pub fn jwks(&self) -> serde_json::Value {
        let public = RsaPublicKey::from(&self.key);
        let n = URL_SAFE_NO_PAD.encode(public.n().to_bytes_be());
        let e = URL_SAFE_NO_PAD.encode(public.e().to_bytes_be());
        serde_json::json!({
            "keys": [{
                "kty": "RSA",
                "alg": "RS256",
                "use": "sig",
                "kid": self.kid,
                "n": n,
                "e": e,
            }]
        })
    }

    /// Sign a claims object into a compact JWS with `alg: RS256`.
    pub fn sign(&self, claims: &serde_json::Value) -> String {
        let header = serde_json::json!({
            "alg": "RS256",
            "typ": "JWT",
            "kid": self.kid,
        });
        let encoded_header = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header).unwrap());
        let encoded_claims = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).unwrap());
        let signing_input = format!("{encoded_header}.{encoded_claims}");

        let key = SigningKey::<Sha256>::new(self.key.clone());
        let signature = key.sign(signing_input.as_bytes()).to_bytes();
        let encoded_sig = URL_SAFE_NO_PAD.encode(signature);
        format!("{signing_input}.{encoded_sig}")
    }
}

impl std::fmt::Debug for TestSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestSigner").field("kid", &self.kid).finish()
    }
}

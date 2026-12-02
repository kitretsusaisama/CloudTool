//! OIDC ID-token validation (B7).
//!
//! The V0.6 flow trusted the token endpoint's `access_token` and read
//! the identity from userinfo. That is authenticated transport but it
//! does not prove the token exchange happened for *this* login: a
//! response could be replayed or swapped by anything that can answer
//! as the provider. The ID token is the provider's signed statement
//! that the code exchange produced an authentication event for this
//! client, this user, and — through the nonce — this browser session.
//!
//! Validation follows OpenID Connect Core §3.1.3.7:
//!   * compact JWS, `alg` pinned to RS256 (no `none`, no HMAC),
//!   * signature verified against the provider's JWKS (`kid`-selected),
//!   * `iss` equals the provider issuer,
//!   * `aud` contains our client id (`azp` when multiple audiences),
//!   * `exp` (and `iat`/`nbf` when present) with bounded clock skew,
//!   * `nonce` equals the value sent on the authorize request.
//!
//! Everything fails closed: any missing or malformed field is a
//! rejected login, never a default.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rsa::pkcs1v15::{Signature, VerifyingKey};
use rsa::sha2::Sha256;
use rsa::signature::Verifier;
use rsa::{BigUint, RsaPublicKey};
use subtle::ConstantTimeEq;

use crate::oidc::OidcError;

/// Tolerated clock difference between this host and the provider.
pub const CLOCK_SKEW_SECS: i64 = 60;

/// The claims this crate consumes after validation. The signature is
/// already verified when this value exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdTokenClaims {
    pub sub: String,
    pub email: Option<String>,
    pub email_verified: Option<bool>,
}

/// Verify and validate an ID token. `now_unix` is the caller's clock
/// (seconds since the epoch) so tests are deterministic.
pub fn validate_id_token(
    jwt: &str,
    jwks: &serde_json::Value,
    issuer: &str,
    audience: &str,
    expected_nonce: &str,
    now_unix: i64,
) -> Result<IdTokenClaims, OidcError> {
    let mut segments = jwt.split('.');
    let (encoded_header, encoded_claims, encoded_sig) =
        match (segments.next(), segments.next(), segments.next(), segments.next()) {
            (Some(h), Some(c), Some(s), None) => (h, c, s),
            _ => {
                return Err(OidcError::Identity(
                    "id_token is not a compact JWS (expected three segments)".into(),
                ))
            }
        };

    let header: serde_json::Value = serde_json::from_slice(&decode(encoded_header, "header")?)
        .map_err(|_| OidcError::Identity("id_token header is not JSON".into()))?;
    let alg = header.get("alg").and_then(|v| v.as_str());
    if alg != Some("RS256") {
        // Pinning the algorithm is what makes `none` and the classic
        // RS256→HS256 confusion attacks impossible here.
        return Err(OidcError::Identity(format!(
            "id_token alg must be RS256, got {:?}",
            alg.unwrap_or("none")
        )));
    }
    let kid = header.get("kid").and_then(|v| v.as_str());

    let signature = decode(encoded_sig, "signature")?;
    let signing_input = format!("{encoded_header}.{encoded_claims}");
    let key = select_key(jwks, kid)?;
    verify_rs256(key, signing_input.as_bytes(), &signature)?;

    let claims: serde_json::Value = serde_json::from_slice(&decode(encoded_claims, "claims")?)
        .map_err(|_| OidcError::Identity("id_token claims are not JSON".into()))?;
    let obj = claims
        .as_object()
        .ok_or_else(|| OidcError::Identity("id_token claims are not a JSON object".into()))?;

    let iss = obj
        .get("iss")
        .and_then(|v| v.as_str())
        .ok_or_else(|| OidcError::Identity("id_token is missing `iss`".into()))?;
    if iss != issuer {
        return Err(OidcError::Identity(format!(
            "id_token issuer `{iss}` is not `{issuer}`"
        )));
    }

    let aud = obj
        .get("aud")
        .ok_or_else(|| OidcError::Identity("id_token is missing `aud`".into()))?;
    if !audience_contains(aud, audience) {
        return Err(OidcError::Identity(
            "id_token audience does not include this client".into(),
        ));
    }
    // OIDC Core 3.1.3.7: multiple audiences require an `azp` naming us.
    if aud.as_array().map(|a| a.len() > 1).unwrap_or(false) {
        let azp = obj.get("azp").and_then(|v| v.as_str());
        if azp != Some(audience) {
            return Err(OidcError::Identity(
                "id_token `azp` does not match this client".into(),
            ));
        }
    }

    let exp = obj
        .get("exp")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| OidcError::Identity("id_token is missing `exp`".into()))?;
    if now_unix > exp.saturating_add(CLOCK_SKEW_SECS) {
        return Err(OidcError::Identity("id_token has expired".into()));
    }
    if let Some(iat) = obj.get("iat").and_then(|v| v.as_i64()) {
        if iat > now_unix.saturating_add(CLOCK_SKEW_SECS) {
            return Err(OidcError::Identity(
                "id_token `iat` is in the future".into(),
            ));
        }
    }
    if let Some(nbf) = obj.get("nbf").and_then(|v| v.as_i64()) {
        if nbf > now_unix.saturating_add(CLOCK_SKEW_SECS) {
            return Err(OidcError::Identity("id_token is not valid yet".into()));
        }
    }

    let nonce = obj
        .get("nonce")
        .and_then(|v| v.as_str())
        .ok_or_else(|| OidcError::Identity("id_token is missing `nonce`".into()))?;
    // Constant-time: the nonce is a secret the browser never receives.
    if nonce.as_bytes().ct_eq(expected_nonce.as_bytes()).unwrap_u8() != 1 {
        return Err(OidcError::Identity(
            "id_token nonce does not match this login".into(),
        ));
    }

    let sub = obj
        .get("sub")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| OidcError::Identity("id_token is missing `sub`".into()))?;

    Ok(IdTokenClaims {
        sub: sub.to_string(),
        email: obj
            .get("email")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        email_verified: obj.get("email_verified").and_then(|v| v.as_bool()),
    })
}

fn decode(segment: &str, what: &str) -> Result<Vec<u8>, OidcError> {
    URL_SAFE_NO_PAD.decode(segment).map_err(|_| {
        OidcError::Identity(format!("id_token {what} is not unpadded base64url"))
    })
}

fn audience_contains(aud: &serde_json::Value, audience: &str) -> bool {
    match aud {
        serde_json::Value::String(s) => s == audience,
        serde_json::Value::Array(items) => {
            items.iter().any(|v| v.as_str() == Some(audience))
        }
        _ => false,
    }
}

/// Select the RSA signing key named by the token header.
fn select_key<'a>(
    jwks: &'a serde_json::Value,
    kid: Option<&str>,
) -> Result<&'a serde_json::Value, OidcError> {
    let keys = jwks
        .get("keys")
        .and_then(|v| v.as_array())
        .ok_or_else(|| OidcError::Payload("provider JWKS is missing `keys`".into()))?;
    let rsa_keys: Vec<&serde_json::Value> = keys
        .iter()
        .filter(|k| k.get("kty").and_then(|v| v.as_str()) == Some("RSA"))
        .collect();

    if let Some(kid) = kid {
        return rsa_keys
            .iter()
            .copied()
            .find(|k| k.get("kid").and_then(|v| v.as_str()) == Some(kid))
            .ok_or_else(|| {
                OidcError::Identity(format!(
                    "id_token kid `{kid}` is not present in the provider JWKS"
                ))
            });
    }
    match rsa_keys.as_slice() {
        [only] => Ok(only),
        [] => Err(OidcError::Identity(
            "provider JWKS contains no RSA keys".into(),
        )),
        _ => Err(OidcError::Identity(
            "id_token header has no `kid` and the JWKS has multiple keys".into(),
        )),
    }
}

fn verify_rs256(
    jwk: &serde_json::Value,
    signing_input: &[u8],
    signature: &[u8],
) -> Result<(), OidcError> {
    let n = jwk
        .get("n")
        .and_then(|v| v.as_str())
        .ok_or_else(|| OidcError::Payload("JWK is missing `n`".into()))?;
    let e = jwk
        .get("e")
        .and_then(|v| v.as_str())
        .ok_or_else(|| OidcError::Payload("JWK is missing `e`".into()))?;
    let n = decode_jwk_part(n)?;
    let e = decode_jwk_part(e)?;
    let key = RsaPublicKey::new(BigUint::from_bytes_be(&n), BigUint::from_bytes_be(&e))
        .map_err(|e| OidcError::Payload(format!("JWK is not a valid RSA key: {e}")))?;

    let sig = Signature::try_from(signature)
        .map_err(|_| OidcError::Identity("id_token signature is malformed".into()))?;
    VerifyingKey::<Sha256>::new(key)
        .verify(signing_input, &sig)
        .map_err(|_| OidcError::Identity("id_token signature does not verify".into()))
}

fn decode_jwk_part(value: &str) -> Result<Vec<u8>, OidcError> {
    URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|_| OidcError::Payload("JWK integer is not base64url".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_id_token::TestSigner;

    fn claims(_signer: &TestSigner, nonce: &str, exp: i64) -> serde_json::Value {
        serde_json::json!({
            "iss": "https://accounts.google.com",
            "aud": "client-1",
            "sub": "sub-1",
            "email": "op@example.com",
            "email_verified": true,
            "nonce": nonce,
            "iat": exp - 600,
            "exp": exp,
        })
    }

    const NOW: i64 = 1_800_000_000;

    #[test]
    fn accepts_a_valid_token() {
        let signer = TestSigner::new("kid-1");
        let jwt = signer.sign(&claims(&signer, "n-1", NOW + 600));
        let c = validate_id_token(
            &jwt,
            &signer.jwks(),
            "https://accounts.google.com",
            "client-1",
            "n-1",
            NOW,
        )
        .unwrap();
        assert_eq!(c.sub, "sub-1");
        assert_eq!(c.email.as_deref(), Some("op@example.com"));
        assert_eq!(c.email_verified, Some(true));
    }

    #[test]
    fn rejects_a_tampered_payload() {
        let signer = TestSigner::new("kid-1");
        let jwt = signer.sign(&claims(&signer, "n-1", NOW + 600));
        let mut parts: Vec<&str> = jwt.split('.').collect();
        let forged = URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&claims(&signer, "n-1", NOW + 6_000_000)).unwrap(),
        );
        parts[1] = &forged;
        let tampered = parts.join(".");
        let e = validate_id_token(
            &tampered,
            &signer.jwks(),
            "https://accounts.google.com",
            "client-1",
            "n-1",
            NOW,
        )
        .unwrap_err();
        assert!(format!("{e}").contains("signature"), "got {e}");
    }

    #[test]
    fn rejects_wrong_nonce_issuer_audience_and_expiry() {
        let signer = TestSigner::new("kid-1");
        let jwks = signer.jwks();
        let jwt = signer.sign(&claims(&signer, "n-1", NOW + 600));
        let iss = "https://accounts.google.com";

        let e = validate_id_token(&jwt, &jwks, iss, "client-1", "other", NOW).unwrap_err();
        assert!(format!("{e}").contains("nonce"), "got {e}");

        let e = validate_id_token(&jwt, &jwks, "https://evil.test", "client-1", "n-1", NOW)
            .unwrap_err();
        assert!(format!("{e}").contains("issuer"), "got {e}");

        let e =
            validate_id_token(&jwt, &jwks, iss, "someone-else", "n-1", NOW).unwrap_err();
        assert!(format!("{e}").contains("audience"), "got {e}");

        let e = validate_id_token(
            &jwt,
            &jwks,
            iss,
            "client-1",
            "n-1",
            NOW + 600 + CLOCK_SKEW_SECS + 1,
        )
        .unwrap_err();
        assert!(format!("{e}").contains("expired"), "got {e}");
    }

    #[test]
    fn rejects_alg_none_and_unknown_kid() {
        let signer = TestSigner::new("kid-1");
        let jwt = signer.sign(&claims(&signer, "n-1", NOW + 600));
        let parts: Vec<&str> = jwt.split('.').collect();

        let none_header = URL_SAFE_NO_PAD.encode(br#"{"alg":"none","typ":"JWT"}"#);
        let none = format!("{none_header}.{}.{}", parts[1], parts[2]);
        let e = validate_id_token(
            &none,
            &signer.jwks(),
            "https://accounts.google.com",
            "client-1",
            "n-1",
            NOW,
        )
        .unwrap_err();
        assert!(format!("{e}").contains("RS256"), "got {e}");

        let other = TestSigner::new("kid-2");
        let e = validate_id_token(
            &jwt,
            &other.jwks(),
            "https://accounts.google.com",
            "client-1",
            "n-1",
            NOW,
        )
        .unwrap_err();
        assert!(format!("{e}").contains("kid"), "got {e}");
    }

    #[test]
    fn multiple_audiences_require_azp() {
        let signer = TestSigner::new("kid-1");
        let mut c = claims(&signer, "n-1", NOW + 600);
        c["aud"] = serde_json::json!(["client-1", "other"]);
        let jwt = signer.sign(&c);
        let e = validate_id_token(
            &jwt,
            &signer.jwks(),
            "https://accounts.google.com",
            "client-1",
            "n-1",
            NOW,
        )
        .unwrap_err();
        assert!(format!("{e}").contains("azp"), "got {e}");

        c["azp"] = serde_json::json!("client-1");
        let jwt = signer.sign(&c);
        validate_id_token(
            &jwt,
            &signer.jwks(),
            "https://accounts.google.com",
            "client-1",
            "n-1",
            NOW,
        )
        .unwrap();
    }
}

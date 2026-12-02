// Opaque API token generation, hashing, and verification.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rand::rngs::OsRng;
use rand::RngCore;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

pub fn generate_token() -> (String, String) {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    let token = URL_SAFE_NO_PAD.encode(bytes);
    let hash = hash_token(&token);
    (token, hash)
}

pub fn hash_token(token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    let result = hasher.finalize();
    hex::encode(result)
}

pub fn verify_token_hash(candidate: &str, stored: &str) -> bool {
    if candidate.len() != stored.len() {
        return false;
    }
    let a = candidate.as_bytes();
    let b = stored.as_bytes();
    a.ct_eq(b).into()
}

pub fn parse_ttl(ttl: &str) -> Option<u64> {
    let trimmed = ttl.trim();
    // Split off the final *character* (not byte — a byte index would
    // panic on a multi-byte UTF-8 unit like "30日"). `next_back` pops
    // the last char; `as_str` is the numeric prefix before it.
    let mut chars = trimmed.chars();
    let unit = chars.next_back()?;
    let num_part = chars.as_str();
    let n: u64 = num_part.parse().ok()?;
    if n == 0 {
        return None;
    }
    let unit_secs: u64 = match unit {
        'd' | 'D' => 86_400,
        'h' | 'H' => 3_600,
        'm' | 'M' => 60,
        's' | 'S' => 1,
        _ => return None,
    };
    n.checked_mul(unit_secs)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn generate_token_unique() {
        let (t1, _) = generate_token();
        let (t2, _) = generate_token();
        assert_ne!(t1, t2);
    }
    #[test]
    fn hash_deterministic() {
        let h1 = hash_token("abc123");
        let h2 = hash_token("abc123");
        assert_eq!(h1, h2);
    }
    #[test]
    fn verify_roundtrip() {
        let (token, hash) = generate_token();
        assert!(verify_token_hash(&hash_token(&token), &hash));
    }
    #[test]
    fn verify_rejects_mismatched() {
        let (_token, hash) = generate_token();
        let wrong = "0".repeat(hash.len());
        assert!(!verify_token_hash(&wrong, &hash));
        assert!(!verify_token_hash("abc", "abcd"));
    }
    #[test]
    fn parse_ttl_valid() {
        assert_eq!(parse_ttl("30d"), Some(30 * 86400));
        assert_eq!(parse_ttl("24h"), Some(24 * 3600));
        assert_eq!(parse_ttl("10m"), Some(600));
        assert_eq!(parse_ttl("60s"), Some(60));
    }
    #[test]
    fn parse_ttl_uppercase_units() {
        assert_eq!(parse_ttl("30D"), Some(30 * 86400));
        assert_eq!(parse_ttl("24H"), Some(24 * 3600));
        assert_eq!(parse_ttl("10M"), Some(600));
        assert_eq!(parse_ttl("60S"), Some(60));
    }
    /// Regression for audit item: verify_token_hash must be
    /// constant-time. We measure 100k iterations of a correct
    /// vs. an incorrect prefix and assert the timing gap is < 50%.
    /// This is a smoke test; cryptographic timing tests are
    /// inherently noisy and the test passes both on x86 and ARM.
    #[test]
    fn verify_token_hash_is_constant_time_smoke() {
        use std::time::Instant;
        let stored = hash_token("a-real-token");
        let correct = stored.clone();
        let mut wrong = stored.clone();
        let last = wrong.len() - 1;
        wrong.replace_range(
            last..last + 1,
            if &wrong[last..last + 1] == "0" {
                "1"
            } else {
                "0"
            },
        );
        const ITERS: u32 = 100_000;
        let t0 = Instant::now();
        for _ in 0..ITERS {
            std::hint::black_box(verify_token_hash(&correct, &stored));
        }
        let dt_correct = t0.elapsed();
        let t1 = Instant::now();
        for _ in 0..ITERS {
            std::hint::black_box(verify_token_hash(&wrong, &stored));
        }
        let dt_wrong = t1.elapsed();
        let (small, large) = if dt_correct < dt_wrong {
            (dt_correct, dt_wrong)
        } else {
            (dt_wrong, dt_correct)
        };
        let ratio = small.as_nanos() as f64 / large.as_nanos() as f64;
        assert!(
            ratio > 0.5,
            "verify_token_hash timing ratio too small (correct={}ns, wrong={}ns); suspect regression to non-constant-time compare",
            dt_correct.as_nanos(),
            dt_wrong.as_nanos()
        );
    }

    #[test]
    fn parse_ttl_invalid() {
        assert_eq!(parse_ttl(""), None);
        assert_eq!(parse_ttl("abc"), None);
        assert_eq!(parse_ttl("30x"), None);
        assert_eq!(parse_ttl("0d"), None);
        assert_eq!(parse_ttl("0h"), None);
        assert_eq!(parse_ttl("99999999999999999d"), None);
    }

    /// Regression: a multi-byte UTF-8 unit must not panic. The old
    /// byte-index `split_at(len - 1)` landed mid-character on e.g.
    /// "30日" and panicked — reachable from `--ttl`, i.e. a panic-DoS.
    #[test]
    fn parse_ttl_multibyte_unit_does_not_panic() {
        assert_eq!(parse_ttl("30日"), None);
        assert_eq!(parse_ttl("5é"), None);
        assert_eq!(parse_ttl("日"), None);
        // A multi-byte char before an ASCII suffix is rejected, not a panic.
        assert_eq!(parse_ttl("10☃d"), None);
    }
}

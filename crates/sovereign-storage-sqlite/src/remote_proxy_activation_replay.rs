//! Durable replay protection for authenticated remote proxy activation commands.

use sqlx::{Pool, Sqlite};
use uuid::Uuid;

const EXPIRED_NONCE_PRUNE_BATCH: i64 = 256;

use sovereign_core::{
    error::AppError,
    ports::RemoteProxyActivationReplayPort,
};

pub(crate) async fn consume_nonce(
    pool: &Pool<Sqlite>,
    certificate_sha256: &str,
    nonce: Uuid,
    expires_at_unix: i64,
    now_unix: i64,
) -> Result<bool, AppError> {
    if certificate_sha256.len() != 64
        || !certificate_sha256.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        || nonce.is_nil()
        || now_unix <= 0
        || expires_at_unix <= now_unix
    {
        return Err(AppError::validation("remote proxy activation replay claim is invalid"));
    }

    let mut transaction = pool.begin().await?;
    // Remove this exact expired key first so a legitimately new request can
    // reuse it, then reclaim only a bounded number of unrelated expired rows.
    // A single hostile request must not trigger an unbounded ledger sweep.
    sqlx::query(
        "DELETE FROM remote_proxy_activation_nonce \
         WHERE certificate_sha256=? AND nonce=? AND expires_at <= ?",
    )
    .bind(certificate_sha256)
    .bind(nonce.as_bytes().as_slice())
    .bind(now_unix)
    .execute(&mut *transaction)
    .await?;
    sqlx::query(
        "DELETE FROM remote_proxy_activation_nonce \
         WHERE (certificate_sha256, nonce) IN ( \
             SELECT certificate_sha256, nonce \
             FROM remote_proxy_activation_nonce \
             WHERE expires_at <= ? ORDER BY expires_at ASC LIMIT ? \
         )",
    )
    .bind(now_unix)
    .bind(EXPIRED_NONCE_PRUNE_BATCH)
    .execute(&mut *transaction)
    .await?;
    let inserted = sqlx::query(
        "INSERT INTO remote_proxy_activation_nonce(certificate_sha256,nonce,expires_at,created_at) \
         VALUES(?,?,?,?) ON CONFLICT(certificate_sha256,nonce) DO NOTHING",
    )
    .bind(certificate_sha256)
    .bind(nonce.as_bytes().as_slice())
    .bind(expires_at_unix)
    .bind(now_unix)
    .execute(&mut *transaction)
    .await?
    .rows_affected() == 1;
    transaction.commit().await?;
    Ok(inserted)
}

#[async_trait::async_trait]
impl RemoteProxyActivationReplayPort for crate::SqliteState {
    async fn consume_nonce(
        &self,
        certificate_sha256: &str,
        nonce: Uuid,
        expires_at_unix: i64,
        now_unix: i64,
    ) -> Result<bool, AppError> {
        consume_nonce(&self.pool, certificate_sha256, nonce, expires_at_unix, now_unix).await
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use sovereign_core::ports::RemoteProxyActivationReplayPort;

    #[tokio::test]
    async fn nonce_is_single_use_per_leaf_certificate() {
        let store = crate::SqliteState::open_in_memory_named("proxy_nonce_single_use").await.unwrap();
        let nonce = Uuid::new_v4();
        let cert_a = "a".repeat(64);
        let cert_b = "b".repeat(64);
        assert!(store.consume_nonce(&cert_a, nonce, 200, 100).await.unwrap());
        assert!(!store.consume_nonce(&cert_a, nonce, 200, 101).await.unwrap());
        assert!(store.consume_nonce(&cert_b, nonce, 200, 101).await.unwrap());
    }

    #[tokio::test]
    async fn expired_nonce_is_pruned_before_claim_and_can_be_reused() {
        let store = crate::SqliteState::open_in_memory_named("proxy_nonce_expiry").await.unwrap();
        let nonce = Uuid::new_v4();
        let cert = "c".repeat(64);
        assert!(store.consume_nonce(&cert, nonce, 100, 50).await.unwrap());
        assert!(store.consume_nonce(&cert, nonce, 200, 100).await.unwrap());
    }

    #[tokio::test]
    async fn expired_nonce_maintenance_is_bounded_per_claim() {
        let store = crate::SqliteState::open_in_memory_named("proxy_nonce_bounded_prune").await.unwrap();
        let cert = "e".repeat(64);
        for index in 0..300_u128 {
            let nonce = Uuid::from_u128(index + 1);
            sqlx::query(
                "INSERT INTO remote_proxy_activation_nonce(certificate_sha256,nonce,expires_at,created_at) VALUES(?,?,?,?)",
            )
            .bind(&cert)
            .bind(nonce.as_bytes().as_slice())
            .bind(50_i64)
            .bind(1_i64)
            .execute(store.pool())
            .await
            .unwrap();
        }
        let claimed_nonce = Uuid::new_v4();
        assert!(store.consume_nonce(&"f".repeat(64), claimed_nonce, 200, 100).await.unwrap());
        let remaining: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM remote_proxy_activation_nonce WHERE certificate_sha256=? AND expires_at<=?",
        )
        .bind(&cert)
        .bind(100_i64)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(remaining.0, 44);
    }

    #[tokio::test]
    async fn malformed_replay_claim_is_rejected() {
        let store = crate::SqliteState::open_in_memory_named("proxy_nonce_invalid").await.unwrap();
        assert!(store.consume_nonce(&"G".repeat(64), Uuid::new_v4(), 200, 100).await.is_err());
        assert!(store.consume_nonce(&"a".repeat(64), Uuid::nil(), 200, 100).await.is_err());
        assert!(store.consume_nonce(&"a".repeat(64), Uuid::new_v4(), 100, 100).await.is_err());
    }

    #[tokio::test]
    async fn concurrent_claims_allow_exactly_one_winner() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("replay.sqlite");
        let left_store = crate::SqliteState::open(&database).await.unwrap();
        let right_store = crate::SqliteState::open(&database).await.unwrap();
        let nonce = Uuid::new_v4();
        let cert = "d".repeat(64);
        let (left, right) = tokio::join!(
            left_store.consume_nonce(&cert, nonce, 200, 100),
            right_store.consume_nonce(&cert, nonce, 200, 100),
        );
        let successes = [left.unwrap(), right.unwrap()].into_iter().filter(|value| *value).count();
        assert_eq!(successes, 1);
    }
}

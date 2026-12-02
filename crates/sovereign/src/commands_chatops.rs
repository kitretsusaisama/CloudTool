// P7: Chatops CLI handlers — `sovereign chatops init|start|revoke|bindings`.
//
// These subcommands manage the Telegram bot lifecycle:
//   - `init` generates a 6-digit binding code + deeplink
//   - `start` runs the Telegram long-polling loop
//   - `revoke` unbinds a user's Telegram chat
//   - `bindings` lists active Telegram bindings

use std::sync::Arc;

use sovereign_core::domain::{kind, AuditEvent, Timestamp};
use sovereign_core::ports::StoragePort;

use crate::cli::ChatopsCmd;
use crate::exit::AppExit;
use crate::output::{Envelope, Output};

pub async fn run(cmd: &ChatopsCmd, out: &Output) -> crate::commands::Dispatch {
    match cmd {
        ChatopsCmd::Init { user } => {
            // Resolve the email to a user id. The user has to exist: a
            // code for a non-existent user would bind the chat to
            // nothing.
            let storage = match crate::commands_daemon::build_store().await {
                Some(s) => s,
                None => {
                    let _ = out.err("No database found. Run `sovereign init` first.");
                    return crate::commands::Dispatch::Err(AppExit::Usage);
                }
            };
            let (codes, _bindings, _pool) = match build_binding_stores().await {
                Some(stores) => stores,
                None => {
                    let _ =
                        out.err("cannot open the chatops binding store; run sovereign init first");
                    return crate::commands::Dispatch::Err(AppExit::Upstream);
                }
            };
            run_init(user, storage.as_ref(), codes.as_ref(), out).await
        }
        ChatopsCmd::Start { token } => run_start(token.as_deref(), out).await,
        ChatopsCmd::Revoke { user } => run_revoke(user, out).await,
        ChatopsCmd::Bindings => run_bindings(out).await,
    }
}

/// `sovereign chatops init --user <email>` — generate a 6-digit code.
///
/// The code is **persisted** before it is printed. The bot's `/start`
/// handler looks the code up in the `chatops_binding_code` table; a
/// code that was only printed and never stored could never be
/// consumed, so the binding flow was broken end to end — every
/// `/start <code>` came back "Invalid or expired code".
///
/// The code is stored against the user's **UUID**, not their email.
/// `poller::resolve_actor` parses the bound id as a `UserId` to look
/// up the user's role for the RBAC check; storing an email there
/// made the parse fail and the actor resolution fail closed.
///
/// The storage and the binding-code store are parameters rather than
/// looked up here, so the test can drive this against an in-memory
/// database instead of a file (a file-backed SQLite database in a
/// temp directory makes the whole test suite flaky under the
/// parallel load of `cargo test --workspace`).
async fn run_init(
    user: &str,
    storage: &dyn StoragePort,
    codes: &dyn sovereign_chatops::commands::BindingCodeStore,
    out: &Output,
) -> crate::commands::Dispatch {
    let user_id = match storage.get_user_by_email(user).await {
        Ok(Some(u)) => u.id.to_string(),
        Ok(None) => {
            let _ = out.err(&format!(
                "no user named `{user}`. Add one first: sovereign user add {user}"
            ));
            return crate::commands::Dispatch::Err(AppExit::Usage);
        }
        Err(e) => {
            let _ = out.err(&format!("storage: {e}"));
            return crate::commands::Dispatch::Err(AppExit::Generic);
        }
    };

    // Persist the code, then print it.
    let code = match codes.create_code(&user_id).await {
        Ok(c) => c,
        Err(e) => {
            let _ = out.err(&format!("could not create a binding code: {e}"));
            return crate::commands::Dispatch::Err(AppExit::Generic);
        }
    };

    // The bot name is read from SOVEREIGN_CHATOPS_BOT (env) first,
    // then falls back to the V0 default sovereign_bot. Operators
    // on Telegram with their own bot can override without rebuilding.
    let bot_name = std::env::var("SOVEREIGN_CHATOPS_BOT")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "sovereign_bot".to_string());
    let deeplink = format!("https://t.me/{bot_name}?start={code}");

    match out.format() {
        crate::output::Format::Text => {
            let _ = out.ok(&format!(
                "Binding code: {code}\n\
                 Share this deeplink with the user:\n  {deeplink}\n\
                 The user clicks the link and sends /start {code} to the bot.\n\
                 The code expires in 5 minutes."
            ));
        }
        _ => {
            let env = Envelope::ok(BindingInitData {
                code: &code,
                deeplink: &deeplink,
                user,
            });
            let _ = out.success(&env);
        }
    }
    crate::commands::Dispatch::Ok
}

/// Build SQLite-backed binding stores from the default database.
///
/// The pool is returned too: the per-user rate limiter lives in the
/// same database, and the two must share it.
async fn build_binding_stores() -> Option<(
    Arc<dyn sovereign_chatops::commands::BindingCodeStore>,
    Arc<dyn sovereign_chatops::commands::BindingStore>,
    sqlx::SqlitePool,
)> {
    let db_path = crate::connect::default_db_path();
    let pool = sqlx::SqlitePool::connect(&format!("sqlite:{}", db_path.to_string_lossy()))
        .await
        .ok()?;
    let store = sovereign_chatops::sqlite_store::SqliteBindingStore::new(pool.clone());
    store.migrate().await.ok()?;
    // Two separate Arc wraps sharing the same pool
    let codes: Arc<dyn sovereign_chatops::commands::BindingCodeStore> = Arc::new(
        sovereign_chatops::sqlite_store::SqliteBindingStore::new(pool.clone()),
    );
    let bindings: Arc<dyn sovereign_chatops::commands::BindingStore> = Arc::new(
        sovereign_chatops::sqlite_store::SqliteBindingStore::new(pool.clone()),
    );
    Some((codes, bindings, pool))
}

/// `sovereign chatops start` — run the Telegram poller.
async fn run_start(token: Option<&str>, out: &Output) -> crate::commands::Dispatch {
    let token = match token {
        Some(t) => t.to_string(),
        None => {
            let _ = out.err("SOVEREIGN_TELEGRAM_TOKEN not set. Use --token or set the env var.");
            return crate::commands::Dispatch::Err(AppExit::Usage);
        }
    };

    let _ = out.ok("Starting Telegram poller (Ctrl+C to stop)...");

    let client = Arc::new(sovereign_chatops::telegram::TelegramClient::new(&token));
    let registry = Arc::new(tokio::sync::RwLock::new(
        sovereign_chatops::commands::CommandRegistry::new(),
    ));

    // Try to open SQLite storage; fall back to no-runtime sentinel
    let storage: Arc<dyn sovereign_core::ports::StoragePort> =
        match crate::commands_daemon::build_store().await {
            Some(s) => s,
            None => {
                let _ = out.err("No database found. Run `sovereign init` first.");
                return crate::commands::Dispatch::Err(AppExit::Usage);
            }
        };

    // Use SQLite-backed binding stores when available
    let (binding_codes, bindings, rate_limiter) = match build_binding_stores().await {
        Some((codes, bindings, pool)) => {
            let _ = out.ok("Using SQLite-backed binding stores.");
            // The per-user rate limiter lives in the same database,
            // so the counter survives a restart.
            let limiter = Arc::new(sovereign_chatops::rate_limit::SqliteUserRateLimiter::new(
                pool,
                sovereign_chatops::rate_limit::MUTABLE_RATE_LIMIT,
            ));
            if let Err(e) = limiter.migrate().await {
                let _ = out.warn(&format!("cannot create the rate-limit table: {e}"));
            }
            (codes, bindings, limiter)
        }
        None => {
            let _ = out.ok("SQLite unavailable, using in-memory binding stores.");
            // Without a database there is no persistent limiter, so
            // the limit is not enforced. The chatops commands say so
            // when they start.
            let _ = out
                .warn("SQLite is unavailable: the mutating-command rate limit cannot be enforced.");
            (
                Arc::new(sovereign_chatops::commands::InMemoryBindingCodeStore::new())
                    as Arc<dyn sovereign_chatops::commands::BindingCodeStore>,
                Arc::new(sovereign_chatops::commands::InMemoryBindingStore::new())
                    as Arc<dyn sovereign_chatops::commands::BindingStore>,
                // A limit of 0 means unlimited. With no database
                // there is nothing to persist the counter in, so the
                // limit cannot be enforced — and the operator was
                // told so above.
                Arc::new(sovereign_chatops::rate_limit::SqliteUserRateLimiter::new(
                    sqlx::SqlitePool::connect("sqlite::memory:")
                        .await
                        .expect("an in-memory pool always opens"),
                    0,
                )),
            )
        }
    };

    // Build the command registry with built-in commands
    let builtins = sovereign_chatops::builtins::builtins(
        registry.clone(),
        binding_codes,
        bindings.clone(),
        storage.clone(),
        client.clone(),
    );
    *registry.write().await = builtins;

    // Create a broadcast channel for auto-notifications
    let (_tx, rx) = tokio::sync::broadcast::channel::<String>(64);

    // The host capability. The chatops commands own the protocol;
    // this provides the ability to act on the host.
    let host = crate::chatops_host::build_host_actions(storage.clone()).await;

    // Run the poller (blocks until Ctrl+C)
    sovereign_chatops::poller::run_poller(
        client.as_ref().clone(),
        registry,
        bindings,
        storage,
        rate_limiter,
        host,
        rx,
    )
    .await;

    crate::commands::Dispatch::Ok
}

/// `sovereign chatops revoke --user <email>` — unbind a user.
async fn run_revoke(user: &str, out: &Output) -> crate::commands::Dispatch {
    match build_binding_stores().await {
        Some((_codes, store, _pool)) => {
            let count = match store.unbind_by_user(user).await {
                Ok(c) => c,
                Err(e) => {
                    let _ = out.err(&format!("failed to revoke bindings: {e}"));
                    return crate::commands::Dispatch::Err(AppExit::Generic);
                }
            };
            if count == 0 {
                let _ = out.ok(&format!("No Telegram bindings found for {user}"));
            } else {
                // A Telegram binding is an auth integration (the chat
                // can act as the user); removing one is a security
                // event. Best-effort: the unbind already happened.
                if let Some(storage) = crate::commands_daemon::build_store().await {
                    if let Err(e) = storage
                        .append_audit(AuditEvent {
                            id: None,
                            ts: Timestamp::now(),
                            actor: "cli".to_string(),
                            kind: kind::USER_LOGIN,
                            target: Some(format!("user:{user}")),
                            payload: serde_json::json!({
                                "event": "chatops_revoke",
                                "user": user,
                                "revoked": count,
                            }),
                            policy_decision: None,
                        })
                        .await
                    {
                        tracing::warn!(user, count, error = %e, "bindings revoked but audit write failed");
                    }
                }
                let _ = out.ok(&format!("Revoked {count} Telegram binding(s) for {user}"));
            }
        }
        None => {
            let _ = out.err("cannot open chatops binding store; run sovereign init first");
            return crate::commands::Dispatch::Err(AppExit::Upstream);
        }
    }
    crate::commands::Dispatch::Ok
}

/// `sovereign chatops bindings` — list active bindings.
async fn run_bindings(out: &Output) -> crate::commands::Dispatch {
    match build_binding_stores().await {
        Some((_codes, store, _pool)) => {
            let bindings = match store.list_bindings().await {
                Ok(b) => b,
                Err(e) => {
                    let _ = out.err(&format!("failed to list bindings: {e}"));
                    return crate::commands::Dispatch::Err(AppExit::Generic);
                }
            };
            if bindings.is_empty() {
                let _ = out.ok("No active Telegram bindings.");
                return crate::commands::Dispatch::Ok;
            }
            match out.format() {
                crate::output::Format::Text => {
                    let mut lines = vec!["Active Telegram bindings:".to_string()];
                    for (chat_id, user_id) in &bindings {
                        lines.push(format!("  {chat_id} -> {user_id}"));
                    }
                    let _ = out.ok(&lines.join("\n"));
                }
                _ => {
                    let env = Envelope::ok(BindingListData {
                        bindings: bindings
                            .into_iter()
                            .map(|(chat_id, user)| BindingEntry { user, chat_id })
                            .collect(),
                    });
                    let _ = out.success(&env);
                }
            }
        }
        None => {
            let payload = BindingListData { bindings: vec![] };
            let env = Envelope::err(
                AppExit::Upstream,
                payload,
                "cannot open chatops binding store; run `sovereign init` first",
            );
            let _ = out.error(&env);
            return crate::commands::Dispatch::Err(AppExit::Upstream);
        }
    }
    crate::commands::Dispatch::Ok
}

#[derive(serde::Serialize)]
struct BindingInitData<'a> {
    code: &'a str,
    deeplink: &'a str,
    user: &'a str,
}

#[derive(serde::Serialize)]
struct BindingListData {
    bindings: Vec<BindingEntry>,
}

#[derive(serde::Serialize)]
struct BindingEntry {
    user: String,
    chat_id: i64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use sovereign_core::domain::NewUser;
    use sovereign_core::ports::StoragePort;

    /// An in-memory control plane plus an in-memory binding-code
    /// store, both sharing one uniquely-named database.
    ///
    /// In-memory rather than a file in a temp directory on purpose: a
    /// file-backed SQLite database makes the whole test suite flaky
    /// under the parallel load of `cargo test --workspace`, because
    /// every test binary opens its own file-backed database at the
    /// same time and the file locks contend.
    async fn in_memory_stores(
        name: &str,
    ) -> (
        Arc<dyn StoragePort>,
        Arc<dyn sovereign_chatops::commands::BindingCodeStore>,
        sqlx::SqlitePool,
    ) {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let uri = format!("file:{name}-{n}:?mode=memory&cache=shared");

        let state =
            sovereign_storage_sqlite::SqliteState::open_in_memory_named(&format!("{name}-{n}"))
                .await
                .expect("open in-memory state");

        // The binding store keeps its own pool onto the same
        // shared-cache database.
        let pool = sqlx::SqlitePool::connect(&uri).await.expect("pool");
        let store = sovereign_chatops::sqlite_store::SqliteBindingStore::new(pool.clone());
        store.migrate().await.expect("migrate binding tables");

        (
            Arc::new(state) as Arc<dyn StoragePort>,
            Arc::new(store) as Arc<dyn sovereign_chatops::commands::BindingCodeStore>,
            pool,
        )
    }

    /// REGRESSION: `sovereign chatops init` must **persist** the
    /// binding code.
    ///
    /// The bot's `/start <code>` handler looks the code up in the
    /// `chatops_binding_code` table. `init` used to generate a code,
    /// print it, and throw it away — so the code the operator shared
    /// with the user could never be consumed, and every `/start`
    /// answered "Invalid or expired code". The whole binding flow was
    /// non-functional.
    #[tokio::test]
    async fn chatops_init_persists_a_binding_code() {
        let (storage, codes, pool) = in_memory_stores("chatops-init").await;

        // Seed the user the code will be issued for.
        storage
            .create_user(NewUser {
                email: "alice@example.com".into(),
                role: sovereign_core::domain::UserRole::Admin,
            })
            .await
            .expect("seed user");

        let out = Output::new(crate::output::Format::Json, true);
        let d = run_init("alice@example.com", storage.as_ref(), codes.as_ref(), &out).await;
        assert!(
            matches!(d, crate::commands::Dispatch::Ok),
            "chatops init must succeed for an existing user"
        );

        // The code must be in the database, not just on the screen.
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT code, user_id FROM chatops_binding_code")
                .fetch_all(&pool)
                .await
                .expect("query");

        assert_eq!(
            rows.len(),
            1,
            "chatops init must persist exactly one binding code"
        );
        let (code, user_id) = &rows[0];
        assert_eq!(code.len(), 6, "the code must be 6 digits: {code:?}");

        // The stored id must be the user's **UUID**, not their email:
        // `poller::resolve_actor` parses it as a `UserId` to look up
        // the role for the RBAC check. An email there fails the parse
        // and the actor resolution fails closed — the binding would
        // exist but every command would be "Unauthorized".
        let parsed: sovereign_core::domain::UserId = user_id
            .parse()
            .expect("the stored user_id must parse as a UserId (UUID)");
        assert_ne!(
            user_id, "alice@example.com",
            "the user_id must be the UUID, not the email"
        );
        assert!(!parsed.is_nil());
    }

    /// A binding code for a user that does not exist must be
    /// refused: binding the chat to a non-existent user would leave
    /// the bot permanently unauthorized.
    #[tokio::test]
    async fn chatops_init_refuses_an_unknown_user() {
        let (storage, codes, _pool) = in_memory_stores("chatops-unknown").await;
        let out = Output::new(crate::output::Format::Json, true);
        let d = run_init("nobody@example.com", storage.as_ref(), codes.as_ref(), &out).await;
        assert!(
            matches!(d, crate::commands::Dispatch::Err(AppExit::Usage)),
            "chatops init must refuse an unknown user"
        );
    }
}

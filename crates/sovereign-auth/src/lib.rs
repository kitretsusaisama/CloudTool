pub mod id_token;
pub mod oidc;
pub mod password;
pub mod token;

#[cfg(any(test, feature = "testing"))]
pub mod test_id_token;

// RBAC lives in sovereign-core (no external deps). The auth crate
// re-exports it so CLI code that already depends on sovereign-auth
// does not need a second use line, and so the historical
// sovereign_auth::rbac import path keeps working.
pub use sovereign_core::rbac;

pub mod actor;

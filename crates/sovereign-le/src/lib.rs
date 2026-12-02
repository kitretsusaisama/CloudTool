// # sovereign-le
//
// **Let's Encrypt for Sovereign (V0.6 §S2).**
//
// Caddy already does automatic TLS for the app fleet — that is what
// `tls internal` in the Caddyfile is for. But the *system* servers
// (the operator's own nginx vhosts, the phpMyAdmin vhost) need real
// Let's Encrypt certificates, and the operator wants one command
// rather than a hand-rolled `certbot` invocation they have to remember
// the flags for.
//
// So this crate wraps certbot:
//!
//! - **`certbot`** — the argument construction is a pure function, so
//!   the exact argv is unit-tested. Getting a flag subtly wrong is
//!   how you end up with a certificate for the wrong domain.
//! - **`timer`** — the renewal timer (`OnCalendar=daily`,
//!   `Persistent=true`) so a host that was off when the timer should
//!   have fired still renews.
//! - **`dns`** — the DNS-01 provider credentials (Cloudflare, Route
//!   53), for the wildcard certificates HTTP-01 cannot issue. The
//!   token lives in a 0600 file, never on a command line.
//! - **`webroot`** — the ACME HTTP-01 challenge block, so the
//!   challenge can be fetched *before* the certificate exists.
//
// ## The staging escape hatch
//
// Let's Encrypt rate-limits issuance. Rehearsing against the
// production endpoint burns that quota, so `--staging` issues
// untrusted certificates with no rate limit. The staging path is the
// default recommendation for a first run, not an afterthought.

pub mod certbot;
pub mod dns;
pub mod install;
pub mod paths;
pub mod timer;
pub mod webroot;

/// Whether this host can run the Let's Encrypt flow.
///
/// The flow writes to `/etc/nginx/snippets`, `/var/lib/sovereign` and
/// `/etc/systemd/system`, and drives `systemctl` and `certbot`. None
/// of that exists on another platform — and a development machine
/// running Windows would otherwise have `C:\var\lib\sovereign`
/// created under it by an innocent-looking command.
///
/// So the check is explicit: the command refuses, with a reason,
/// rather than scattering directories across a filesystem it does not
/// understand.
pub fn is_supported_host() -> bool {
    cfg!(target_os = "linux")
}

/// The reason the flow cannot run on this host.
pub const UNSUPPORTED_HOST: &str =
    "Let's Encrypt for system servers is only supported on Linux hosts \
     (it writes /etc/nginx/snippets, /var/lib/sovereign and \
     /etc/systemd/system, and drives certbot and systemd)";

pub use certbot::{
    live_paths, renew, renew_args, run_certbot, validate_domain, CertPaths, CertService, Challenge,
    DnsProvider, IssueRequest, LeError,
};
pub use dns::{credentials_path, DnsCredentials, CREDENTIALS_DIR};
pub use install::{
    default_binary_path, install_renewal_timer, issue_and_install, nginx_tls_snippet_path,
    remove_renewal_timer, render_nginx_tls_snippet, renewal_timer_status, write_nginx_tls_snippet,
    IssueOutcome, NGINX_SNIPPET_DIR,
};
pub use timer::{
    render_service_unit, render_timer_unit, service_unit_path, timer_unit_path, RENEW_SERVICE_NAME,
    RENEW_TIMER_NAME,
};
pub use webroot::{
    challenge_snippet_path, ensure_webroot, render_challenge_location, webroot_path,
    write_challenge_snippet, DEFAULT_WEBROOT,
};

#[cfg(test)]
mod tests {
    use super::*;

    /// The host guard must agree with the platform it is compiled
    /// for. If it ever claimed to support a platform the flow cannot
    /// run on, the command would start writing to `/etc` on a
    /// machine that has no `/etc`.
    #[test]
    fn the_host_guard_agrees_with_the_platform() {
        assert_eq!(is_supported_host(), cfg!(target_os = "linux"));
    }

    /// The refusal must say *why*, and name the paths that make it
    /// Linux-only. A bare "unsupported" sends the operator looking in
    /// the wrong place.
    #[test]
    fn the_refusal_explains_itself() {
        assert!(UNSUPPORTED_HOST.contains("Linux"), "{UNSUPPORTED_HOST}");
        assert!(
            UNSUPPORTED_HOST.contains("/etc/systemd/system"),
            "{UNSUPPORTED_HOST}"
        );
    }
}

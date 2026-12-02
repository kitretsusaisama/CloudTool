// The ACME HTTP-01 challenge webroot.
//
// certbot's HTTP-01 plugin writes a token file into a directory and
// asks the CA to fetch it over HTTP. For that to work, the web
// server has to serve that directory at
// `/.well-known/acme-challenge/`.
//
// On a Sovereign host there are two servers: Caddy fronts the app
// fleet, and the system nginx serves the operator's own vhosts
// (phpMyAdmin, static sites). The challenge has to be served by
// whichever server owns the domain the certificate is for — and it
// has to be served **before** the certificate exists, which is the
// chicken-and-egg problem of HTTP-01.
//
// The way out is a `location` block that serves the challenge
// directory unconditionally, on plain HTTP, with no TLS. That block
// is what this module renders.

use std::path::{Path, PathBuf};

/// The directory certbot writes the challenge files into.
pub const DEFAULT_WEBROOT: &str = "/var/lib/sovereign/acme-webroot";

/// The path of the webroot.
pub fn webroot_path() -> PathBuf {
    PathBuf::from(DEFAULT_WEBROOT)
}

/// Render the nginx `location` block that serves the challenge.
///
/// The block must come **before** any `location /` in the server, or
/// nginx will not reach it. `^~` makes the prefix match take
/// precedence over the regular-expression locations, and `default_type
/// "text/plain"` makes certbot's parser happy.
///
/// `allow all;` is deliberate: the challenge token is public by
/// design — it is the proof that the domain is yours, and the CA
/// fetches it from the internet. Restricting it would break issuance.
pub fn render_challenge_location(webroot: &Path) -> String {
    format!(
        r#"# Managed by Sovereign. Do not edit by hand.
# The ACME HTTP-01 challenge. This block must appear before any
# `location /` in the server, and it is served over plain HTTP:
# the challenge has to be fetchable *before* the certificate exists.
location ^~ /.well-known/acme-challenge/ {{
    allow all;
    root {webroot};
    default_type "text/plain";
}}
"#,
        webroot = crate::paths::posix(webroot),
    )
}

/// The path of the nginx snippet that holds the challenge block.
pub fn challenge_snippet_path() -> PathBuf {
    PathBuf::from("/etc/nginx/snippets/sovereign-acme-challenge.conf")
}

/// Write the challenge snippet.
///
/// Returns the path it was written to.
pub async fn write_challenge_snippet() -> Result<PathBuf, crate::certbot::LeError> {
    use crate::certbot::LeError;
    let path = challenge_snippet_path();
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| LeError::Write {
                path: parent.display().to_string(),
                message: e.to_string(),
            })?;
    }
    let body = render_challenge_location(&webroot_path());
    tokio::fs::write(&path, body.as_bytes())
        .await
        .map_err(|e| LeError::Write {
            path: path.display().to_string(),
            message: e.to_string(),
        })?;
    Ok(path)
}

/// Create the webroot directory so certbot can write into it.
pub async fn ensure_webroot() -> Result<PathBuf, crate::certbot::LeError> {
    use crate::certbot::LeError;
    let path = webroot_path();
    tokio::fs::create_dir_all(&path)
        .await
        .map_err(|e| LeError::Write {
            path: path.display().to_string(),
            message: e.to_string(),
        })?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The block must be a `location` that nginx reaches before the
    /// catch-all.
    #[test]
    fn the_challenge_block_is_an_early_prefix_location() {
        let block = render_challenge_location(&webroot_path());
        assert!(
            block.contains("location ^~ /.well-known/acme-challenge/"),
            "{block}"
        );
        assert!(block.contains("allow all;"), "{block}");
    }

    /// The block must point at the webroot certbot writes into.
    #[test]
    fn the_challenge_block_points_at_the_webroot() {
        let block = render_challenge_location(&webroot_path());
        assert!(block.contains(DEFAULT_WEBROOT), "{block}");
        assert!(block.contains("default_type"), "{block}");
    }

    /// The webroot is under the sovereign data directory, not
    /// somewhere a random web server might serve.
    #[test]
    fn the_webroot_is_under_the_sovereign_data_directory() {
        assert!(DEFAULT_WEBROOT.starts_with("/var/lib/sovereign/"));
    }

    /// The snippet lives where nginx's `include` will find it.
    #[test]
    fn the_snippet_is_in_the_nginx_snippets_directory() {
        assert!(
            challenge_snippet_path()
                .to_string_lossy()
                .starts_with("/etc/nginx/snippets/"),
            "{}",
            challenge_snippet_path().display()
        );
    }
}

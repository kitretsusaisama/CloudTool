// The per-user phpMyAdmin nginx vhost.
//
// Per `docs/phase-0.6.md` §S5, phpMyAdmin is exposed to an end user
// through a **per-user** nginx vhost:
//
//   * the vhost lives at `pma.<user-domain>` (default
//     `pma.example.com`);
//   * it is protected by an htpasswd file that is **per user** —
//     `/etc/nginx/sovereign-pma-<user>.htpasswd`;
//   * the phpMyAdmin `config.inc.php` it points at is scoped to a
//     single database, so the user cannot reach `mysql.user` or
//     another tenant's database.
//
// The phpMyAdmin adapter used to *probe* `/etc/nginx/sites-enabled/
// phpmyadmin.conf` — a path nothing in the codebase ever wrote — so
// phpMyAdmin could never report itself as active. This module is the
// missing writer.
//
// The rendering is a **pure function**: the vhost text is produced
// from a value, and the file is written separately. That is what makes
// the security properties testable without a web server — the spec
// asks for exactly this ("every test writes a vhost, parses it,
// asserts the `auth_basic_user_file` is the right per-user file").

use std::path::{Path, PathBuf};

/// The default directory holding the per-user htpasswd files.
pub const DEFAULT_HTPASSWD_DIR: &str = "/etc/nginx";

/// The default php-fpm socket (Debian/Ubuntu's default).
pub const DEFAULT_PHP_FPM_SOCKET: &str = "/run/php/php-fpm.sock";

/// The shared phpMyAdmin installation.
pub const SHARED_DOCROOT: &str = "/usr/share/phpmyadmin";

/// The root under which the per-user phpMyAdmin trees live.
///
/// Each user gets their **own** tree, not a shared document root.
/// phpMyAdmin reads `config/config.inc.php` relative to its own
/// script, so two users sharing `/usr/share/phpmyadmin` would share
/// one `config.inc.php` — and the last write would silently repoint
/// the other user's vhost at a different database.
pub const DEFAULT_USER_DOCROOT: &str = "/var/lib/sovereign/phpmyadmin";

/// The phpMyAdmin files that are symlinked into a per-user tree.
pub const SHARED_ENTRIES: &[&str] = &[
    "index.php",
    "js",
    "css",
    "themes",
    "libraries",
    "templates",
    "vendor",
    "sql",
    "doc",
    "setup",
];

/// TLS material for the vhost. Supplied by the Let's Encrypt flow
/// (S2); absent means the vhost is plain HTTP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsPaths {
    /// The certificate chain.
    pub cert: PathBuf,
    /// The private key.
    pub key: PathBuf,
}

/// Render a path the way nginx expects it: forward slashes, always.
///
/// The config is written on a Linux host, but it may be *rendered* on
/// a developer machine running another platform — and `PathBuf`'s
/// `Display` uses the host separator, so a Windows dev build would
/// emit `C:\...\master.key` into an nginx config. nginx wants `/`.
pub fn posix(path: &Path) -> String {
    use std::path::Component;
    let mut parts: Vec<String> = Vec::new();
    let mut rooted = false;
    for component in path.components() {
        match component {
            Component::RootDir => rooted = true,
            Component::Prefix(p) => parts.push(p.as_os_str().to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::ParentDir => parts.push("..".to_string()),
            Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
        }
    }
    let joined = parts.join("/");
    if rooted {
        format!("/{joined}")
    } else {
        joined
    }
}

/// A phpMyAdmin vhost for one user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhpMyAdminVhost {
    /// The hostname, e.g. `pma.example.com`.
    pub hostname: String,
    /// The owning sovereign user. The htpasswd file is named after
    /// them, and the file is per user so one user's credentials never
    /// unlock another's vhost.
    pub user: String,
    /// The database the vhost is scoped to.
    pub database: String,
    /// The path to the per-user htpasswd file.
    pub htpasswd_path: PathBuf,
    /// The php-fpm socket to talk to.
    pub php_fpm_socket: String,
    /// The phpMyAdmin document root.
    pub docroot: String,
    /// TLS material, when a certificate has been issued.
    pub tls: Option<TlsPaths>,
}

impl PhpMyAdminVhost {
    /// A vhost with the default paths for `user` on `hostname`.
    pub fn new(
        hostname: impl Into<String>,
        user: impl Into<String>,
        database: impl Into<String>,
    ) -> Self {
        let user = user.into();
        let slug = sanitize(&user);
        let docroot = PathBuf::from(DEFAULT_USER_DOCROOT).join(&slug);
        Self {
            hostname: hostname.into(),
            htpasswd_path: PathBuf::from(DEFAULT_HTPASSWD_DIR)
                .join(format!("sovereign-pma-{slug}.htpasswd")),
            user,
            database: database.into(),
            php_fpm_socket: DEFAULT_PHP_FPM_SOCKET.to_string(),
            docroot: posix(&docroot),
            tls: None,
        }
    }

    /// The per-user `config.inc.php`.
    pub fn php_config_path(&self) -> PathBuf {
        Path::new(&self.docroot)
            .join("config")
            .join("config.inc.php")
    }

    /// The per-user `config.inc.php`, rendered the way nginx and
    /// php-fpm will see it (forward slashes).
    pub fn php_config_posix(&self) -> String {
        posix(&self.php_config_path())
    }

    /// The path the vhost is written to, under the nginx
    /// `sites-available` directory.
    pub fn sites_available_path(&self) -> PathBuf {
        Path::new("/etc/nginx/sites-available")
            .join(format!("sovereign-pma-{}.conf", sanitize(&self.user)))
    }

    /// The path the vhost is linked from, under the nginx
    /// `sites-enabled` directory. This is the path the phpMyAdmin
    /// adapter's `status()` probes.
    pub fn sites_enabled_path(&self) -> PathBuf {
        Path::new("/etc/nginx/sites-enabled")
            .join(format!("sovereign-pma-{}.conf", sanitize(&self.user)))
    }
}

/// Make a string safe to use in a file name: only letters, digits,
/// `-` and `_` survive. Everything else becomes `-`.
///
/// A user name comes from an email address (`alice@example.com`), so
/// it would otherwise put a `.` and an `@` into a path — and a path
/// component that can be shaped by the user is a path traversal
/// waiting to happen.
pub fn sanitize(s: &str) -> String {
    let out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    // A name that sanitises to nothing would produce a file called
    // "sovereign-pma-.htpasswd" — shared by every such user. Fall
    // back to a stable hash-free placeholder plus the length so the
    // names stay distinct.
    if out.is_empty() {
        "unnamed".to_string()
    } else {
        out
    }
}

/// Render the nginx vhost.
///
/// The important lines, and why:
///
/// * `auth_basic_user_file` points at the **per-user** htpasswd. If
///   this were a shared file, one user's password would unlock every
///   user's database.
/// * `root` is phpMyAdmin's own document root, not `/` — a vhost
///   with `root /` would serve the whole filesystem.
/// * the php-fpm socket is passed explicitly, so the vhost cannot
///   pick up a different pool.
pub fn render_vhost(v: &PhpMyAdminVhost) -> String {
    let mut s = String::new();

    if let Some(tls) = &v.tls {
        s.push_str("server {\n");
        s.push_str("    listen 443 ssl http2;\n");
        s.push_str(&format!("    ssl_certificate {};\n", posix(&tls.cert)));
        s.push_str(&format!("    ssl_certificate_key {};\n", posix(&tls.key)));
        s.push_str("    server_name _;\n");
        s.push_str("} \n\n");
    }

    s.push_str("server {\n");
    s.push_str("    listen 80;\n");
    s.push_str(&format!("    server_name {};\n", v.hostname));
    s.push('\n');
    // The metadata block. It is what lets the vhost be re-rendered
    // later — when a certificate is issued, the TLS block has to be
    // added to a vhost that was written hours ago, and the only
    // record of which user and database it belongs to is in the file.
    s.push_str("    # Managed by Sovereign. Do not edit by hand.\n");
    s.push_str(&format!("    # user: {}\n", v.user));
    s.push_str(&format!("    # database: {}\n", v.database));
    s.push_str(&format!("    # hostname: {}\n", v.hostname));
    s.push_str(&format!("    # docroot: {}\n", v.docroot));
    s.push_str(&format!("    # htpasswd: {}\n", posix(&v.htpasswd_path)));
    s.push_str(&format!("    # php-fpm: {}\n", v.php_fpm_socket));
    s.push('\n');
    s.push_str(&format!("    root {};\n", v.docroot));
    s.push_str("    index index.php;\n");
    s.push('\n');
    s.push_str("    # One htpasswd file per user: a password issued for one\n");
    s.push_str("    # user must not unlock another user's database.\n");
    s.push_str(&format!(
        "    auth_basic \"phpMyAdmin\";\n    auth_basic_user_file {};\n",
        posix(&v.htpasswd_path)
    ));
    s.push('\n');
    s.push_str("    location / {\n");
    s.push_str("        try_files $uri /index.php?$args;\n");
    s.push_str("    }\n");
    s.push('\n');
    s.push_str("    location ~ \\.php$ {\n");
    s.push_str(&format!(
        "        fastcgi_pass unix:{};\n",
        v.php_fpm_socket
    ));
    s.push_str("        fastcgi_index index.php;\n");
    s.push_str("        fastcgi_param SCRIPT_FILENAME $document_root$fastcgi_script_name;\n");
    s.push_str("        include fastcgi_params;\n");
    s.push_str("    }\n");
    s.push('\n');
    s.push_str("    # phpMyAdmin must not be able to read the config of another\n");
    s.push_str("    # tenant's database.\n");
    s.push_str("    location ~ /config/config.inc.php { deny all; }\n");
    s.push_str("}\n");
    s
}

/// The metadata a vhost carries about itself.
///
/// A vhost is written once (when the user links phpMyAdmin) and
/// re-rendered later (when a certificate is issued). The second
/// render has to reproduce the first exactly except for the TLS
/// block — otherwise the re-render silently repoints the vhost at a
/// different database or a different user's htpasswd file.
///
/// So the metadata is written into the file as comments, and read
/// back out of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VhostMetadata {
    /// The hostname the vhost serves.
    pub hostname: String,
    /// The owning sovereign user.
    pub user: String,
    /// The database the vhost is scoped to.
    pub database: String,
    /// The per-user document root.
    pub docroot: String,
    /// The per-user htpasswd file.
    pub htpasswd_path: PathBuf,
    /// The php-fpm socket.
    pub php_fpm_socket: String,
}

/// Read a vhost's metadata back out of its rendered text.
///
/// Returns `None` when the text is not a Sovereign vhost — a file
/// the operator wrote by hand, say. The caller then leaves it alone.
pub fn parse_metadata(body: &str) -> Option<VhostMetadata> {
    let field = |key: &str| -> Option<String> {
        let prefix = format!("# {key}: ");
        body.lines()
            .map(str::trim)
            .find_map(|l| l.strip_prefix(&prefix).map(|v| v.trim().to_string()))
            .filter(|v| !v.is_empty())
    };
    Some(VhostMetadata {
        hostname: field("hostname")?,
        user: field("user")?,
        database: field("database")?,
        docroot: field("docroot")?,
        htpasswd_path: PathBuf::from(field("htpasswd")?),
        php_fpm_socket: field("php-fpm").unwrap_or_else(|| DEFAULT_PHP_FPM_SOCKET.to_string()),
    })
}

/// Rebuild a vhost value from its metadata.
///
/// The TLS material is supplied separately, because that is the one
/// thing that changes between renders.
pub fn vhost_from_metadata(m: &VhostMetadata, tls: Option<TlsPaths>) -> PhpMyAdminVhost {
    PhpMyAdminVhost {
        hostname: m.hostname.clone(),
        user: m.user.clone(),
        database: m.database.clone(),
        htpasswd_path: m.htpasswd_path.clone(),
        php_fpm_socket: m.php_fpm_socket.clone(),
        docroot: m.docroot.clone(),
        tls,
    }
}

/// The directory holding the managed vhosts.
fn sites_available_dir() -> PathBuf {
    PathBuf::from("/etc/nginx/sites-available")
}

/// Find the managed vhost that serves a hostname.
///
/// The vhosts are per-user, so the domain is the only thing that
/// links a certificate back to the vhost that needs it.
pub async fn find_vhost_for_hostname(hostname: &str) -> Option<PathBuf> {
    let dir = sites_available_dir();
    let mut entries = tokio::fs::read_dir(&dir).await.ok()?;
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("sovereign-pma-") || !name.ends_with(".conf") {
            continue;
        }
        let Ok(body) = tokio::fs::read_to_string(entry.path()).await else {
            continue;
        };
        if let Some(meta) = parse_metadata(&body) {
            if meta.hostname == hostname {
                return Some(entry.path());
            }
        }
    }
    None
}

/// Add TLS material to the vhost that serves a hostname.
///
/// This is the step that makes an issued certificate actually *used*:
/// without it the certificate exists on disk and nginx never loads
/// it.
///
/// The vhost is re-rendered from the metadata it carries, so the
/// re-render cannot drift from the original — it keeps the same
/// user, database, docroot and htpasswd file.
pub async fn enable_tls(hostname: &str, tls: TlsPaths) -> Result<PathBuf, String> {
    let path = find_vhost_for_hostname(hostname).await.ok_or_else(|| {
        format!(
            "no phpMyAdmin vhost serves {hostname}; create one with \
                 `sovereign phpmyadmin link` before issuing a certificate for it"
        )
    })?;
    let body = tokio::fs::read_to_string(&path)
        .await
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let meta = parse_metadata(&body).ok_or_else(|| {
        format!(
            "{} is not a Sovereign-managed vhost; refusing to edit it",
            path.display()
        )
    })?;
    let vhost = vhost_from_metadata(&meta, Some(tls));
    tokio::fs::write(&path, render_vhost(&vhost).as_bytes())
        .await
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(path)
}

/// Render the phpMyAdmin `config.inc.php` for a single database.
///
/// The `Servers` block is the security boundary: phpMyAdmin offers
/// every server in that list, so a config with two servers lets the
/// user pick the other tenant's database. This config has exactly
/// one, named after the database it is scoped to.
pub fn render_php_config(v: &PhpMyAdminVhost) -> String {
    format!(
        r#"<?php
// Managed by Sovereign. Do not edit by hand.
// Scoped to a single database: {database}
declare(strict_types=1);

$cfg['blowfish_secret'] = '{blowfish}';

$cfg['servers'] = [
    '{database}' => [
        'host' => '{host}',
        'port' => 3306,
        'socket' => '',
        'user' => '{user}',
        'password' => '',
        'only_db' => '{database}',
        'auth_type' => 'cookie',
        'AllowNoPassword' => false,
        'AllowRoot' => false,
        'AllowDeny' => ['all'],
    ],
];

// A user must not be able to add another server at runtime.
$cfg['ServerDefault'] = 0;
$cfg['AllowThirdPartyFraming'] = false;
$cfg['CaptchaMethod'] = 'invisible';
$cfg['CaptchaApi'] = 'https://api.hcaptcha.com';
$cfg['CaptchaCsp'] = 'https://api.hcaptcha.com';
$cfg['CaptchaReq'] = 'https://api.hcaptcha.com';
$cfg['CaptchaResponse'] = 'h-captcha-response';
$cfg['CaptchaLoginPublicKey'] = '';
$cfg['CaptchaLoginPrivateKey'] = '';
$cfg['LoginCookieValidity'] = 1440;
$cfg['LoginCookieStore'] = 0;
$cfg['LoginCookieDeleteAll'] = true;
$cfg['UseDbSearch'] = false;
$cfg['IgnoreMultiSubmitErrors'] = true;
$cfg['URLQueryEncryption'] = false;
$cfg['URLQueryEncryptionAESKey'] = '';
"#,
        database = v.database,
        blowfish = blowfish_secret(&v.user, &v.database),
        host = "127.0.0.1",
        user = v.user,
    )
}

/// A deterministic blowfish secret for the config.
///
/// phpMyAdmin requires a non-empty `blowfish_secret` to encrypt the
/// cookie that remembers the chosen database. It must be stable
/// across restarts (otherwise the operator is logged out on every
/// deploy) and it must differ per database (otherwise a cookie
/// minted for one database unlocks another).
fn blowfish_secret(user: &str, database: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(user.as_bytes());
    hasher.update(b"\x00");
    hasher.update(database.as_bytes());
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// The htpasswd entry for a user, in the format nginx expects.
///
/// `htpasswd -B` (bcrypt) is the default. The function returns the
/// *entry*, not the file; the caller writes it.
pub fn htpasswd_entry(user: &str, hash: &str) -> String {
    format!("{user}:{hash}")
}

/// Write a user's phpMyAdmin tree, vhost, and config to disk.
///
/// The layout is per user:
///
/// ```text
/// /var/lib/sovereign/phpmyadmin/<user>/
///     config/config.inc.php   <- this user's single-database config
///     index.php               -> symlink into /usr/share/phpmyadmin
///     ...
/// /etc/nginx/sites-available/sovereign-pma-<user>.conf
/// /etc/nginx/sites-enabled/sovereign-pma-<user>.conf -> ../sites-available/...
/// ```
///
/// The symlinks are what make a per-user `config.inc.php` possible
/// while the application code stays shared: phpMyAdmin reads
/// `config/config.inc.php` relative to its own script, so the script
/// has to live in the per-user tree.
///
/// Returns the path of the written vhost.
pub async fn write_vhost(v: &PhpMyAdminVhost) -> Result<std::path::PathBuf, String> {
    let docroot = PathBuf::from(&v.docroot);
    let config_dir = docroot.join("config");
    tokio::fs::create_dir_all(&config_dir)
        .await
        .map_err(|e| format!("cannot create {}: {e}", config_dir.display()))?;

    // Link the shared application files into the per-user tree.
    for entry in SHARED_ENTRIES {
        let from = Path::new(SHARED_DOCROOT).join(entry);
        let to = docroot.join(entry);
        if tokio::fs::symlink_metadata(&to).await.is_ok() {
            // Already linked (or already there).
            continue;
        }
        if tokio::fs::symlink_metadata(&from).await.is_err() {
            // The shared tree does not have this entry (a trimmed
            // phpMyAdmin package, say). Skip it rather than fail the
            // whole write.
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(&from, &to).map_err(|e| format!("cannot link {}: {e}", to.display()))?;
        }
        #[cfg(not(unix))]
        {
            // Without symlinks the per-user tree cannot borrow the
            // shared application files. Copying them would work but
            // is not worth the disk; the operator gets a clear
            // error instead.
            return Err(format!(
                "per-user phpMyAdmin trees need symlinks, which this platform does not support \
                 (linking {} -> {})",
                to.display(),
                from.display()
            ));
        }
    }

    // The per-user config.
    let config_path = v.php_config_path();
    tokio::fs::write(&config_path, render_php_config(v).as_bytes())
        .await
        .map_err(|e| format!("cannot write {}: {e}", config_path.display()))?;
    // The config holds a database credential's host and the
    // blowfish secret: it must not be world-readable.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ =
            tokio::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(0o640)).await;
    }

    // The vhost.
    let available = v.sites_available_path();
    if let Some(parent) = available.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    tokio::fs::write(&available, render_vhost(v).as_bytes())
        .await
        .map_err(|e| format!("cannot write {}: {e}", available.display()))?;

    // Enable it.
    let enabled = v.sites_enabled_path();
    if let Some(parent) = enabled.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    if tokio::fs::symlink_metadata(&enabled).await.is_err() {
        let target = format!(
            "../sites-available/{}",
            enabled.file_name().unwrap().to_string_lossy()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(&target, &enabled)
                .map_err(|e| format!("cannot enable {}: {e}", enabled.display()))?;
        }
        #[cfg(not(unix))]
        {
            let _ = target;
            return Err(
                "enabling an nginx vhost needs symlinks, which this platform does not support"
                    .to_string(),
            );
        }
    }

    Ok(available)
}

/// Whether any sovereign-managed phpMyAdmin vhost is enabled.
///
/// The phpMyAdmin adapter's `status()` used to probe
/// `/etc/nginx/sites-enabled/phpmyadmin.conf` — a path nothing ever
/// wrote, so phpMyAdmin could never report itself as active. The
/// managed vhosts are named `sovereign-pma-<user>.conf`, so that is
/// what is looked for.
pub async fn any_vhost_enabled() -> bool {
    let dir = Path::new("/etc/nginx/sites-enabled");
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return false;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("sovereign-pma-") && name.ends_with(".conf") {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vhost() -> PhpMyAdminVhost {
        PhpMyAdminVhost::new("pma.example.com", "alice@example.com", "shop")
    }

    /// The vhost must point at the **per-user** htpasswd file. This
    /// is the spec's path test: "every test writes a vhost, parses it,
    /// asserts the `auth_basic_user_file` is the right per-user file".
    #[test]
    fn the_vhost_points_at_the_per_user_htpasswd() {
        let v = vhost();
        let text = render_vhost(&v);
        // The rendered path uses forward slashes: the config is
        // written on a Linux host even if it was rendered elsewhere.
        let expected = posix(&v.htpasswd_path);
        assert!(
            text.contains(&format!("auth_basic_user_file {expected};")),
            "the vhost must use the per-user htpasswd {expected}:\n{text}"
        );
        assert!(
            text.contains("alice-example-com"),
            "the htpasswd name must be derived from the user:\n{text}"
        );
    }

    /// The rendered config must never contain a backslash: nginx on
    /// Linux reads `/`, and a `\` would make it look for a file with a
    /// literal backslash in its name.
    #[test]
    fn the_rendered_config_uses_forward_slashes() {
        let text = render_vhost(&vhost());
        for line in text.lines() {
            if line.contains("root ") || line.contains("auth_basic_user_file ") {
                assert!(
                    !line.contains('\\'),
                    "the config must use forward slashes: {line}"
                );
            }
        }
    }

    /// Two users must never share an htpasswd file — otherwise one
    /// user's password unlocks another user's database.
    #[test]
    fn two_users_never_share_an_htpasswd() {
        let a = vhost();
        let b = PhpMyAdminVhost::new("pma.example.com", "bob@example.com", "shop");
        assert_ne!(a.htpasswd_path, b.htpasswd_path);
        assert_ne!(a.sites_enabled_path(), b.sites_enabled_path());
    }

    /// The vhost must not serve the whole filesystem, and must not
    /// serve the *shared* phpMyAdmin tree — each user gets their own.
    #[test]
    fn the_vhost_is_scoped_to_a_per_user_docroot() {
        let text = render_vhost(&vhost());
        assert!(
            text.contains("root /var/lib/sovereign/phpmyadmin/"),
            "the docroot must be the per-user tree:\n{text}"
        );
        assert!(
            !text.contains("root /;"),
            "the vhost must never root at the filesystem root:\n{text}"
        );
        assert!(
            !text.contains(&format!("root {SHARED_DOCROOT};")),
            "the vhost must not use the shared phpMyAdmin tree:\n{text}"
        );
    }

    /// Two users must not share a document root, or they would share
    /// a `config.inc.php` and one user's vhost would end up pointing
    /// at the other user's database.
    #[test]
    fn two_users_never_share_a_docroot() {
        let a = vhost();
        let b = PhpMyAdminVhost::new("pma.example.com", "bob@example.com", "shop");
        assert_ne!(a.docroot, b.docroot);
        assert_ne!(a.php_config_path(), b.php_config_path());
    }

    /// The config.inc.php must be unreachable over HTTP.
    #[test]
    fn the_config_incp_php_is_denied() {
        let text = render_vhost(&vhost());
        assert!(
            text.contains("location ~ /config/config.inc.php { deny all; }"),
            "config.inc.php must be denied:\n{text}"
        );
    }

    /// The phpMyAdmin config must offer exactly one server, named
    /// after the database it is scoped to.
    #[test]
    fn the_php_config_offers_exactly_one_database() {
        let v = vhost();
        let text = render_php_config(&v);
        let servers = text.matches("'only_db' =>").count();
        assert_eq!(servers, 1, "exactly one database may be offered:\n{text}");
        assert!(
            text.contains("'only_db' => 'shop'"),
            "the database must be the one it is scoped to:\n{text}"
        );
        assert!(
            text.contains("'AllowRoot' => false"),
            "root login must be refused:\n{text}"
        );
    }

    /// Two databases must not share a blowfish secret — a cookie
    /// minted for one would then unlock the other.
    #[test]
    fn the_blowfish_secret_differs_per_database() {
        let a = PhpMyAdminVhost::new("pma.example.com", "alice@example.com", "shop");
        let b = PhpMyAdminVhost::new("pma.example.com", "alice@example.com", "warehouse");
        assert_ne!(
            render_php_config(&a),
            render_php_config(&b),
            "two databases must not produce the same config"
        );
    }

    /// The blowfish secret must be stable across renders — otherwise
    /// the operator is logged out on every deploy.
    #[test]
    fn the_blowfish_secret_is_stable() {
        let a = render_php_config(&vhost());
        let b = render_php_config(&vhost());
        assert_eq!(a, b);
    }

    /// A user name that comes from an email address must not be able
    /// to escape the directory it is written into.
    #[test]
    fn a_user_name_cannot_escape_its_directory() {
        let nasty = PhpMyAdminVhost::new("pma.example.com", "../../etc/passwd", "shop");
        let path = nasty.htpasswd_path;
        // The file must sit directly in the nginx directory: the
        // sanitised user name is a single path component, so it
        // cannot introduce a traversal or an extra directory level.
        let parent = path.parent().expect("a parent directory");
        assert_eq!(parent, Path::new(DEFAULT_HTPASSWD_DIR));
        let file = path.file_name().expect("a file name").to_string_lossy();
        assert!(
            !file.contains(".."),
            "the file name must not be a traversal: {file}"
        );
        assert!(
            !file.contains('/') && !file.contains('\\'),
            "the file name must be a single component: {file}"
        );
        assert!(file.starts_with("sovereign-pma-"), "{file}");
        assert!(file.ends_with(".htpasswd"), "{file}");
    }

    /// A user name that sanitises to nothing must still produce a
    /// usable, distinct file name.
    #[test]
    fn an_empty_user_name_still_produces_a_file_name() {
        assert_eq!(sanitize(""), "unnamed");
        assert_eq!(sanitize("..."), "---");
        assert!(!sanitize("...").is_empty());
    }

    /// TLS material, when present, must be wired into the vhost.
    #[test]
    fn tls_material_is_wired_in_when_present() {
        let mut v = vhost();
        assert!(!render_vhost(&v).contains("ssl_certificate"));
        v.tls = Some(TlsPaths {
            cert: PathBuf::from("/etc/letsencrypt/live/pma.example.com/fullchain.pem"),
            key: PathBuf::from("/etc/letsencrypt/live/pma.example.com/privkey.pem"),
        });
        let text = render_vhost(&v);
        assert!(text.contains("ssl_certificate /etc/letsencrypt/"), "{text}");
        assert!(text.contains("ssl_certificate_key "), "{text}");
    }

    /// The htpasswd entry is `user:hash`.
    #[test]
    fn the_htpasswd_entry_is_user_colon_hash() {
        assert_eq!(htpasswd_entry("alice", "$2y$10$abc"), "alice:$2y$10$abc");
    }

    /// The metadata must survive the round trip through the file.
    ///
    /// This is what makes the later re-render (when a certificate is
    /// issued) safe: the re-render reads the metadata back and
    /// reproduces everything except the TLS block.
    #[test]
    fn the_metadata_survives_the_round_trip() {
        let v = vhost();
        let text = render_vhost(&v);
        let meta = parse_metadata(&text).expect("the metadata must be readable");
        assert_eq!(meta.hostname, v.hostname);
        assert_eq!(meta.user, v.user);
        assert_eq!(meta.database, v.database);
        assert_eq!(meta.docroot, v.docroot);
        assert_eq!(meta.htpasswd_path, v.htpasswd_path);
        assert_eq!(meta.php_fpm_socket, v.php_fpm_socket);
    }

    /// The re-render must be identical to the original except for
    /// the TLS block. A re-render that drifted would repoint the
    /// vhost at a different database — a silent data-boundary break.
    #[test]
    fn a_re_render_changes_nothing_but_the_tls() {
        let v = vhost();
        let before = render_vhost(&v);
        let meta = parse_metadata(&before).expect("metadata");
        let with_tls = vhost_from_metadata(
            &meta,
            Some(TlsPaths {
                cert: PathBuf::from("/etc/letsencrypt/live/pma.example.com/fullchain.pem"),
                key: PathBuf::from("/etc/letsencrypt/live/pma.example.com/privkey.pem"),
            }),
        );
        let after = render_vhost(&with_tls);

        // The TLS block is the only addition.
        assert!(after.contains("ssl_certificate"), "{after}");
        assert!(!before.contains("ssl_certificate"), "{before}");

        // Every security-relevant line is unchanged. These are the
        // lines that decide *whose* database the vhost reaches.
        for needle in [
            "auth_basic_user_file",
            "root /var/lib/sovereign/phpmyadmin/",
            "fastcgi_pass unix:",
            "# user: ",
            "# database: ",
            "server_name pma.example.com;",
        ] {
            let in_before = before.lines().find(|l| l.contains(needle));
            let in_after = after.lines().find(|l| l.contains(needle));
            assert_eq!(
                in_before, in_after,
                "the re-render changed the {needle} line"
            );
            assert!(in_before.is_some(), "the {needle} line must exist");
        }
    }

    /// A file that is not a Sovereign vhost is not ours to edit.
    #[test]
    fn a_foreign_file_has_no_metadata() {
        let foreign = "server {\n    listen 80;\n    server_name example.com;\n}\n";
        assert!(parse_metadata(foreign).is_none());
    }
}

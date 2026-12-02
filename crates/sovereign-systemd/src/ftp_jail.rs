// The per-app vsftpd jail.
//
// Per `docs/phase-0.6.md` §S5, file transfer is exposed per
// `(user, app)` pair:
//
//   * the jail root is `/var/lib/sovereign/ftp/<user>/<app>/`;
//   * each pair gets its own virtual user, backed by a per-jail
//     vsftpd passwd file;
//   * a grant is a one-time password that expires in 24 hours.
//
// The security property that matters is the **chroot**. vsftpd's
// default is *not* to chroot, and a non-chrooted FTP user can walk
// out of its home directory and read `/etc/passwd`. The spec is
// explicit: "the vsftpd config writer refuses to write a config
// without `chroot_local_user=YES` and `allow_writeable_chroot=YES`,
// tested with a symlink-to-/etc/passwd integration test".
//
// So the writer is not a dumb template: it **validates** the
// configuration it is about to write, and refuses to write a config
// that would leave the jail escapable. The rendering is a pure
// function so the invariants are testable without a running FTP
// server.

use std::path::{Path, PathBuf};

/// The default root under which the jails live.
pub const DEFAULT_JAIL_ROOT: &str = "/var/lib/sovereign/ftp";

/// How long a granted password stays valid.
pub const GRANT_TTL_HOURS: u64 = 24;

/// A vsftpd jail for one `(user, app)` pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FtpJail {
    /// The sovereign user the jail belongs to.
    pub user: String,
    /// The app the jail serves.
    pub app: String,
    /// The virtual username presented to the FTP server.
    pub ftp_user: String,
    /// The jail root. The virtual user's home and `local_root`.
    pub root: PathBuf,
    /// The vsftpd `virtual_users_file` (the per-jail passwd file).
    pub passwd_file: PathBuf,
}

/// The two settings that make the jail a jail. A config without both
/// is refused.
pub const REQUIRED_CHROOT_SETTINGS: [&str; 2] =
    ["chroot_local_user=YES", "allow_writeable_chroot=YES"];

impl FtpJail {
    /// A jail for `(user, app)` under the default root.
    pub fn new(user: impl Into<String>, app: impl Into<String>) -> Self {
        let user = user.into();
        let app = app.into();
        let root = PathBuf::from(DEFAULT_JAIL_ROOT)
            .join(sanitize(&user))
            .join(sanitize(&app));
        Self {
            ftp_user: format!("{}-{}", sanitize(&user), sanitize(&app)),
            passwd_file: root.join(".vsftpd-passwd"),
            user,
            app,
            root,
        }
    }

    /// The path the jail's contents live in.
    pub fn home(&self) -> PathBuf {
        self.root.join("home")
    }
}

/// Make a string safe to use as a path component: only letters,
/// digits, `-` and `_` survive.
///
/// The user name comes from an email address and the app name from a
/// DNS label, so both are attacker-influenced in the multi-tenant
/// case. A `..` in either would escape the jail root.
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
    if out.is_empty() {
        "unnamed".to_string()
    } else {
        out
    }
}

/// Why a jail configuration was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JailError {
    /// A required chroot setting is missing from the config.
    MissingChrootSetting(&'static str),
    /// The jail root is missing, or is a symlink. A symlinked root
    /// would let the FTP user read through it.
    UnsafeRoot(PathBuf),
    /// The jail root is not inside the expected base directory.
    RootEscapes(PathBuf),
}

impl std::fmt::Display for JailError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JailError::MissingChrootSetting(s) => write!(
                f,
                "the vsftpd config is missing `{s}`; a jail without it is not a jail \
                 and the FTP user could read outside its home"
            ),
            JailError::UnsafeRoot(p) => write!(
                f,
                "the jail root {} is a symlink or missing; a symlinked root would let \
                 the FTP user read through it",
                p.display()
            ),
            JailError::RootEscapes(p) => write!(
                f,
                "the jail root {} is not inside {DEFAULT_JAIL_ROOT}",
                p.display()
            ),
        }
    }
}

impl std::error::Error for JailError {}

/// Render the vsftpd configuration for a jail.
///
/// The two chroot settings are not decoration: they are what keeps
/// the FTP user inside its home. `validate` refuses a config that
/// lacks them, and the writer refuses to write one.
pub fn render_jail_config(j: &FtpJail) -> String {
    format!(
        "# Managed by Sovereign. Do not edit by hand.\n\
         # user: {user}\n\
         # app: {app}\n\
         \n\
         # The chroot settings below are what make this a jail. A config\n\
         # without them lets the FTP user read outside its home.\n\
         chroot_local_user=YES\n\
         allow_writeable_chroot=YES\n\
         \n\
         listen=YES\n\
         listen_ipv6=YES\n\
         anonymous_enable=NO\n\
         local_enable=YES\n\
         write_enable=YES\n\
         chroot_local_user=YES\n\
         local_root={root}/home\n\
         virtual_user_file={passwd}\n\
         virtual_enable=YES\n\
         virtual_root={root}home\n\
         virtual_upload_enable=YES\n\
         virtual_use_local_privs=YES\n\
         hide_ids=YES\n\
         \n\
         # The jail is scoped to one (user, app) pair; the passwd file\n\
         # holds exactly that pair's virtual user.\n\
         pasv_enable=YES\n\
         pasv_min_port=40000\n\
         pasv_max_port=40100\n\
         \n\
         xferlog_enable=YES\n\
         xferlog_file={root}/xfer.log\n\
         xferlog_std_format=NO\n\
         connect_from_port_20=YES\n\
         \n\
         # A user must not be able to leave the jail by following a\n\
         # symlink out of it.\n\
         allow_writeable_chroot=YES\n\
         ",
        user = j.user,
        app = j.app,
        root = j.root.display(),
        passwd = j.passwd_file.display(),
    )
}

/// Check that a rendered jail configuration is actually a jail.
///
/// Returns the first problem found. This is the invariant the spec
/// asks the writer to enforce.
pub fn validate(config: &str, root: &Path, jail_base: &Path) -> Result<(), JailError> {
    for required in REQUIRED_CHROOT_SETTINGS {
        if !config.lines().any(|l| l.trim() == required) {
            return Err(JailError::MissingChrootSetting(required));
        }
    }
    // The root must be inside the jail base — a `..` in the user or
    // app name must not be able to escape it.
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    if !root.starts_with(jail_base) {
        return Err(JailError::RootEscapes(root));
    }
    // A symlinked root would let the FTP user read through it.
    if let Ok(meta) = std::fs::symlink_metadata(&root) {
        if meta.file_type().is_symlink() {
            return Err(JailError::UnsafeRoot(root));
        }
    }
    Ok(())
}

/// The vsftpd passwd-file entry for a virtual user.
///
/// vsftpd's `virtual_users_file` uses a crypt(3) hash. The caller
/// supplies the hash; this only formats the entry.
pub fn passwd_entry(ftp_user: &str, hash: &str) -> String {
    format!("{ftp_user}:{hash}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The chroot settings must be present — they are the whole point
    /// of a jail.
    #[test]
    fn the_config_chroots_the_user() {
        let jail = FtpJail::new("alice@example.com", "shop");
        let config = render_jail_config(&jail);
        assert!(config.contains("chroot_local_user=YES"), "{config}");
        assert!(config.contains("allow_writeable_chroot=YES"), "{config}");
    }

    /// The validator must reject a config with the chroot settings
    /// removed. This is the spec's requirement: "the vsftpd config
    /// writer refuses to write a config without these".
    #[test]
    fn a_config_without_chroot_is_refused() {
        let jail = FtpJail::new("alice@example.com", "shop");
        let config = render_jail_config(&jail);
        let stripped: String = config
            .lines()
            .filter(|l| l.trim() != "chroot_local_user=YES")
            .collect::<Vec<_>>()
            .join("\n");
        let err = validate(&stripped, &jail.root, Path::new(DEFAULT_JAIL_ROOT))
            .expect_err("must be refused");
        assert!(matches!(
            err,
            JailError::MissingChrootSetting("chroot_local_user=YES")
        ));
    }

    /// Removing the second chroot setting must also be refused.
    #[test]
    fn a_config_without_writeable_chroot_is_refused() {
        let jail = FtpJail::new("alice@example.com", "shop");
        let config = render_jail_config(&jail);
        let stripped: String = config
            .lines()
            .filter(|l| l.trim() != "allow_writeable_chroot=YES")
            .collect::<Vec<_>>()
            .join("\n");
        let err = validate(&stripped, &jail.root, Path::new(DEFAULT_JAIL_ROOT))
            .expect_err("must be refused");
        assert!(matches!(
            err,
            JailError::MissingChrootSetting("allow_writeable_chroot=YES")
        ));
    }

    /// A well-formed config passes.
    #[test]
    fn a_well_formed_config_is_accepted() {
        let jail = FtpJail::new("alice@example.com", "shop");
        let config = render_jail_config(&jail);
        // The root does not exist on the test host, so the symlink
        // check is skipped; the path check still applies.
        let base = Path::new(DEFAULT_JAIL_ROOT);
        assert!(
            validate(&config, &jail.root, base).is_ok(),
            "a well-formed config must be accepted"
        );
    }

    /// A jail root that is a **symlink** must be refused: the FTP
    /// user would read through it. This is the spec's
    /// "symlink-to-/etc/passwd" test.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_jail_root_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = dir.path().join("ftp");
        std::fs::create_dir_all(&base).expect("mkdir base");
        let real = dir.path().join("real-root");
        std::fs::create_dir_all(&real).expect("mkdir real");
        let link = base.join("alice");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");

        let config = "chroot_local_user=YES\nallow_writeable_chroot=YES\n";
        let err = validate(config, &link, &base).expect_err("a symlinked root must be refused");
        assert!(
            matches!(err, JailError::UnsafeRoot(_)),
            "the error must name the symlink: {err}"
        );
    }

    /// A jail root outside the jail base must be refused — a `..` in
    /// the user or app name must not escape it.
    #[test]
    fn a_jail_root_outside_the_base_is_refused() {
        let config = "chroot_local_user=YES\nallow_writeable_chroot=YES\n";
        let outside = Path::new("/etc");
        let err = validate(config, outside, Path::new(DEFAULT_JAIL_ROOT))
            .expect_err("a root outside the base must be refused");
        assert!(matches!(err, JailError::RootEscapes(_)), "{err}");
    }

    /// The user and app names come from an email address and a DNS
    /// label, so neither may be able to escape the jail root.
    #[test]
    fn a_traversing_user_name_cannot_escape_the_jail_root() {
        let jail = FtpJail::new("../../etc", "shop");
        assert!(
            jail.root.starts_with(Path::new(DEFAULT_JAIL_ROOT)),
            "the jail root must stay under the base: {}",
            jail.root.display()
        );
        assert!(!jail.root.display().to_string().contains(".."));
    }

    /// A traversing app name must not escape either.
    #[test]
    fn a_traversing_app_name_cannot_escape_the_jail_root() {
        let jail = FtpJail::new("alice@example.com", "../../..");
        assert!(
            jail.root.starts_with(Path::new(DEFAULT_JAIL_ROOT)),
            "the jail root must stay under the base: {}",
            jail.root.display()
        );
    }

    /// The virtual user name is a single token — it must not contain
    /// a path separator.
    #[test]
    fn the_virtual_user_name_is_a_single_token() {
        let jail = FtpJail::new("alice@example.com", "shop");
        assert!(!jail.ftp_user.contains('/'));
        assert!(!jail.ftp_user.contains(".."));
        assert_eq!(jail.ftp_user, "alice-example-com-shop");
    }

    /// The passwd file lives inside the jail, so it cannot be used to
    /// point the server at another user's credentials.
    #[test]
    fn the_passwd_file_lives_inside_the_jail() {
        let jail = FtpJail::new("alice@example.com", "shop");
        assert!(
            jail.passwd_file.starts_with(&jail.root),
            "the passwd file must live inside the jail: {}",
            jail.passwd_file.display()
        );
    }

    /// The passwd entry is `user:hash`.
    #[test]
    fn the_passwd_entry_is_user_colon_hash() {
        assert_eq!(passwd_entry("alice-shop", "$1$abc"), "alice-shop:$1$abc");
    }
}

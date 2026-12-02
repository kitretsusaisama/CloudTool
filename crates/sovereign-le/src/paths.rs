// Rendering paths the way nginx expects them.
//
// The config files are written on a Linux host, but they may be
// *rendered* on a developer machine running another platform — and
// `PathBuf`'s `Display` uses the host separator, so a Windows dev
// build would emit `C:\...\privkey.pem` into an nginx config. nginx
// wants `/`.
//
// Every path this crate writes into a config file goes through
// `posix`.

use std::path::{Component, Path};

/// Render a path with forward slashes, always.
///
/// A rooted path keeps its leading `/`; a relative path stays
/// relative. `..` components are preserved, because silently dropping
/// them would change what the path means.
pub fn posix(path: &Path) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A Linux path must render with forward slashes whatever the
    /// host platform is.
    #[test]
    fn a_linux_path_renders_with_forward_slashes() {
        let p = PathBuf::from("/etc/letsencrypt/live/example.com/privkey.pem");
        let rendered = posix(&p);
        assert_eq!(rendered, "/etc/letsencrypt/live/example.com/privkey.pem");
        assert!(!rendered.contains('\\'), "{rendered}");
    }

    /// A relative path stays relative.
    #[test]
    fn a_relative_path_stays_relative() {
        assert_eq!(posix(Path::new("live/example.com")), "live/example.com");
    }

    /// `..` must not be swallowed — dropping it would change what the
    /// path means.
    #[test]
    fn parent_components_are_preserved() {
        assert_eq!(posix(Path::new("/a/../b")), "/a/../b");
    }
}

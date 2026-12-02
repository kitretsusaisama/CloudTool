//! The first-run cheat sheet. On `sovereign init`, write
//! `~/.config/sovereign/cheatsheet.md` with the 12 most
//! common tasks. Refreshed on every version bump.

use std::path::PathBuf;

use tracing::instrument;

const CHEATSHEET: &str = "# Sovereign cheat sheet\n\
\n\
The 12 most common tasks, in order. See `sovereign --help`\n\
for the full list. Long-form docs at\n\
<https://sovereignruntime.dev/docs/>.\n\
\n\
## First-time setup\n\
\n\
1. `sovereign init`           detect framework, write app.yaml, register the app\n\
2. `sovereign login`          generate / unlock the master key\n\
3. `sovereign deploy`         build, ship, get a live URL\n\
\n\
## Day-to-day\n\
\n\
4. `sovereign status`         fleet overview\n\
5. `sovereign logs X --follow`   tail logs\n\
6. `sovereign rollback --app X --list` see deploys\n\
7. `sovereign rollback --app X`        roll back to the previous version\n\
8. `sovereign secret set KEY --app X`  set a secret (value from stdin)\n\
\n\
## Operations\n\
\n\
9. `sovereign backup create --app X`   snapshot the database\n\
10. `sovereign backup prune --keep-last 7`  prune old backups\n\
11. `sovereign update check`            check for a newer version\n\
12. `sovereign doctor`                  diagnose the host\n\
\n\
## V1.0 multi-server (opt-in)\n\
\n\
- `sovereign server add bare:root@1.2.3.4`         add a worker box\n\
- `sovereign cloud create hetzner --region fsn1 --size cx22 --label agent-1`\n\
- `sovereign optimize --app X`                      show the right-sized resources\n\
- `sovereign ui`                                    open the localhost web UI\n\
- `sovereign tui`                                   launch the dashboard\n\
";

/// The path to the cheat sheet. Respects XDG_CONFIG_HOME.
pub fn cheatsheet_path() -> PathBuf {
    let base = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|h| PathBuf::from(h).join(".config"))
        })
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("sovereign").join("cheatsheet.md")
}

/// Write the cheat sheet to the conventional location. Returns
/// the path.
#[instrument]
pub fn write_cheatsheet() -> std::io::Result<PathBuf> {
    let path = cheatsheet_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, CHEATSHEET)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cheatsheet_has_12_items() {
        let s = CHEATSHEET;
        let count = s
            .lines()
            .filter(|l| l.starts_with(|c: char| c.is_ascii_digit()))
            .count();
        assert!(
            count >= 12,
            "cheatsheet has {} numeric items, want >= 12",
            count
        );
    }

    #[test]
    fn cheatsheet_mentions_ui_tui() {
        let s = CHEATSHEET;
        assert!(s.contains("sovereign ui"));
        assert!(s.contains("sovereign tui"));
    }

    #[test]
    fn write_creates_file() {
        // Hold the shared env lock: this test mutates
        // XDG_CONFIG_HOME, which other tests read.
        let _guard = crate::test_support::env_lock_sync();
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        let p = write_cheatsheet().unwrap();
        assert!(p.exists());
        let content = std::fs::read_to_string(&p).unwrap();
        assert!(content.contains("Sovereign cheat sheet"));
    }
}

use std::fs::{self, OpenOptions};
#[cfg(not(unix))]
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

use sovereign_core::error::AppError;

/// Maximum number of filesystem entries copied into one build context.
pub const MAX_CONTEXT_ENTRIES: u64 = 200_000;
/// Maximum aggregate regular-file bytes copied into one build context (4 GiB).
pub const MAX_CONTEXT_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Maximum directory nesting supported by the context copier.
pub const MAX_CONTEXT_DEPTH: usize = 128;

/// RAII Ephemeral Build Workspace.
///
/// The workspace directory is private to the Sovereign process (0700 on
/// Unix), bounded by entry and byte limits, and removed on drop. Context
/// copying never follows symlinks: relative symlinks that remain lexically
/// inside the context are preserved as symlinks, while absolute or escaping
/// symlinks and special files are rejected.
pub struct EphemeralWorkspace {
    path: PathBuf,
}

impl EphemeralWorkspace {
    pub fn create() -> Result<Self, AppError> {
        let temp_dir = std::env::temp_dir().join(format!(
            "sovereign-build-{}",
            uuid::Uuid::new_v4()
        ));

        // Create exclusively rather than create_dir_all: the unique path must
        // not already exist or be a symlink prepared by another local user.
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = fs::DirBuilder::new();
            builder.mode(0o700);
            builder
                .create(&temp_dir)
                .map_err(|e| AppError::Storage(format!("create private build workspace: {e}")))?;
        }
        #[cfg(not(unix))]
        fs::create_dir(&temp_dir)
            .map_err(|e| AppError::Storage(format!("create private build workspace: {e}")))?;

        Ok(Self { path: temp_dir })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn copy_context_from(&self, source: &Path, subpath: Option<&str>) -> Result<PathBuf, AppError> {
        let actual_source = match subpath {
            Some(sub) => source.join(sub),
            None => source.to_path_buf(),
        };

        let root_meta = fs::symlink_metadata(&actual_source).map_err(|e| {
            AppError::validation(format!(
                "build source context is unavailable: {} ({e})",
                actual_source.display()
            ))
        })?;
        if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
            return Err(AppError::validation(
                "build source context must be a real directory, not a symlink or file",
            ));
        }

        let target_context = self.path.join("context");
        fs::create_dir(&target_context)
            .map_err(|e| AppError::Storage(format!("create build context directory: {e}")))?;

        let mut budget = CopyBudget::default();
        copy_dir_recursive(
            &actual_source,
            &target_context,
            Path::new(""),
            0,
            &mut budget,
        )?;
        Ok(target_context)
    }
}

impl Drop for EphemeralWorkspace {
    fn drop(&mut self) {
        if self.path.exists() {
            if let Err(error) = fs::remove_dir_all(&self.path) {
                tracing::warn!(path = %self.path.display(), error = %error, "failed to clean ephemeral build workspace");
            }
        }
    }
}

#[derive(Debug, Default)]
struct CopyBudget {
    entries: u64,
    bytes: u64,
}

fn copy_dir_recursive(
    src: &Path,
    dst: &Path,
    relative_dir: &Path,
    depth: usize,
    budget: &mut CopyBudget,
) -> Result<(), AppError> {
    if depth > MAX_CONTEXT_DEPTH {
        return Err(AppError::validation(format!(
            "build context exceeds maximum directory depth ({MAX_CONTEXT_DEPTH})"
        )));
    }

    let src_meta = fs::symlink_metadata(src)
        .map_err(|e| AppError::Storage(format!("inspect build context directory: {e}")))?;
    if src_meta.file_type().is_symlink() || !src_meta.is_dir() {
        return Err(AppError::validation(format!(
            "build context directory changed type or is a symlink: {}",
            src.display()
        )));
    }

    let entries = fs::read_dir(src)
        .map_err(|e| AppError::Storage(format!("read build context directory: {e}")))?;

    for entry in entries {
        let entry = entry.map_err(|e| AppError::Storage(format!("read build context entry: {e}")))?;
        budget.entries = budget.entries.saturating_add(1);
        if budget.entries > MAX_CONTEXT_ENTRIES {
            return Err(AppError::validation(format!(
                "build context exceeds maximum entry count ({MAX_CONTEXT_ENTRIES})"
            )));
        }

        let src_path = entry.path();
        let file_name = entry.file_name();
        let dst_path = dst.join(&file_name);
        let relative_path = relative_dir.join(&file_name);
        let metadata = fs::symlink_metadata(&src_path)
            .map_err(|e| AppError::Storage(format!("inspect build context entry: {e}")))?;
        let file_type = metadata.file_type();

        if file_type.is_symlink() {
            let target = fs::read_link(&src_path)
                .map_err(|e| AppError::Storage(format!("read build context symlink: {e}")))?;
            if !symlink_target_stays_in_context(&relative_path, &target) {
                return Err(AppError::validation(format!(
                    "build context symlink escapes the context root: {} -> {}",
                    relative_path.display(),
                    target.display()
                )));
            }
            create_preserved_symlink(&src_path, &dst_path, &target)?;
        } else if file_type.is_dir() {
            fs::create_dir(&dst_path)
                .map_err(|e| AppError::Storage(format!("create build context directory: {e}")))?;
            copy_dir_recursive(
                &src_path,
                &dst_path,
                &relative_path,
                depth + 1,
                budget,
            )?;
            set_safe_permissions(&dst_path, &metadata)?;
        } else if file_type.is_file() {
            let file_size = metadata.len();
            let next_bytes = budget.bytes.checked_add(file_size).ok_or_else(|| {
                AppError::validation("build context byte count overflow")
            })?;
            if next_bytes > MAX_CONTEXT_BYTES {
                return Err(AppError::validation(format!(
                    "build context exceeds maximum size ({} bytes)",
                    MAX_CONTEXT_BYTES
                )));
            }
            copy_regular_file(
                &src_path,
                &dst_path,
                &metadata,
                MAX_CONTEXT_BYTES.saturating_sub(budget.bytes),
            )?;
            budget.bytes = next_bytes;
        } else {
            return Err(AppError::validation(format!(
                "build context contains an unsupported special file: {}",
                relative_path.display()
            )));
        }
    }

    Ok(())
}

/// Check a symlink target lexically without following it. The resolved path
/// must remain below the context root. This deliberately rejects absolute
/// links and any `..` traversal that escapes the root.
fn symlink_target_stays_in_context(link_path: &Path, target: &Path) -> bool {
    if target.is_absolute() {
        return false;
    }

    let mut depth = link_path
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .components()
        .filter(|part| matches!(part, Component::Normal(_)))
        .count();

    for component in target.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(_) => depth += 1,
            Component::ParentDir => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
            }
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}

fn create_preserved_symlink(src: &Path, dst: &Path, target: &Path) -> Result<(), AppError> {
    #[cfg(unix)]
    {
        let _ = src;
        std::os::unix::fs::symlink(target, dst)
            .map_err(|e| AppError::Storage(format!("preserve build context symlink: {e}")))
    }
    #[cfg(windows)]
    {
        let resolved_target = src.parent().unwrap_or_else(|| Path::new(".")).join(target);
        let is_directory = fs::metadata(resolved_target).is_ok_and(|meta| meta.is_dir());
        if is_directory {
            std::os::windows::fs::symlink_dir(target, dst)
        } else {
            std::os::windows::fs::symlink_file(target, dst)
        }
        .map_err(|e| AppError::Storage(format!("preserve build context symlink: {e}")))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (src, dst, target);
        Err(AppError::unsupported(
            "symbolic links in build contexts are unsupported on this platform",
        ))
    }
}

fn copy_regular_file(
    src: &Path,
    dst: &Path,
    inspected: &fs::Metadata,
    remaining_bytes: u64,
) -> Result<(), AppError> {
    #[cfg(unix)]
    let mut input = {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let mut options = OpenOptions::new();
        options.read(true).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        let file = options
            .open(src)
            .map_err(|e| AppError::Storage(format!("open build context file without following symlinks: {e}")))?;
        let actual = file
            .metadata()
            .map_err(|e| AppError::Storage(format!("inspect opened build context file: {e}")))?;
        if !actual.is_file() || actual.nlink() > 1 {
            return Err(AppError::validation(format!(
                "build context file is not a regular single-link file: {}",
                src.display()
            )));
        }
        if actual.len() != inspected.len()
            || actual.dev() != inspected.dev()
            || actual.ino() != inspected.ino()
        {
            return Err(AppError::validation(format!(
                "build context file changed while being inspected: {}",
                src.display()
            )));
        }
        file
    };

    #[cfg(not(unix))]
    let mut input = {
        let file = File::open(src)
            .map_err(|e| AppError::Storage(format!("open build context file: {e}")))?;
        let actual = file
            .metadata()
            .map_err(|e| AppError::Storage(format!("inspect opened build context file: {e}")))?;
        if !actual.is_file() || actual.len() != inspected.len() {
            return Err(AppError::validation(format!(
                "build context file changed while being inspected: {}",
                src.display()
            )));
        }
        file
    };

    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)
        .map_err(|e| AppError::Storage(format!("create staged build context file: {e}")))?;
    // A concurrent writer must not be able to grow a file past the context
    // budget after metadata inspection. Copy at most remaining+1 bytes so an
    // overrun is detected without unbounded disk consumption.
    let mut bounded_input = input.take(remaining_bytes.saturating_add(1));
    let copied = io::copy(&mut bounded_input, &mut output)
        .map_err(|e| AppError::Storage(format!("copy build context file: {e}")))?;
    if copied > remaining_bytes {
        let _ = fs::remove_file(dst);
        return Err(AppError::validation(format!(
            "build context exceeds maximum size ({} bytes)",
            MAX_CONTEXT_BYTES
        )));
    }
    if copied != inspected.len() {
        let _ = fs::remove_file(dst);
        return Err(AppError::validation(format!(
            "build context file changed size while being copied: {}",
            src.display()
        )));
    }
    output
        .flush()
        .map_err(|e| AppError::Storage(format!("flush staged build context file: {e}")))?;
    drop(output);
    set_safe_permissions(dst, inspected)?;
    Ok(())
}

fn set_safe_permissions(path: &Path, metadata: &fs::Metadata) -> Result<(), AppError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // Preserve normal rwx bits needed by builds, but never propagate
        // setuid/setgid/sticky bits from an untrusted source tree.
        let mode = metadata.mode() & 0o777;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
            .map_err(|e| AppError::Storage(format!("set safe build context permissions: {e}")))?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, metadata);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!("sovereign-build-test-{label}-{}", uuid::Uuid::new_v4()))
    }

    #[test]
    fn copies_regular_files_and_preserves_internal_relative_symlinks() {
        let source = temp_path("source");
        let workspace = EphemeralWorkspace::create().unwrap();
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(source.join("assets")).unwrap();
        fs::write(source.join("assets/app.txt"), "hello").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("assets/app.txt", source.join("app-link")).unwrap();

        let copied = workspace.copy_context_from(&source, None).unwrap();
        assert_eq!(fs::read_to_string(copied.join("assets/app.txt")).unwrap(), "hello");
        #[cfg(unix)]
        assert_eq!(fs::read_link(copied.join("app-link")).unwrap(), PathBuf::from("assets/app.txt"));

        fs::remove_dir_all(source).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rejects_absolute_and_escaping_symlinks_without_reading_the_target() {
        let source = temp_path("symlink-source");
        let outside = temp_path("outside");
        let workspace = EphemeralWorkspace::create().unwrap();
        fs::create_dir_all(&source).unwrap();
        fs::write(&outside, "do not copy").unwrap();
        std::os::unix::fs::symlink(&outside, source.join("escape")).unwrap();

        let error = workspace.copy_context_from(&source, None).unwrap_err();
        assert!(error.to_string().contains("symlink escapes"));
        assert!(!workspace.path().join("context/escape").exists());

        fs::remove_dir_all(source).unwrap();
        fs::remove_file(outside).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rejects_hard_linked_files() {
        use std::fs::hard_link;
        let source = temp_path("hardlink-source");
        let outside = temp_path("hardlink-outside");
        let workspace = EphemeralWorkspace::create().unwrap();
        fs::create_dir_all(&source).unwrap();
        fs::write(&outside, "sensitive").unwrap();
        hard_link(&outside, source.join("linked")).unwrap();

        assert!(workspace.copy_context_from(&source, None).is_err());

        fs::remove_dir_all(source).unwrap();
        fs::remove_file(outside).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rejects_source_root_symlink() {
        let source = temp_path("root-link-source");
        let real = temp_path("root-link-real");
        let workspace = EphemeralWorkspace::create().unwrap();
        fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &source).unwrap();

        assert!(workspace.copy_context_from(&source, None).is_err());

        fs::remove_file(source).unwrap();
        fs::remove_dir_all(real).unwrap();
    }
}

//! Descriptor-relative path resolution confined to an extracted image root.
//!
//! The lookup algorithm follows image symlinks as the container would see
//! them, but an absolute symlink and `..` are always resolved relative to the
//! image root. This module is adapted from Kiri's `kiri-init` in-root path
//! resolver; the upstream Apache-2.0 attribution and NOTICE are retained in
//! `third_party/kiri/`.

use std::collections::VecDeque;
use std::ffi::{CString, OsStr, OsString};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path};

const MAX_SYMLINKS: usize = 40;

#[derive(Clone, Copy)]
pub(crate) enum LastComponent {
    MustExist,
    Directory,
    File,
}

#[derive(Debug)]
pub(crate) struct Found {
    pub fd: OwnedFd,
}

pub(crate) fn open_root(path: &Path) -> io::Result<OwnedFd> {
    if !path.is_absolute() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "rootfs path must be absolute"));
    }

    // Resolve each component relative to the already-open parent directory.
    // A prior canonicalize()+open(path) sequence has a time-of-check/time-of-use
    // window: an attacker able to replace an ancestor between those calls can
    // redirect the final open through a symlink. Descriptor-relative traversal
    // pins every ancestor and rejects symlinks at every component.
    // SAFETY: the root path is a static NUL-terminated literal.
    let root = unsafe {
        libc::open(
            c"/".as_ptr(),
            libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if root < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: open returned a new descriptor owned by this function.
    let mut current = unsafe { OwnedFd::from_raw_fd(root) };
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => {
                let name = cstring(name)?;
                // SAFETY: current is a pinned directory and name contains no NUL.
                let next = unsafe {
                    libc::openat(
                        current.as_raw_fd(),
                        name.as_ptr(),
                        libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                    )
                };
                if next < 0 {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: openat returned a new descriptor owned by this scope.
                current = unsafe { OwnedFd::from_raw_fd(next) };
            }
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "rootfs path must be normalized and cannot contain dot, parent or prefix components",
                ));
            }
        }
    }
    Ok(current)
}

pub(crate) fn open(root: BorrowedFd<'_>, path: &Path, last: LastComponent) -> io::Result<Found> {
    let mut todo = components(path.as_os_str());
    let mut directories = vec![root.try_clone_to_owned()?];
    let mut symlinks = 0usize;
    while let Some(component) = todo.pop_front() {
        if component == ".." {
            if directories.len() > 1 { directories.pop(); }
            continue;
        }
        let final_component = todo.is_empty();
        let parent = directories.last().expect("the root descriptor is retained").as_fd();
        let fd = match open_nofollow(parent, &component) {
            Ok(fd) => fd,
            Err(error) if error.raw_os_error() == Some(libc::ENOENT) => {
                // Existing-only resolution must never create a missing ancestor.
                // Creation helpers pass Directory/File explicitly; whiteout and
                // validation paths use MustExist and remain side-effect free.
                let kind = if matches!(last, LastComponent::MustExist) {
                    LastComponent::MustExist
                } else if final_component {
                    last
                } else {
                    LastComponent::Directory
                };
                make_component(parent, &component, kind)?;
                open_nofollow(parent, &component)?
            }
            Err(error) => return Err(error),
        };
        let metadata = fstat(fd.as_fd())?;
        let entry_type = metadata.st_mode & libc::S_IFMT;
        match entry_type {
            libc::S_IFLNK => {
                symlinks += 1;
                if symlinks > MAX_SYMLINKS {
                    return Err(io::Error::from_raw_os_error(libc::ELOOP));
                }
                let target = readlink(fd.as_fd())?;
                if target.as_bytes().first() == Some(&b'/') { directories.truncate(1); }
                for component in components(&target).into_iter().rev() { todo.push_front(component); }
            }
            libc::S_IFDIR if !final_component => directories.push(fd),
            _ if final_component => {
                match last {
                    LastComponent::Directory if entry_type != libc::S_IFDIR => return Err(io::Error::from_raw_os_error(libc::ENOTDIR)),
                    LastComponent::File if entry_type == libc::S_IFDIR => return Err(io::Error::from_raw_os_error(libc::EISDIR)),
                    _ => return Ok(Found { fd }),
                }
            }
            _ => return Err(io::Error::from_raw_os_error(libc::ENOTDIR)),
        }
    }
    Ok(Found { fd: directories.pop().expect("root descriptor remains") })
}

pub(crate) fn open_parent(root: BorrowedFd<'_>, path: &Path) -> io::Result<(OwnedFd, CString)> {
    let name = path.file_name().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no final component"))?;
    let parent_path = path.parent().unwrap_or_else(|| Path::new(""));
    let parent = open(root, parent_path, LastComponent::Directory)?;
    Ok((parent.fd, cstring(name)?))
}

pub(crate) fn open_parent_existing(root: BorrowedFd<'_>, path: &Path) -> io::Result<(OwnedFd, CString)> {
    let name = path.file_name().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no final component"))?;
    let parent_path = path.parent().unwrap_or_else(|| Path::new(""));
    let parent = open(root, parent_path, LastComponent::MustExist)?;
    if fstat(parent.fd.as_fd())?.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
    }
    Ok((parent.fd, cstring(name)?))
}

fn components(path: &OsStr) -> VecDeque<OsString> {
    Path::new(path).components().filter_map(|component| match component {
        Component::Normal(name) => Some(name.to_os_string()),
        Component::ParentDir => Some(OsString::from("..")),
        Component::RootDir | Component::CurDir | Component::Prefix(_) => None,
    }).collect()
}

fn cstring(value: &OsStr) -> io::Result<CString> {
    CString::new(value.as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path component contains NUL"))
}

fn open_nofollow(parent: BorrowedFd<'_>, name: &OsStr) -> io::Result<OwnedFd> {
    let name = cstring(name)?;
    // SAFETY: parent is a live directory descriptor and name is NUL-terminated.
    let raw = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if raw < 0 { return Err(io::Error::last_os_error()); }
    // SAFETY: openat returned a new descriptor owned by this function.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

fn make_component(parent: BorrowedFd<'_>, name: &OsStr, kind: LastComponent) -> io::Result<()> {
    let name = cstring(name)?;
    // SAFETY: parent is a directory descriptor and name is NUL-terminated.
    let result = unsafe {
        match kind {
            LastComponent::MustExist => return Err(io::Error::from_raw_os_error(libc::ENOENT)),
            LastComponent::Directory => libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o755),
            LastComponent::File => {
                let fd = libc::openat(parent.as_raw_fd(), name.as_ptr(), libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC, 0o644);
                if fd >= 0 { libc::close(fd); }
                fd
            }
        }
    };
    if result == 0 { return Ok(()); }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EEXIST) { Ok(()) } else { Err(error) }
}

fn fstat(fd: BorrowedFd<'_>) -> io::Result<libc::stat> {
    // SAFETY: stat is plain output data and fd is valid for the duration of fstat.
    unsafe {
        let mut status: libc::stat = std::mem::zeroed();
        if libc::fstat(fd.as_raw_fd(), &mut status) != 0 { return Err(io::Error::last_os_error()); }
        Ok(status)
    }
}

fn readlink(fd: BorrowedFd<'_>) -> io::Result<OsString> {
    let mut buffer = vec![0u8; libc::PATH_MAX as usize];
    // SAFETY: empty pathname addresses the symlink referred to by O_PATH fd.
    let length = unsafe { libc::readlinkat(fd.as_raw_fd(), c"".as_ptr(), buffer.as_mut_ptr().cast(), buffer.len()) };
    if length < 0 { return Err(io::Error::last_os_error()); }
    buffer.truncate(length as usize);
    Ok(OsString::from_vec(buffer))
}

pub(crate) fn remove_at(parent: BorrowedFd<'_>, name: &CString) -> io::Result<()> {
    // SAFETY: unlinkat only acts on the named directory entry, not the target of a symlink.
    let result = unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), 0) };
    if result == 0 { return Ok(()); }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ENOENT) { return Ok(()); }
    if !matches!(error.raw_os_error(), Some(libc::EISDIR) | Some(libc::EPERM)) { return Err(error); }
    let anchored = std::path::PathBuf::from(format!("/proc/self/fd/{}", parent.as_raw_fd())).join(std::ffi::OsStr::from_bytes(name.to_bytes()));
    match std::fs::remove_dir_all(anchored) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn absolute_symlink_and_parent_traversal_remain_inside_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let outside = temp.path().join("outside");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        symlink("/", root.join("absolute")).unwrap();
        symlink("../../outside", root.join("escape")).unwrap();
        let root_fd = open_root(&root).unwrap();
        let resolved = open(root_fd.as_fd(), Path::new("/absolute/tmp/../inside"), LastComponent::Directory).unwrap();
        let path = std::fs::read_link(format!("/proc/self/fd/{}", resolved.fd.as_raw_fd())).unwrap();
        assert!(path.starts_with(&root));
        let escaped = open(root_fd.as_fd(), Path::new("escape/child"), LastComponent::Directory).unwrap();
        let path = std::fs::read_link(format!("/proc/self/fd/{}", escaped.fd.as_raw_fd())).unwrap();
        assert!(path.starts_with(&root));
        assert!(!outside.join("child").exists());
    }

    #[test]
    fn existing_only_resolution_does_not_create_missing_ancestors() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let fd = open_root(&root).unwrap();
        let missing = Path::new("absent/child");
        assert_eq!(open(fd.as_fd(), missing, LastComponent::MustExist).unwrap_err().raw_os_error(), Some(libc::ENOENT));
        assert!(!root.join("absent").exists());
    }

    #[test]
    fn symlink_loops_fail_closed() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        symlink("/b", root.join("a")).unwrap();
        symlink("/a", root.join("b")).unwrap();
        let fd = open_root(&root).unwrap();
        assert_eq!(open(fd.as_fd(), Path::new("/a/x"), LastComponent::Directory).unwrap_err().raw_os_error(), Some(libc::ELOOP));
    }

    #[test]
    fn root_open_rejects_symlinked_ancestor_components() {
        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = temp.path().join("link");
        symlink(&real, &link).unwrap();
        assert!(open_root(&link).is_err());
        assert!(open_root(&link.join("child")).is_err());
    }
}

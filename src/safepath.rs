//! Operations relative to a chosen root, with platform-dependent guarantees.
//!
//! On the Unix targets using the descriptor-based implementation below, each operation
//! opens the root directory (following links in the chosen root path) and then walks
//! intermediate names with directory handles and without following symbolic links. The
//! root is the directory object opened for that operation, not a permanently pinned
//! pathname: a later operation may open a different object at the same path.
//!
//! Open handles pin objects, not their location. A directory can be renamed out of the
//! root during an operation, and subsequent work through its handle affects that moved
//! directory. These APIs do not prevent concurrent moves or guarantee that an affected
//! object remains beneath the root. Concurrent changes to entries can also change which
//! objects are operated on. Callers needing a stable containment boundary must prevent
//! such changes by other means.
//!
//! Hard links are not detected: writing a regular file also changes its other links,
//! including links outside the root. Mount points are traversed and recursive removal
//! can cross filesystem boundaries. Neither is a security boundary here.
//!
//! Unix writes and lock opens reject a final symbolic link and non-regular files;
//! removal instead unlinks a final symbolic link itself. Recursive removal enumerates
//! opened directories, but its final directory removal is by parent and name. An
//! identity check reduces accidental removal of a replacement directory, but cannot
//! close the race between that check and unlink. Concurrent renames must be excluded
//! if deleting an unrelated replacement is unacceptable.
//!
//! Windows and other fallback targets use path-based checks followed by separate
//! operations, not anchored handles. Concurrent replacement can escape the intended
//! root, and final-link behavior differs; do not rely on the Unix guarantees there.
//! `check_within` is only a snapshot on every platform. Port of upstream
//! `safepath.py` (f0e2395).

use std::io::Write as _;
use std::path::{Component, Path, PathBuf};

/// The path is not, without following links, a real entry under its root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutsideRoot(pub String);

impl std::fmt::Display for OutsideRoot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for OutsideRoot {}

#[derive(Debug)]
pub enum Error {
    Outside(OutsideRoot),
    Io(std::io::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Outside(e) => write!(f, "{e}"),
            Error::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<OutsideRoot> for Error {
    fn from(e: OutsideRoot) -> Self {
        Error::Outside(e)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

fn outside(message: String) -> Error {
    Error::Outside(OutsideRoot(message))
}

fn is_link(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        // FILE_ATTRIBUTE_REPARSE_POINT
        return meta.file_attributes() & 0x400 != 0;
    }
    #[cfg(not(windows))]
    false
}

/// Python `os.path.abspath`: absolute, with `.`/`..` folded lexically (no link followed).
fn abspath(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Snapshot check only: the returned path must not be used for security-sensitive
/// operations, since directory entries can change after this function returns.
///
/// *path* when it lies under *root* through real directories only (neither *root* nor any
/// folder between them is a link). The last name itself may be anything; it is not
/// followed. Raises OutsideRoot otherwise.
pub fn check_within(root: &Path, path: &Path) -> Result<PathBuf> {
    check_within_allow(root, path, false)
}

pub fn check_within_allow(root: &Path, path: &Path, allow_root: bool) -> Result<PathBuf> {
    let given = abspath(root);
    let absolute = abspath(path);
    let relative = absolute
        .strip_prefix(&given)
        .map_err(|_| outside(format!("{} is outside {}", path.display(), root.display())))?;
    let parts: Vec<_> = relative.components().collect();
    if parts.is_empty() && !allow_root {
        return Err(outside(format!("{} is the root itself", path.display())));
    }
    if parts
        .iter()
        .any(|part| matches!(part, Component::ParentDir) || part.as_os_str().is_empty())
    {
        return Err(outside(format!(
            "{} is not a plain path under {}",
            path.display(),
            root.display()
        )));
    }
    // The root is the person's choice (a folder opened through a link is fine): it is
    // resolved once, and everything below it is checked without following anything.
    let real = std::fs::canonicalize(&given).unwrap_or_else(|_| given.clone());
    if !real.is_dir() {
        return Err(outside(format!("{} is not a directory", real.display())));
    }
    let mut current = real.clone();
    for part in parts.iter().take(parts.len().saturating_sub(1)) {
        current.push(part.as_os_str());
        match std::fs::symlink_metadata(&current) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(Error::Io(e)),
            Ok(info) => {
                if is_link(&info) || !info.is_dir() {
                    return Err(outside(format!(
                        "{} is a link or not a directory",
                        current.display()
                    )));
                }
            }
        }
    }
    let mut out = real;
    for part in &parts {
        out.push(part.as_os_str());
    }
    Ok(out)
}

/// Create missing parent directories. See the module documentation for platform and concurrency limits.
pub fn make_parents(root: &Path, path: &Path) -> Result<()> {
    platform::parent(root, path, true).map(|_| ())
}

/// Write a regular file; Unix rejects a final symbolic link (see module limitations).
pub fn write_bytes(root: &Path, path: &Path, data: &[u8]) -> Result<()> {
    platform::write(root, path, data)
}

/// Remove an entry or tree; Unix unlinks final symbolic links rather than following them.
/// See the module documentation for concurrency and mount limitations.
pub fn remove(root: &Path, path: &Path) -> Result<()> {
    platform::remove(root, path, false)
}

/// Remove only an empty directory, without following links.
pub fn remove_empty_dir(root: &Path, path: &Path) -> Result<()> {
    platform::remove(root, path, true)
}

/// Open a regular lock file, creating parents as needed. Unix rejects a final symbolic link.
/// See the module documentation for platform and concurrency limits.
pub fn open_lock(root: &Path, path: &Path) -> Result<std::fs::File> {
    platform::open_lock(root, path)
}

#[cfg(all(
    unix,
    any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "openbsd",
        target_os = "netbsd"
    )
))]
mod platform {
    use super::*;
    use std::ffi::{CString, OsStr};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    fn c(name: &OsStr) -> Result<CString> {
        CString::new(name.as_bytes()).map_err(|_| outside("NUL in path".into()))
    }
    fn fd(value: libc::c_int) -> Result<OwnedFd> {
        if value < 0 {
            Err(std::io::Error::last_os_error().into())
        } else {
            Ok(unsafe { OwnedFd::from_raw_fd(value) })
        }
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const DIR_ACCESS: i32 = libc::O_PATH;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    const DIR_ACCESS: i32 = libc::O_RDONLY;

    fn open_dir(dir: &OwnedFd, name: &OsStr) -> Result<OwnedFd> {
        let name = c(name)?;
        fd(unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                DIR_ACCESS | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        })
    }
    pub(super) fn parent(
        root: &Path,
        path: &Path,
        create: bool,
    ) -> Result<(OwnedFd, std::ffi::OsString)> {
        let root = abspath(root);
        let path = abspath(path);
        let rel = path
            .strip_prefix(&root)
            .map_err(|_| outside(format!("{} is outside {}", path.display(), root.display())))?;
        let parts: Vec<_> = rel.components().collect();
        if parts.is_empty() || parts.iter().any(|p| !matches!(p, Component::Normal(_))) {
            return Err(outside(format!(
                "{} is not a plain path below the root",
                path.display()
            )));
        }
        // The chosen root may itself be a link; opening it pins the selected directory.
        let root_c = c(root.as_os_str())?;
        let mut dir = fd(unsafe {
            libc::open(
                root_c.as_ptr(),
                DIR_ACCESS | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        })?;
        for part in &parts[..parts.len() - 1] {
            let name = part.as_os_str();
            dir = match open_dir(&dir, name) {
                Ok(child) => child,
                Err(e) if create && missing(&e) => {
                    let name_c = c(name)?;
                    if unsafe { libc::mkdirat(dir.as_raw_fd(), name_c.as_ptr(), 0o777) } < 0 {
                        let error = std::io::Error::last_os_error();
                        if error.kind() != std::io::ErrorKind::AlreadyExists {
                            return Err(error.into());
                        }
                    }
                    open_dir(&dir, name)?
                }
                Err(e) => return Err(e),
            };
        }
        Ok((dir, parts.last().unwrap().as_os_str().to_os_string()))
    }
    fn unlink(dir: &OwnedFd, name: &OsStr, flags: i32) -> Result<()> {
        let name = c(name)?;
        if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), flags) } == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error().into())
        }
    }
    fn missing(e: &Error) -> bool {
        matches!(e, Error::Io(e) if e.kind() == std::io::ErrorKind::NotFound)
    }
    fn remove_entry(dir: &OwnedFd, name: &OsStr) -> Result<()> {
        // Unlink non-directories first, including symbolic links. If it is a directory,
        // open it without following links and enumerate through that handle.
        match unlink(dir, name, 0) {
            Ok(()) => return Ok(()),
            Err(e) if missing(&e) => return Ok(()),
            Err(_) => {}
        }
        let child = match open_dir(dir, name) {
            Ok(child) => child,
            Err(e) if missing(&e) => return Ok(()),
            Err(e) => return Err(e),
        };
        // O_PATH handles cannot be enumerated; open the pinned directory itself.
        let dot = c(OsStr::new("."))?;
        let copy = fd(unsafe {
            libc::openat(
                child.as_raw_fd(),
                dot.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        })?;
        use std::os::fd::IntoRawFd;
        let raw = copy.into_raw_fd();
        let stream = unsafe { libc::fdopendir(raw) };
        if stream.is_null() {
            let error = std::io::Error::last_os_error();
            unsafe {
                libc::close(raw);
            }
            return Err(error.into());
        }
        // Read all names before closing the stream. Avoid relying on d_type.
        let result = (|| -> Result<()> {
            loop {
                // readdir errors are detected by clearing errno on supported Unix targets.
                set_errno_zero();
                let ent = unsafe { libc::readdir(stream) };
                if ent.is_null() {
                    let err = std::io::Error::last_os_error();
                    if err.raw_os_error() != Some(0) {
                        return Err(err.into());
                    }
                    break;
                }
                let bytes = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) }.to_bytes();
                if bytes == b"." || bytes == b".." {
                    continue;
                }
                remove_entry(&child, OsStr::from_bytes(bytes))?;
            }
            Ok(())
        })();
        unsafe {
            libc::closedir(stream);
        }
        result?;
        remove_opened_dir(dir, name, &child)
    }

    // This check is deliberately only best effort: unlinkat still acts on a name,
    // and another rename can occur after fstatat and before unlinkat.
    fn remove_opened_dir(dir: &OwnedFd, name: &OsStr, child: &OwnedFd) -> Result<()> {
        let mut opened: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(child.as_raw_fd(), &mut opened) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let name_c = c(name)?;
        let mut current: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe {
            libc::fstatat(
                dir.as_raw_fd(),
                name_c.as_ptr(),
                &mut current,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            let e: Error = std::io::Error::last_os_error().into();
            return if missing(&e) { Ok(()) } else { Err(e) };
        }
        if opened.st_dev != current.st_dev || opened.st_ino != current.st_ino {
            return Err(outside(format!(
                "{} was replaced during removal",
                name.to_string_lossy()
            )));
        }
        match unlink(dir, name, libc::AT_REMOVEDIR) {
            Err(e) if missing(&e) => Ok(()),
            r => r,
        }
    }

    #[cfg(any(target_os = "linux", target_os = "dragonfly"))]
    fn set_errno_zero() {
        unsafe {
            *libc::__errno_location() = 0;
        }
    }
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    fn set_errno_zero() {
        unsafe {
            *libc::__error() = 0;
        }
    }
    #[cfg(any(target_os = "openbsd", target_os = "netbsd", target_os = "android"))]
    fn set_errno_zero() {
        unsafe {
            *libc::__errno() = 0;
        }
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "openbsd",
        target_os = "netbsd"
    )))]
    compile_error!("safepath needs a platform-specific errno accessor");

    pub(super) fn remove(root: &Path, path: &Path, empty: bool) -> Result<()> {
        let (dir, name) = match parent(root, path, false) {
            Err(e) if missing(&e) && !empty => return Ok(()),
            other => other?,
        };
        if empty {
            unlink(&dir, &name, libc::AT_REMOVEDIR)
        } else {
            remove_entry(&dir, &name)
        }
    }
    fn open_file(
        dir: &OwnedFd,
        name: &OsStr,
        flags: i32,
        mode: libc::mode_t,
    ) -> Result<std::fs::File> {
        let name = c(name)?;
        let f = fd(unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
                mode,
            )
        })?;
        let file = std::fs::File::from(f);
        if !file.metadata()?.is_file() {
            return Err(outside("not a regular file".into()));
        }
        Ok(file)
    }
    pub(super) fn open_lock(root: &Path, path: &Path) -> Result<std::fs::File> {
        let (dir, name) = parent(root, path, true)?;
        open_file(&dir, &name, libc::O_RDWR | libc::O_CREAT, 0o600)
    }
    pub(super) fn write(root: &Path, path: &Path, data: &[u8]) -> Result<()> {
        let (dir, name) = parent(root, path, true)?;
        // Never truncate until the opened object is known to be a regular file.
        // O_NOFOLLOW rejects a leaf symlink, and the descriptor pins the inode
        // even if the directory entry changes after open.
        let mut file = open_file(&dir, &name, libc::O_WRONLY | libc::O_CREAT, 0o666)?;
        file.set_len(0)?;
        file.write_all(data)?;
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::safepath::tests::temp_root;

        #[test]
        fn opened_parent_follows_move_outside_root() {
            let base = temp_root("moved-parent");
            let root = base.join("root");
            let moved = base.join("moved");
            std::fs::create_dir_all(root.join("parent")).unwrap();
            let (parent_fd, name) = parent(&root, &root.join("parent/file"), false).unwrap();
            std::fs::rename(root.join("parent"), &moved).unwrap();
            std::fs::create_dir(root.join("parent")).unwrap();
            let mut file =
                open_file(&parent_fd, &name, libc::O_WRONLY | libc::O_CREAT, 0o600).unwrap();
            file.write_all(b"through handle").unwrap();
            assert_eq!(
                std::fs::read(moved.join("file")).unwrap(),
                b"through handle"
            );
            assert!(!root.join("parent/file").exists());
            std::fs::remove_dir_all(base).unwrap();
        }

        #[test]
        fn final_removal_rejects_already_replaced_directory() {
            let base = temp_root("replaced-directory");
            std::fs::create_dir(base.join("target")).unwrap();
            let (parent_fd, name) = parent(&base, &base.join("target"), false).unwrap();
            let child = open_dir(&parent_fd, &name).unwrap();
            std::fs::rename(base.join("target"), base.join("original")).unwrap();
            std::fs::create_dir(base.join("target")).unwrap();
            assert!(remove_opened_dir(&parent_fd, &name, &child).is_err());
            assert!(base.join("target").is_dir());
            assert!(base.join("original").is_dir());
            std::fs::remove_dir_all(base).unwrap();
        }
    }
}

#[cfg(not(all(
    unix,
    any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "openbsd",
        target_os = "netbsd"
    )
)))]
mod platform {
    use super::*;
    // Legacy path-based fallback (including Windows): checks and operations are
    // separate, so concurrent replacement can still escape the intended root.
    pub(super) fn parent(root: &Path, path: &Path, _: bool) -> Result<()> {
        let path = check_within(root, path)?;
        let real = std::fs::canonicalize(root).unwrap_or_else(|_| abspath(root));
        let relative = path.strip_prefix(&real).unwrap_or(&path);
        let mut current = real.clone();
        let parts: Vec<_> = relative.components().collect();
        for part in parts.iter().take(parts.len().saturating_sub(1)) {
            current.push(part.as_os_str());
            match std::fs::create_dir(&current) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let info = std::fs::symlink_metadata(&current)?;
                    if is_link(&info) || !info.is_dir() {
                        return Err(outside(format!(
                            "{} is a link or not a directory",
                            current.display()
                        )));
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }
    pub(super) fn write(root: &Path, path: &Path, data: &[u8]) -> Result<()> {
        parent(root, path, true)?;
        let path = check_within(root, path)?;
        match std::fs::symlink_metadata(&path) {
            Ok(info) if is_link(&info) || !info.is_file() => remove(root, &path, false)?,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        file.write_all(data)?;
        Ok(())
    }
    pub(super) fn remove(root: &Path, path: &Path, empty: bool) -> Result<()> {
        let path = check_within(root, path)?;
        let info = match std::fs::symlink_metadata(&path) {
            Ok(info) => info,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !empty => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        if empty {
            std::fs::remove_dir(path)?;
        } else if info.is_dir() && !is_link(&info) {
            std::fs::remove_dir_all(path)?;
        } else {
            std::fs::remove_file(path)?;
        }
        Ok(())
    }
    pub(super) fn open_lock(root: &Path, path: &Path) -> Result<std::fs::File> {
        parent(root, path, true)?;
        let path = check_within(root, path)?;
        if let Ok(info) = std::fs::symlink_metadata(&path) {
            if is_link(&info) || !info.is_file() {
                return Err(outside("not a regular file".into()));
            }
        }
        Ok(std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(path)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    pub(super) fn temp_root(tag: &str) -> PathBuf {
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "freehand-safepath-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    #[test]
    fn operations_refuse_swapped_ancestor() {
        use std::os::unix::fs::symlink;
        let root = temp_root("swapped");
        let inside = root.join("inside");
        let outside = root.join("outside");
        std::fs::create_dir_all(inside.join("sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("victim"), b"untouched").unwrap();
        std::fs::rename(inside.join("sub"), inside.join("held")).unwrap();
        symlink(&outside, inside.join("sub")).unwrap();
        assert!(write_bytes(&inside, &inside.join("sub/victim"), b"bad").is_err());
        assert!(remove(&inside, &inside.join("sub/victim")).is_err());
        assert!(make_parents(&inside, &inside.join("sub/new/file")).is_err());
        assert!(open_lock(&inside, &inside.join("sub/lock")).is_err());
        assert_eq!(std::fs::read(outside.join("victim")).unwrap(), b"untouched");
        assert!(!outside.join("new").exists());
        assert!(!outside.join("lock").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn pinned_parent_survives_ancestor_replacement() {
        use std::ffi::CString;
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::symlink;
        let root = temp_root("pinned");
        let inside = root.join("inside");
        let outside = root.join("outside");
        std::fs::create_dir_all(inside.join("sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let (parent, _) = platform::parent(&inside, &inside.join("sub/file"), false).unwrap();
        std::fs::rename(inside.join("sub"), inside.join("old")).unwrap();
        symlink(&outside, inside.join("sub")).unwrap();
        let name = CString::new("file").unwrap();
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY,
                0o600,
            )
        };
        assert!(fd >= 0);
        unsafe {
            libc::close(fd);
        }
        assert!(inside.join("old/file").exists());
        assert!(!outside.join("file").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn remove_empty_does_not_remove_nonempty_or_follow_link() {
        let root = temp_root("empty");
        std::fs::create_dir(root.join("dir")).unwrap();
        std::fs::write(root.join("dir/file"), b"x").unwrap();
        assert!(remove_empty_dir(&root, &root.join("dir")).is_err());
        std::os::unix::fs::symlink(root.join("dir"), root.join("link")).unwrap();
        assert!(remove_empty_dir(&root, &root.join("link")).is_err());
        assert!(root.join("dir/file").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn write_bytes_refuses_a_link_never_writes_through_it() {
        let root = temp_root("write");
        let outside = root.join("outside.txt");
        std::fs::write(&outside, "outside\n").unwrap();
        let inner = root.join("root");
        std::fs::create_dir_all(&inner).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, inner.join("f.txt")).unwrap();
        assert!(write_bytes(&inner, &inner.join("f.txt"), b"restored\n").is_err());
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "outside\n");
        assert!(inner.join("f.txt").is_symlink());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    #[test]
    fn concurrent_leaf_swaps_never_write_through_a_symlink() {
        use std::os::unix::fs::symlink;
        use std::sync::{Arc, Barrier};
        let root = temp_root("leaf-race");
        let inner = root.join("inner");
        std::fs::create_dir(&inner).unwrap();
        let outside = root.join("outside");
        std::fs::write(&outside, b"untouched").unwrap();
        let leaf = inner.join("leaf");
        let staging = inner.join("staging");
        std::fs::write(&leaf, b"initial").unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let worker_barrier = barrier.clone();
        let worker_leaf = leaf.clone();
        let worker_outside = outside.clone();
        let worker = std::thread::spawn(move || {
            worker_barrier.wait();
            for _ in 0..1000 {
                symlink(&worker_outside, &staging).unwrap();
                std::fs::rename(&staging, &worker_leaf).unwrap();
                std::fs::write(&staging, b"regular").unwrap();
                std::fs::rename(&staging, &worker_leaf).unwrap();
            }
        });
        barrier.wait();
        for _ in 0..1000 {
            // Concurrent replacement may fail; it must not modify the target.
            let _ = write_bytes(&inner, &leaf, b"restored");
        }
        worker.join().unwrap();
        assert_eq!(std::fs::read(&outside).unwrap(), b"untouched");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn write_preserves_existing_inode_permissions_and_hard_links() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let root = temp_root("write-mode");
        let path = root.join("file");
        let alias = root.join("alias");
        std::fs::write(&path, b"old content").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::hard_link(&path, &alias).unwrap();
        let before = std::fs::metadata(&path).unwrap();
        write_bytes(&root, &path, b"new").unwrap();
        let after = std::fs::metadata(&path).unwrap();
        assert_eq!(before.ino(), after.ino());
        assert_eq!(after.permissions().mode() & 0o7777, 0o600);
        assert_eq!(std::fs::read(&alias).unwrap(), b"new");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn failed_write_keeps_non_regular_entries() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::FileTypeExt;
        let root = temp_root("write-failure");
        let dir = root.join("directory");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("keep"), b"keep").unwrap();
        assert!(write_bytes(&root, &dir, b"new").is_err());
        assert_eq!(std::fs::read(dir.join("keep")).unwrap(), b"keep");
        let fifo = root.join("fifo");
        let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(write_bytes(&root, &fifo, b"new").is_err());
        assert!(std::fs::symlink_metadata(&fifo)
            .unwrap()
            .file_type()
            .is_fifo());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn denied_existing_file_keeps_data_and_mode() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let root = temp_root("denied-write");
        let path = root.join("file");
        std::fs::write(&path, b"original").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        assert!(write_bytes(&root, &path, b"replacement").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"original");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o400
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn write_through_search_only_directories() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp_root("search-only");
        let dir = root.join("search");
        std::fs::create_dir(&dir).unwrap();
        let child = dir.join("child");
        std::fs::create_dir(&child).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o100)).unwrap();
        write_bytes(&root, &child.join("file"), b"ok").unwrap();
        assert_eq!(std::fs::read(child.join("file")).unwrap(), b"ok");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn ancestor_link_is_refused_and_remove_takes_the_link_itself() {
        let root = temp_root("ancestor");
        let outside = root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("victim.txt"), "outside data\n").unwrap();
        let inner = root.join("root");
        std::fs::create_dir_all(&inner).unwrap();
        std::os::unix::fs::symlink(&outside, inner.join("sub")).unwrap();
        let err = check_within(&inner, &inner.join("sub/victim.txt")).unwrap_err();
        assert!(err.to_string().contains("is a link or not a directory"));
        assert!(write_bytes(&inner, &inner.join("sub/victim.txt"), b"x").is_err());
        remove(&inner, &inner.join("sub")).unwrap();
        assert_eq!(
            std::fs::read_to_string(outside.join("victim.txt")).unwrap(),
            "outside data\n"
        );
        assert!(check_within(&inner, &root.join("elsewhere")).is_err());
        assert!(check_within(&inner, &inner).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn remove_tree_does_not_follow_links_inside() {
        let root = temp_root("tree");
        let outside = root.join("outside.txt");
        std::fs::write(&outside, "keep\n").unwrap();
        let tree = root.join("tree");
        std::fs::create_dir_all(tree.join("sub")).unwrap();
        std::os::unix::fs::symlink(&outside, tree.join("sub/link.txt")).unwrap();
        std::fs::write(tree.join("sub/real.txt"), "real\n").unwrap();
        remove(&root, &tree).unwrap();
        assert!(!tree.exists());
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep\n");
        let _ = std::fs::remove_dir_all(&root);
    }
}

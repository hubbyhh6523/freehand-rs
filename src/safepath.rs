//! Removing what Freehand manages, and only that: a path is taken apart from a trusted root
//! one name at a time, and no symbolic link (or Windows reparse point) on the way is
//! followed. Port of upstream `safepath.py` (f0e2395).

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

/// Create the missing folders above *path*, below *root*, refusing any link on the way.
pub fn make_parents(root: &Path, path: &Path) -> Result<()> {
    let path = check_within(root, path)?;
    let real = std::fs::canonicalize(root).unwrap_or_else(|_| abspath(root));
    let relative = path.strip_prefix(&real).unwrap_or(&path).to_path_buf();
    let parts: Vec<_> = relative.components().collect();
    let mut current = real;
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
            Err(e) => return Err(Error::Io(e)),
        }
    }
    Ok(())
}

/// Write *path* under *root* as a new regular file: a link in its place is replaced, not
/// written through.
pub fn write_bytes(root: &Path, path: &Path, data: &[u8]) -> Result<()> {
    make_parents(root, path)?;
    let path = check_within(root, path)?;
    match std::fs::symlink_metadata(&path) {
        Ok(info) => {
            if is_link(&info) || !info.is_file() {
                remove(root, &path)?;
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(Error::Io(e)),
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o666).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(&path)?;
    file.write_all(data)?;
    Ok(())
}

/// Remove *path* (a file, a link, or a whole directory tree) when check_within(root, path)
/// allows it. A link is removed itself, never what it points to; inside a tree nothing is
/// followed.
pub fn remove(root: &Path, path: &Path) -> Result<()> {
    let path = check_within(root, path)?;
    let info = match std::fs::symlink_metadata(&path) {
        Ok(info) => info,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(Error::Io(e)),
    };
    if info.is_dir() && !is_link(&info) {
        std::fs::remove_dir_all(&path)?;
    } else {
        std::fs::remove_file(&path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    fn temp_root(tag: &str) -> PathBuf {
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "freehand-safepath-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn write_bytes_replaces_a_link_never_writes_through_it() {
        let root = temp_root("write");
        let outside = root.join("outside.txt");
        std::fs::write(&outside, "outside\n").unwrap();
        let inner = root.join("root");
        std::fs::create_dir_all(&inner).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, inner.join("f.txt")).unwrap();
        write_bytes(&inner, &inner.join("f.txt"), b"restored\n").unwrap();
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "outside\n");
        assert!(!inner.join("f.txt").is_symlink());
        assert_eq!(std::fs::read(inner.join("f.txt")).unwrap(), b"restored\n");
        let _ = std::fs::remove_dir_all(&root);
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

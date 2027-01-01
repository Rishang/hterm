//! Paths as the browser and the REST API see them.
//!
//! They always start with `/` and use `/` between names. On Unix that is the
//! native form. On Windows `C:\Users\me` travels as `/C:/Users/me`, and `/`
//! itself lists the drives, so the UI handles one kind of path.

use std::path::{Path, PathBuf};

/// Normalizes an absolute path lexically: `..` and `.` are resolved without
/// touching the filesystem. Relative paths are rejected.
#[cfg(not(windows))]
pub(crate) fn safe_path(p: &str) -> Option<PathBuf> {
    use std::path::Component;
    let p = Path::new(p);
    if !p.is_absolute() {
        return None;
    }
    let clean = p.components().fold(PathBuf::new(), |mut acc, c| match c {
        Component::ParentDir => {
            acc.pop();
            acc
        }
        Component::Normal(n) => {
            acc.push(n);
            acc
        }
        Component::RootDir => {
            acc.push("/");
            acc
        }
        _ => acc,
    });
    Some(clean)
}

/// Like the Unix version, for both `/C:/Users/me` and the native `C:\Users\me`.
/// Network paths (`\\server\share`) are rejected: merely opening one sends the
/// user's credentials to that server.
#[cfg(windows)]
pub(crate) fn safe_path(p: &str) -> Option<PathBuf> {
    parse_windows(p).map(PathBuf::from)
}

/// The form of `path` the browser and the REST API use.
#[cfg(not(windows))]
pub(crate) fn to_wire(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[cfg(windows)]
pub(crate) fn to_wire(path: &Path) -> String {
    format_windows(&path.to_string_lossy())
}

/// `canonicalize`, without the `\\?\` prefix Windows adds, which many programs
/// (language servers among them) don't understand. A path on a mapped network
/// drive stays as it is: its real path is a network path, which hterm refuses.
pub(crate) fn canonicalize(path: &Path) -> std::io::Result<PathBuf> {
    let real = std::fs::canonicalize(path)?;
    #[cfg(windows)]
    let real = match real.to_str().and_then(|p| p.strip_prefix(r"\\?\")).filter(|p| has_drive(p)) {
        Some(plain) => PathBuf::from(plain),
        None => path.to_path_buf(),
    };
    Ok(real)
}

/// Percent-encodes every byte outside the RFC 3986 unreserved set and `keep`.
pub(crate) fn percent_encode(bytes: &[u8], keep: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) || keep.contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `file://` URI with every byte outside RFC 3986 unreserved characters (and `/`) percent-encoded.
pub(crate) fn file_uri(path: &Path) -> String {
    #[cfg(unix)]
    let bytes = std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str());
    #[cfg(windows)]
    let wire = to_wire(path);
    #[cfg(windows)]
    let bytes = wire.as_bytes();
    format!("file://{}", percent_encode(bytes, b"/"))
}

/// The folder to search, as an argument whose results only need [`wire_lines`]:
/// the browser's path, without the `/` in front of a Windows drive.
pub(crate) fn search_root(root: &Path) -> String {
    let wire = to_wire(root);
    match wire.strip_prefix('/') {
        Some(drive) if cfg!(windows) => format!("{drive}/"),
        _ => wire,
    }
}

/// Turns the paths that start each line of search output into the browser's.
pub(crate) fn wire_lines(out: String) -> String {
    if cfg!(windows) {
        out.lines().map(|line| format!("/{line}\n")).collect()
    } else {
        out
    }
}

/// The folders in `PATH`.
pub(crate) fn path_dirs() -> Vec<PathBuf> {
    std::env::var_os("PATH").map(|path| std::env::split_paths(&path).collect()).unwrap_or_default()
}

/// The first file with one of `names` in `dirs`, in that order of folders.
pub(crate) fn find_program(names: &[String], dirs: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    dirs.into_iter().find_map(|dir| names.iter().map(|name| dir.join(name)).find(|file| file.is_file()))
}

/// The drives that exist, as `/C:`.
#[cfg(windows)]
pub(crate) fn drives() -> Vec<String> {
    // SAFETY: takes no arguments and only returns a bit per drive letter.
    let mask = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
    (0..26u8).filter(|i| mask & (1 << i) != 0).map(|i| format!("/{}:", char::from(b'A' + i))).collect()
}

#[cfg(any(windows, test))]
fn has_drive(p: &str) -> bool {
    let b = p.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b.get(2), None | Some(b'/' | b'\\'))
}

#[cfg(any(windows, test))]
fn parse_windows(p: &str) -> Option<String> {
    let p = p.strip_prefix('/').unwrap_or(p);
    if !has_drive(p) {
        return None;
    }
    let mut names: Vec<&str> = Vec::new();
    for name in p[2..].split(['/', '\\']) {
        match name {
            "" | "." => {}
            ".." => {
                names.pop();
            }
            // `file.txt:stream` names hidden data inside the file, and NUL is never valid.
            _ if name.contains([':', '\0']) => return None,
            _ => names.push(name),
        }
    }
    Some(format!("{}:\\{}", p[..1].to_ascii_uppercase(), names.join("\\")))
}

#[cfg(any(windows, test))]
fn format_windows(p: &str) -> String {
    let p = p.strip_prefix(r"\\?\").unwrap_or(p);
    let slashed = p.replace('\\', "/");
    if has_drive(p) {
        format!("/{}{}", p[..1].to_ascii_uppercase(), slashed[1..].trim_end_matches('/'))
    } else {
        slashed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_paths_round_trip_through_the_wire_form() {
        for (wire, native) in [("/C:/Users/a b", r"C:\Users\a b"), ("/C:", r"C:\"), ("/D:/x", r"D:\x")] {
            assert_eq!(parse_windows(wire).as_deref(), Some(native));
            assert_eq!(format_windows(native), wire);
        }
        assert_eq!(parse_windows(r"c:\a\.\b\..\c/").as_deref(), Some(r"C:\a\c"));
        assert_eq!(parse_windows("/C:/../../x").as_deref(), Some(r"C:\x"), "`..` stops at the drive");
        assert_eq!(format_windows(r"\\?\C:\x"), "/C:/x");
    }

    #[test]
    fn windows_paths_that_are_not_plain_drive_paths_are_rejected() {
        for bad in [
            "",
            "/",
            "relative",
            "C:relative",
            "/etc",
            r"\\server\share",
            "//server/share",
            r"\\?\C:\x",
            "/C:/a.txt:b",
            "é:/x",
        ] {
            assert_eq!(parse_windows(bad), None, "{bad}");
        }
    }

    #[test]
    fn search_results_take_the_wire_form() {
        let (root, found) = if cfg!(windows) { (r"C:\a", "C:/a/") } else { ("/a", "/a/") };
        let root = search_root(Path::new(root));
        assert_eq!(format!("{}/", root.trim_end_matches('/')), found);
        let line = if cfg!(windows) { "/C:/a/x:1:text\n" } else { "/a/x:1:text\n" };
        assert_eq!(wire_lines(format!("{found}x:1:text\n")), line);
    }

    #[cfg(unix)]
    #[test]
    fn file_uris_are_escaped() {
        assert_eq!(file_uri(Path::new("/tmp/a file.rs")), "file:///tmp/a%20file.rs");
    }

    #[cfg(windows)]
    #[test]
    fn file_uris_are_escaped() {
        assert_eq!(file_uri(Path::new(r"C:\a b\c.rs")), "file:///C%3A/a%20b/c.rs");
    }
}

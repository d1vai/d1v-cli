//! File-system helpers: path resolution, version tokens, the atomic write, the Trash,
//! and unified diffs.

use std::{
    fs,
    io::{self, Write},
    path::{Component, Path, PathBuf},
};

pub const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";

/// Lexically normalises `path`: drops `.`, folds `..`, never goes above the root.
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            // `/` on Unix, `\` on Windows (after a drive prefix such as `C:`).
            Component::RootDir => out.push(std::path::MAIN_SEPARATOR_STR),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() && !out.has_root() {
                    out.push("..");
                }
            }
            Component::Normal(name) => out.push(name),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

/// Makes `path` absolute against `base`, normalises it, and resolves symlinks of the
/// nearest existing ancestor, so a path through a symlinked directory names the
/// place it really lands.
pub fn resolve(path: &Path, base: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };
    let normal = normalize(&absolute);
    let mut existing = normal.clone();
    let mut rest = Vec::new();
    loop {
        if let Ok(real) = fs::canonicalize(&existing) {
            // Windows: `\\?\C:\…` back to `C:\…`, so paths compare and display alike.
            #[cfg(windows)]
            let real = windows::simplify(real);
            let mut out = real;
            for name in rest.iter().rev() {
                out.push(name);
            }
            return out;
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                existing = parent.to_path_buf();
            }
            _ => return normal,
        }
    }
}

/// Expands a leading `~` against `home` (also `~\` on Windows).
pub fn expand_home(path: &str, home: &Path) -> PathBuf {
    if path == "~" {
        home.to_path_buf()
    } else if let Some(rest) = path.strip_prefix("~/") {
        home.join(rest)
    } else if let Some(rest) = path.strip_prefix("~\\").filter(|_| cfg!(windows)) {
        home.join(rest)
    } else {
        PathBuf::from(path)
    }
}

/// `dev:ino:size:mtimeNs:ctimeNs` (spec 4.3).
#[cfg(unix)]
pub fn version_of(meta: &fs::Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    let mtime = meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128;
    let ctime = meta.ctime() as i128 * 1_000_000_000 + meta.ctime_nsec() as i128;
    format!(
        "{}:{}:{}:{}:{}",
        meta.dev(),
        meta.ino(),
        meta.size(),
        mtime,
        ctime
    )
}

#[cfg(not(unix))]
pub fn version_of(meta: &fs::Metadata) -> String {
    let mtime = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    format!("0:0:{}:{}:0", meta.len(), mtime)
}

/// The version token of `path`, or `None` when it does not exist.
pub fn version_token(path: &Path) -> Option<String> {
    fs::metadata(path).ok().map(|meta| version_of(&meta))
}

/// Writes `bytes` to `path` atomically: a temporary file in the same directory,
/// fsync, the existing file's permissions, then a rename. With `create_new` the file
/// is published with a hard link, so a file someone else created meanwhile is never
/// replaced (`AlreadyExists`).
pub fn atomic_write(path: &Path, bytes: &[u8], create_new: bool) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no parent"))?;
    fs::create_dir_all(parent)?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let temp = parent.join(format!(".{name}.d1v-{}-{nanos}.tmp", std::process::id()));
    let result = (|| {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        // Windows: `ReplaceFileW` below carries the old file's attributes and security
        // descriptor over; copying its read-only flag onto the temp file would only make
        // the replace fail.
        #[cfg(not(windows))]
        match fs::metadata(path) {
            Ok(meta) => fs::set_permissions(&temp, meta.permissions())?,
            Err(_) => set_new_file_mode(&temp)?,
        }
        if create_new {
            fs::hard_link(&temp, path)?;
            let _ = fs::remove_file(&temp);
        } else {
            #[cfg(windows)]
            windows::replace(&temp, path)?;
            #[cfg(not(windows))]
            fs::rename(&temp, path)?;
        }
        if let Ok(dir) = fs::File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[cfg(unix)]
fn set_new_file_mode(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o644))
}

#[cfg(not(any(unix, windows)))]
fn set_new_file_mode(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// The user's Trash: `~/.Trash` on macOS, `$XDG_DATA_HOME/Trash/files` elsewhere,
/// `%USERPROFILE%\.d1v\Trash` on Windows (a folder of ours: the Recycle Bin has no
/// path a file can be moved to).
pub fn default_trash_dir(home: &Path) -> PathBuf {
    if cfg!(windows) {
        home.join(".d1v").join("Trash")
    } else if cfg!(target_os = "macos") {
        home.join(".Trash")
    } else if let Some(data) = std::env::var_os("XDG_DATA_HOME").filter(|value| !value.is_empty()) {
        PathBuf::from(data).join("Trash/files")
    } else {
        home.join(".local/share/Trash/files")
    }
}

/// Moves `path` into `trash`, adding a suffix when the name is taken. Returns where it
/// went.
pub fn move_to_trash(path: &Path, trash: &Path) -> io::Result<PathBuf> {
    fs::create_dir_all(trash)?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let (stem, extension) = match name.rfind('.') {
        Some(dot) if dot > 0 => (name[..dot].to_string(), name[dot..].to_string()),
        _ => (name.clone(), String::new()),
    };
    let mut target = trash.join(&name);
    let mut counter = 2;
    while fs::symlink_metadata(&target).is_ok() {
        target = trash.join(format!("{stem} {counter}{extension}"));
        counter += 1;
    }
    match fs::rename(path, &target) {
        Ok(()) => Ok(target),
        Err(_) => {
            // Another volume: copy, then remove the original.
            fs::copy(path, &target)?;
            fs::remove_file(path)?;
            Ok(target)
        }
    }
}

/// Windows-only path handling: verbatim prefixes, Git Bash paths, reserved device
/// names, and the replace that keeps a file's security descriptor.
#[cfg_attr(not(windows), allow(dead_code, unused_imports))]
pub mod windows {
    #[cfg(windows)]
    use std::path::Path;
    use std::path::PathBuf;

    pub use d1v_core::paths::simplify_verbatim as simplify;

    pub use d1v_core::paths::is_reserved_name;

    /// A Git Bash path as Windows sees it: `/c/dir` -> `C:\dir`, `/c` -> `C:\`. Other
    /// text is returned as a path unchanged.
    pub fn from_shell_path(value: &str) -> PathBuf {
        let bytes = value.as_bytes();
        if bytes.len() >= 2
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && (bytes.len() == 2 || bytes[2] == b'/')
        {
            let drive = (bytes[1] as char).to_ascii_uppercase();
            let rest = value[2..].trim_start_matches('/').replace('/', "\\");
            return PathBuf::from(format!("{drive}:\\{rest}"));
        }
        PathBuf::from(value)
    }

    /// Replaces `path` with `temp`. An existing file is replaced with `ReplaceFileW`,
    /// which keeps its security descriptor, attributes and alternate streams (spec
    /// 4.4); a new one is renamed into place.
    #[cfg(windows)]
    pub fn replace(temp: &Path, path: &Path) -> std::io::Result<()> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            REPLACEFILE_IGNORE_MERGE_ERRORS, ReplaceFileW,
        };
        if !path.exists() {
            return std::fs::rename(temp, path);
        }
        let wide = |p: &Path| -> Vec<u16> {
            let full = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
            full.as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect()
        };
        let (target, source) = (wide(path), wide(temp));
        // SAFETY: NUL-terminated paths; no backup file, no reserved pointers.
        let ok = unsafe {
            ReplaceFileW(
                target.as_ptr(),
                source.as_ptr(),
                std::ptr::null(),
                REPLACEFILE_IGNORE_MERGE_ERRORS,
                std::ptr::null(),
                std::ptr::null(),
            )
        } != 0;
        if ok {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn reserved_names() {
            for name in ["CON", "nul", "Aux.txt", "com1", "LPT9.log", "con .txt"] {
                assert!(is_reserved_name(name), "{name}");
            }
            for name in ["console", "com10", "nul_", "lpt", "x.con", "COM"] {
                assert!(!is_reserved_name(name), "{name}");
            }
        }

        #[test]
        fn git_bash_paths() {
            assert_eq!(from_shell_path("/c/Users/a"), PathBuf::from("C:\\Users\\a"));
            assert_eq!(from_shell_path("/d"), PathBuf::from("D:\\"));
            assert_eq!(from_shell_path("/tmp/x"), PathBuf::from("/tmp/x"));
            assert_eq!(from_shell_path("relative"), PathBuf::from("relative"));
        }

        #[test]
        fn verbatim_paths_are_simplified_when_safe() {
            assert_eq!(
                simplify(PathBuf::from(r"\\?\C:\Users\a")),
                PathBuf::from(r"C:\Users\a")
            );
            assert_eq!(
                simplify(PathBuf::from(r"\\?\UNC\srv\share\x")),
                PathBuf::from(r"\\srv\share\x")
            );
            assert_eq!(
                simplify(PathBuf::from(r"\\?\C:\a\nul")),
                PathBuf::from(r"\\?\C:\a\nul")
            );
            assert_eq!(
                simplify(PathBuf::from(r"\\?\C:\a\b.")),
                PathBuf::from(r"\\?\C:\a\b.")
            );
            assert_eq!(simplify(PathBuf::from(r"C:\x")), PathBuf::from(r"C:\x"));
        }
    }
}

/// A unified diff of two texts with `a/` and `b/` headers.
pub fn unified_diff(path: &str, old: &str, new: &str) -> String {
    similar::TextDiff::from_lines(old, new)
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{path}"), &format!("b/{path}"))
        .to_string()
}

/// Splits a leading UTF-8 BOM off.
pub fn split_bom(bytes: &[u8]) -> (bool, &[u8]) {
    match bytes.strip_prefix(UTF8_BOM) {
        Some(rest) => (true, rest),
        None => (false, bytes),
    }
}

/// Lossy text of a file for diffs, without a BOM.
pub fn lossy_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(split_bom(bytes).1).into_owned()
}

/// Joins a BOM back on when the original had one.
pub fn with_bom(bom: bool, text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() + 3);
    if bom {
        out.extend_from_slice(UTF8_BOM);
    }
    out.extend_from_slice(text.as_bytes());
    out
}

/// Display form of a path.
pub fn display(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_folds_dots() {
        assert_eq!(normalize(Path::new("/a/./b/../c")), PathBuf::from("/a/c"));
        assert_eq!(normalize(Path::new("/../..")), PathBuf::from("/"));
    }

    #[test]
    fn resolve_follows_symlinked_ancestor() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        fs::create_dir(&real).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, dir.path().join("link")).unwrap();
        // Windows: creating a symlink needs Developer Mode or elevation.
        #[cfg(windows)]
        if std::os::windows::fs::symlink_dir(&real, dir.path().join("link")).is_err() {
            eprintln!("skipped: this account cannot create symlinks");
            return;
        }
        let resolved = resolve(Path::new("link/new/file.txt"), dir.path());
        assert_eq!(
            resolved,
            d1v_core::paths::simplify_verbatim(fs::canonicalize(&real).unwrap())
                .join("new/file.txt")
        );
    }

    #[test]
    fn atomic_write_keeps_mode_and_guards_creation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.sh");
        atomic_write(&path, b"one", true).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        atomic_write(&path, b"two", false).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o755
            );
        }
        let error = atomic_write(&path, b"three", true).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&path).unwrap(), b"two");
        let leftovers: Vec<_> = fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(leftovers.len(), 1);
    }

    /// Windows: replacing a file keeps its security descriptor (an owner-only DACL
    /// here), as `ReplaceFileW` promises; a rename would give it the folder's.
    #[cfg(windows)]
    #[test]
    fn atomic_write_keeps_the_acl_on_windows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.txt");
        atomic_write(&path, b"one", true).unwrap();
        assert!(!d1v_core::secure::is_private(&path).unwrap());
        d1v_core::secure::make_private(&path).unwrap();
        atomic_write(&path, b"two\r\nthree\r\n", false).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two\r\nthree\r\n");
        assert!(d1v_core::secure::is_private(&path).unwrap());
        let leftovers: Vec<_> = fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(leftovers.len(), 1);
    }

    #[test]
    fn trash_adds_suffix_on_collision() {
        let dir = tempfile::tempdir().unwrap();
        let trash = dir.path().join("trash");
        for _ in 0..2 {
            let file = dir.path().join("a.txt");
            fs::write(&file, "x").unwrap();
            move_to_trash(&file, &trash).unwrap();
        }
        assert!(trash.join("a.txt").exists());
        assert!(trash.join("a 2.txt").exists());
    }
}

/// Standard base64 with padding and no line breaks (RFC 4648), for attachments.
pub fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for (index, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if index <= chunk.len() {
                out.push(ALPHABET[((n >> shift) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod base64_tests {
    #[test]
    fn rfc4648_vectors() {
        for (input, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(super::base64(input.as_bytes()), expected);
        }
    }
}

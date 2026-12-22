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
    // Windows: `//host/share` and `\??\…` do not parse as absolute, and joining them
    // onto `C:\dir` would hide them; they are classified before anything else.
    #[cfg(windows)]
    if !windows::is_local(path) {
        return windows::lexical(path);
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };
    // Windows: a share, a device or an NT path is never opened here. Even resolving
    // `\\host\share` signs in to `host` with the user's credentials (an NTLM hash
    // leak), so it is only normalised as text; the permission engine refuses or asks.
    #[cfg(windows)]
    if !windows::is_local(&absolute) {
        return windows::lexical(&absolute);
    }
    let normal = normalize(&absolute);
    let mut existing = normal.clone();
    let mut rest = Vec::new();
    loop {
        #[cfg(all(windows, test))]
        windows::probe::touched(&existing);
        if let Ok(real) = fs::canonicalize(&existing) {
            // Windows: `\\?\C:\…` back to `C:\…`, so paths compare and display alike.
            #[cfg(windows)]
            let real = windows::simplify(real);
            let mut out = real;
            for name in rest.iter().rev() {
                // Windows: the part that does not exist yet, spelled the way Win32 will
                // create it (`.claude.` and `.claude ` become `.claude`).
                #[cfg(windows)]
                let Some(name) = windows::win32_name(std::ffi::OsStr::new(name)) else {
                    continue;
                };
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
    atomic_write_with_mode(path, bytes, create_new, None)
}

/// [`atomic_write`]; a file that does not exist yet gets the permission bits `mode`
/// (Unix) before it appears under its name.
pub fn atomic_write_with_mode(
    path: &Path,
    bytes: &[u8],
    create_new: bool,
    mode: Option<u32>,
) -> io::Result<()> {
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
        #[cfg(windows)]
        let _ = mode;
        // Windows: `ReplaceFileW` below carries the old file's attributes and security
        // descriptor over; copying its read-only flag onto the temp file would only make
        // the replace fail.
        #[cfg(not(windows))]
        match fs::metadata(path) {
            Ok(meta) => fs::set_permissions(&temp, meta.permissions())?,
            Err(_) => set_new_file_mode(&temp, mode)?,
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
fn set_new_file_mode(path: &Path, mode: Option<u32>) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode.unwrap_or(0o644)))
}

#[cfg(not(any(unix, windows)))]
fn set_new_file_mode(_path: &Path, _mode: Option<u32>) -> io::Result<()> {
    Ok(())
}

/// The Unix permission bits of `meta`; `None` elsewhere.
pub fn mode_of(meta: &fs::Metadata) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(meta.permissions().mode() & 0o777)
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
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

    /// Where a path leads, read from its text alone.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Location {
        /// A drive path (`C:\…`), a relative one, or `\\?\C:\…`.
        Local,
        /// Another computer: `\\host\share`, Git Bash `//host/share`,
        /// `\\?\UNC\host\share`, WebDAV `\\host@SSL\…`. Opening it signs in to `host`.
        Network { host: String },
        /// This computer through a share (`\\localhost\c$\…`, `\\127.0.0.1\…`,
        /// `\\<computer name>\…`). `local` is the drive path an administrative share
        /// (`c$`) stands for.
        ThisComputer { local: Option<PathBuf> },
        /// A device or NT object path: `\\.\…`, `\\?\` before anything but a drive,
        /// `\??\…`.
        Device,
    }

    /// Classifies `text` without touching the file system. `computer` is this
    /// computer's name (`%COMPUTERNAME%`).
    pub fn locate_text(text: &str, computer: Option<&str>) -> Location {
        let text = text.replace('/', "\\");
        if text.starts_with(r"\??\") {
            return Location::Device;
        }
        let Some(rest) = text.strip_prefix(r"\\") else {
            return Location::Local;
        };
        if rest == "?" || rest == "." || rest.starts_with(r".\") {
            return Location::Device;
        }
        if let Some(verbatim) = rest.strip_prefix(r"?\") {
            let bytes = verbatim.as_bytes();
            if bytes.len() >= 2
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && (bytes.len() == 2 || bytes[2] == b'\\')
            {
                return Location::Local;
            }
            return match verbatim.get(..4) {
                Some(unc) if unc.eq_ignore_ascii_case(r"UNC\") => share(&verbatim[4..], computer),
                _ => Location::Device,
            };
        }
        share(rest, computer)
    }

    /// `host\share\rest` of a UNC path.
    fn share(text: &str, computer: Option<&str>) -> Location {
        let mut parts = text.split('\\');
        let host = parts.next().unwrap_or_default();
        if host.is_empty() {
            return Location::Device;
        }
        // `host@SSL@8080` (WebDAV) is still `host`.
        let name = host
            .split('@')
            .next()
            .unwrap_or_default()
            .trim_end_matches('.')
            .to_ascii_lowercase();
        let loopback = name == "localhost"
            || name == "::1"
            || name == "[::1]"
            || name == "0--1.ipv6-literal.net"
            || name == "0:0:0:0:0:0:0:1"
            || (name.starts_with("127.")
                && name[4..].chars().all(|c| c.is_ascii_digit() || c == '.'))
            || computer.is_some_and(|computer| {
                !computer.is_empty() && computer.eq_ignore_ascii_case(&name)
            });
        if !loopback {
            return Location::Network {
                host: host.to_string(),
            };
        }
        let local = parts.next().and_then(|share| {
            let bytes = share.as_bytes();
            (bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b'$').then(|| {
                let rest: Vec<&str> = parts.filter(|part| !part.is_empty()).collect();
                PathBuf::from(format!(
                    "{}:\\{}",
                    (bytes[0] as char).to_ascii_uppercase(),
                    rest.join("\\")
                ))
            })
        });
        Location::ThisComputer { local }
    }

    /// [`locate_text`] for this computer.
    pub fn locate(path: &std::path::Path) -> Location {
        let computer = std::env::var("COMPUTERNAME").ok();
        locate_text(&path.to_string_lossy(), computer.as_deref())
    }

    /// True for a path that may be opened to resolve it: a drive path, a relative
    /// path, or `\\?\C:\…`.
    pub fn is_local(path: &std::path::Path) -> bool {
        locate(path) == Location::Local
    }

    /// A share, device or NT path as text only (`/` to `\`), for display and
    /// comparison. Not folded with `normalize`: pushing the `C:` of `\??\C:\x` onto a
    /// path replaces it, which would turn a device path into a drive-relative one.
    pub fn lexical(path: &std::path::Path) -> PathBuf {
        PathBuf::from(path.to_string_lossy().replace('/', "\\"))
    }

    /// Text that names a share, device or NT path somewhere inside it: a word that
    /// starts with `//host/share`, or holds `\\host\share`, `\\.\`, `\\?\` or `\??\`
    /// anywhere (`-Path:\\host\x`, `of=\\host\x`). `//c` alone (Git Bash's spelling of
    /// a `/c` switch) does not count.
    pub fn mentions_remote(text: &str, computer: Option<&str>) -> Option<(String, Location)> {
        let starts: Vec<usize> = text
            .match_indices(r"\\")
            .map(|(at, _)| at)
            .chain(text.match_indices(r"\??\").map(|(at, _)| at))
            .chain(text.starts_with("//").then_some(0))
            .collect();
        for start in starts {
            let candidate = &text[start..];
            let end = candidate
                .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';'))
                .unwrap_or(candidate.len());
            let candidate = &candidate[..end];
            let location = locate_text(candidate, computer);
            let named = match &location {
                Location::Local => false,
                Location::Device => {
                    let body = candidate.replace('/', "\\");
                    [r"\\.\", r"\\?\", r"\??\"]
                        .iter()
                        .any(|prefix| body.len() > prefix.len() && body.starts_with(prefix))
                }
                // A host and a share, so that `\\d` in a regular expression is not one.
                Location::Network { .. } | Location::ThisComputer { .. } => {
                    let body = candidate.replace('/', "\\");
                    let mut parts = body[2..].split('\\');
                    parts.next().is_some_and(|host| !host.is_empty())
                        && parts.next().is_some_and(|share| !share.is_empty())
                }
            };
            if named {
                return Some((candidate.to_string(), location));
            }
        }
        None
    }

    /// One path component as Win32 creates it: the `::$DATA` and
    /// `::$INDEX_ALLOCATION` suffixes (the file or directory itself) and then trailing
    /// dots and spaces are dropped. `None` when nothing is left, which Win32 reads as
    /// the parent. A named stream (`file.txt:x`) keeps its `:`; the permission engine
    /// refuses to write one.
    pub fn win32_name(name: &std::ffi::OsStr) -> Option<std::ffi::OsString> {
        let text = name.to_string_lossy();
        let mut text: &str = &text;
        let lower = text.to_ascii_lowercase();
        for suffix in ["::$data", "::$index_allocation", ":$i30:$index_allocation"] {
            if lower.ends_with(suffix) {
                text = &text[..text.len() - suffix.len()];
                break;
            }
        }
        let trimmed = text.trim_end_matches(['.', ' ']);
        (!trimmed.is_empty()).then(|| std::ffi::OsString::from(trimmed))
    }

    /// A component that may be an 8.3 short name (`CLAUDE~1`): a `~` followed by a
    /// digit. Only an existing entry has one, so in a part of a path that does not
    /// exist it cannot be resolved.
    pub fn looks_short_name(name: &str) -> bool {
        name.char_indices()
            .any(|(at, c)| c == '~' && name[at + 1..].starts_with(|d: char| d.is_ascii_digit()))
    }

    /// Records every path [`super::resolve`] opens, so tests can prove that a share
    /// is never touched.
    #[cfg(test)]
    pub mod probe {
        use std::{cell::RefCell, path::Path, path::PathBuf};

        thread_local! {
            static TOUCHED: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
        }

        pub fn touched(path: &Path) {
            TOUCHED.with(|seen| seen.borrow_mut().push(path.to_path_buf()));
        }

        /// Everything recorded on this thread since the last call.
        pub fn take() -> Vec<PathBuf> {
            TOUCHED.with(|seen| std::mem::take(&mut *seen.borrow_mut()))
        }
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
        fn shares_devices_and_this_computer_are_told_apart_from_text() {
            let at = |text: &str| locate_text(text, Some("WIN-PC"));
            for local in [
                r"C:\Users\a",
                "relative",
                r"\rooted",
                r"\\?\C:\x",
                r"\\?\d:",
                "C:/x",
            ] {
                assert_eq!(at(local), Location::Local, "{local}");
            }
            for (text, host) in [
                (r"\\evil\share\x", "evil"),
                ("//evil/share/x", "evil"),
                (r"\\?\UNC\evil\share", "evil"),
                (r"\\?\unc\evil\share", "evil"),
                (r"\\evil@SSL\DavWWWRoot\x", "evil@SSL"),
                (r"\\evil@SSL@8443\x", "evil@SSL@8443"),
            ] {
                assert_eq!(at(text), Location::Network { host: host.into() }, "{text}");
            }
            for device in [
                r"\\.\pipe\x",
                r"\\.\C:\x",
                "//./PhysicalDrive0",
                r"\\?\GLOBALROOT\Device\x",
                r"\\?\Volume{1}\x",
                r"\??\UNC\evil\share",
                r"\??\C:\x",
                r"\\",
                r"\\\x",
            ] {
                assert_eq!(at(device), Location::Device, "{device}");
            }
            assert_eq!(
                at(r"\\localhost\c$\Users\me\.ssh"),
                Location::ThisComputer {
                    local: Some(PathBuf::from(r"C:\Users\me\.ssh"))
                }
            );
            assert_eq!(
                at(r"\\127.0.0.1\D$"),
                Location::ThisComputer {
                    local: Some(PathBuf::from(r"D:\"))
                }
            );
            for this in [
                r"\\win-pc\share",
                r"\\LOCALHOST.\x",
                r"\\[::1]\x",
                r"\\127.1.2.3\x",
            ] {
                assert!(
                    matches!(at(this), Location::ThisComputer { local: None }),
                    "{this}"
                );
            }
        }

        #[test]
        fn remote_names_are_found_inside_words() {
            let found = |text: &str| mentions_remote(text, None).map(|(name, _)| name);
            assert_eq!(found(r"\\evil\share\x").as_deref(), Some(r"\\evil\share\x"));
            assert_eq!(found(r"-Path:\\evil\s").as_deref(), Some(r"\\evil\s"));
            assert_eq!(found(r"of=\\evil\s\f").as_deref(), Some(r"\\evil\s\f"));
            assert_eq!(found("//evil/share").as_deref(), Some("//evil/share"));
            assert_eq!(found(r"\\.\pipe\x").as_deref(), Some(r"\\.\pipe\x"));
            for plain in ["//c", "https://example.com/x", r"\\d+", r"C:\x", "//"] {
                assert_eq!(found(plain), None, "{plain}");
            }
        }

        #[test]
        fn win32_drops_trailing_dots_spaces_and_default_streams() {
            let name = |text: &str| {
                win32_name(std::ffi::OsStr::new(text)).map(|n| n.to_string_lossy().into_owned())
            };
            assert_eq!(name(".ssh.").as_deref(), Some(".ssh"));
            assert_eq!(name(".claude ").as_deref(), Some(".claude"));
            assert_eq!(name(".claude. . ").as_deref(), Some(".claude"));
            assert_eq!(name(".gnupg::$INDEX_ALLOCATION").as_deref(), Some(".gnupg"));
            assert_eq!(
                name(".gnupg:$I30:$Index_Allocation").as_deref(),
                Some(".gnupg")
            );
            assert_eq!(name("a.txt::$DATA").as_deref(), Some("a.txt"));
            assert_eq!(name("file.txt:stream").as_deref(), Some("file.txt:stream"));
            assert_eq!(name("..."), None);
            assert!(looks_short_name("CLAUDE~1"));
            assert!(!looks_short_name("a~b"));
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

#[cfg(windows)]
use std::path::Path;
use std::path::PathBuf;

/// Where the daemon keeps its files. Everything lives under one root so a test can
/// point the whole daemon at a temporary directory.
#[derive(Debug, Clone)]
pub struct Paths {
    pub root: PathBuf,
}

/// The user's home folder: `$HOME` on Unix; `%USERPROFILE%` on Windows (then `$HOME`,
/// which Git Bash sets). `None` when neither is set.
pub fn home_dir() -> Option<PathBuf> {
    let vars: &[&str] = if cfg!(windows) {
        &["USERPROFILE", "HOME"]
    } else {
        &["HOME"]
    };
    vars.iter()
        .filter_map(std::env::var_os)
        .find(|value| !value.is_empty())
        .map(PathBuf::from)
}

impl Paths {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// `$D1V_LOCAL_HOME`, else `~/Library/Application Support/ai.d1v/local` on macOS,
    /// `%LOCALAPPDATA%\ai.d1v\local` on Windows and `~/.d1v/local` elsewhere.
    pub fn default_root() -> PathBuf {
        if let Some(root) = std::env::var_os("D1V_LOCAL_HOME") {
            return PathBuf::from(root);
        }
        #[cfg(windows)]
        {
            let local = std::env::var_os("LOCALAPPDATA")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
                .or_else(|| home_dir().map(|home| home.join("AppData").join("Local")))
                .unwrap_or_default();
            local.join("ai.d1v").join("local")
        }
        #[cfg(not(windows))]
        {
            let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
            if cfg!(target_os = "macos") {
                home.join("Library/Application Support/ai.d1v/local")
            } else {
                home.join(".d1v/local")
            }
        }
    }

    pub fn database(&self) -> PathBuf {
        self.root.join("d1vd.sqlite")
    }

    /// The Unix socket clients connect to. Mode 0600.
    pub fn socket(&self) -> PathBuf {
        self.root.join("run/d1vd.sock")
    }

    /// Where clients connect: the Unix socket ([`Paths::socket`]), or on Windows the
    /// named pipe `\\.\pipe\d1vd-<key>` (see [`endpoint_key`]).
    pub fn endpoint(&self) -> PathBuf {
        #[cfg(windows)]
        return PathBuf::from(format!(r"\\.\pipe\d1vd-{}", endpoint_key(&self.root)));
        #[cfg(not(windows))]
        self.socket()
    }

    /// Windows only: the name of the event that asks a daemon on this root to stop,
    /// `Local\d1vd-stop-<key>`, for a daemon started without a console.
    #[cfg(windows)]
    pub fn stop_event(&self) -> String {
        format!(r"Local\d1vd-stop-{}", endpoint_key(&self.root))
    }

    /// The run directory: the lock file and, on Unix, the socket.
    pub fn run_dir(&self) -> PathBuf {
        self.root.join("run")
    }

    pub fn lock_file(&self) -> PathBuf {
        self.root.join("run/d1vd.lock")
    }

    /// One directory per task: `output.log`, `exit`, `command.sh`.
    pub fn task_dir(&self, task_id: &str) -> PathBuf {
        self.root.join("tasks").join(task_id)
    }

    /// Content-addressed files too large for a database row.
    pub fn blobs(&self) -> PathBuf {
        self.root.join("blobs")
    }

    pub fn logs(&self) -> PathBuf {
        self.root.join("logs")
    }
}

/// The per-root part of the Windows endpoint names: the first 32 hex digits (lower
/// case) of the SHA-256 of the root's key text, in UTF-8. The key text is the root
/// made absolute (`GetFullPathNameW`: `/` becomes `\`, `.` and `..` are folded),
/// without trailing `\` (except for a drive root such as `C:\`), with ASCII `A`-`Z`
/// lowered. Two roots get different pipes, and the same root always the same one.
#[cfg(windows)]
pub fn endpoint_key(root: &Path) -> String {
    use sha2::{Digest, Sha256};
    let text = endpoint_key_text(root);
    let digest = Sha256::digest(text.as_bytes());
    let mut hex = String::with_capacity(32);
    for byte in &digest[..16] {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

#[cfg(windows)]
fn endpoint_key_text(root: &Path) -> String {
    let absolute = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
    let mut text = absolute.to_string_lossy().replace('/', "\\");
    while text.ends_with('\\') && !text.ends_with(":\\") && text.len() > 1 {
        text.pop();
    }
    text.make_ascii_lowercase();
    text
}

/// Windows path text: `\\?\C:\dir` -> `C:\dir` and `\\?\UNC\server\share` ->
/// `\\server\share`, unless the short form would mean something else (a reserved
/// name, a trailing dot or space, a path too long for it). Long paths still work: the
/// standard library adds `\\?\` itself when it calls the system. Other paths are
/// returned unchanged. Used after `canonicalize` on Windows only.
pub fn simplify_verbatim(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    let (short, rest) = if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        (format!(r"\\{rest}"), rest.to_string())
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        if bytes.len() < 3 || !bytes[0].is_ascii_alphabetic() || &bytes[1..3] != b":\\" {
            return path;
        }
        (rest.to_string(), rest[3..].to_string())
    } else {
        return path;
    };
    let safe = short.len() < 260
        && rest
            .split('\\')
            .all(|part| !part.ends_with('.') && !part.ends_with(' ') && !is_reserved_name(part));
    if safe { PathBuf::from(short) } else { path }
}

/// `CON`, `PRN`, `AUX`, `NUL`, `COM0`-`COM9`, `LPT0`-`LPT9` (also with an extension,
/// and the superscript-digit forms): file names Windows maps to devices.
pub fn is_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").trim_end();
    let upper = stem.to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    let mut chars = stem.chars();
    let prefix: String = chars
        .by_ref()
        .take(3)
        .collect::<String>()
        .to_ascii_uppercase();
    let tail: Vec<char> = chars.collect();
    (prefix == "COM" || prefix == "LPT")
        && tail.len() == 1
        && (tail[0].is_ascii_digit() || matches!(tail[0], '¹' | '²' | '³'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn windows_key_text_follows_the_documented_rule() {
        assert_eq!(
            endpoint_key_text(Path::new(r"C:\Users\Ada\AppData\Local\ai.d1v\local\")),
            r"c:\users\ada\appdata\local\ai.d1v\local"
        );
        assert_eq!(endpoint_key_text(Path::new("C:/X/./y/../Z")), r"c:\x\z");
        assert_eq!(endpoint_key_text(Path::new(r"C:\")), r"c:\");
        // Fixed vector, so another implementation (the Windows app) can check itself:
        // SHA-256("c:\users\ada\appdata\local\ai.d1v\local"), first 16 bytes.
        let paths = Paths::new(r"C:\Users\Ada\AppData\Local\ai.d1v\local");
        assert_eq!(
            paths.endpoint(),
            PathBuf::from(r"\\.\pipe\d1vd-ba88e30de3d9a8469d0cd331594e44c3")
        );
        assert_eq!(
            endpoint_key(Path::new(r"c:/users/ada/appdata/local/ai.d1v/local/")),
            "ba88e30de3d9a8469d0cd331594e44c3"
        );
        assert_ne!(
            endpoint_key(Path::new(r"C:\a")),
            endpoint_key(Path::new(r"C:\b"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn unix_endpoint_is_the_socket() {
        let paths = Paths::new("/x");
        assert_eq!(paths.endpoint(), PathBuf::from("/x/run/d1vd.sock"));
    }
}

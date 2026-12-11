use std::path::PathBuf;

/// Where the daemon keeps its files. Everything lives under one root so a test can
/// point the whole daemon at a temporary directory.
#[derive(Debug, Clone)]
pub struct Paths {
    pub root: PathBuf,
}

impl Paths {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// `$D1V_LOCAL_HOME`, else `~/Library/Application Support/ai.d1v/local` on macOS
    /// and `~/.d1v/local` elsewhere.
    pub fn default_root() -> PathBuf {
        if let Some(root) = std::env::var_os("D1V_LOCAL_HOME") {
            return PathBuf::from(root);
        }
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        if cfg!(target_os = "macos") {
            home.join("Library/Application Support/ai.d1v/local")
        } else {
            home.join(".d1v/local")
        }
    }

    pub fn database(&self) -> PathBuf {
        self.root.join("d1vd.sqlite")
    }

    /// The Unix socket clients connect to. Mode 0600.
    pub fn socket(&self) -> PathBuf {
        self.root.join("run/d1vd.sock")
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

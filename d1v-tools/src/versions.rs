//! Read-before-write bookkeeping (spec 4.3): the version token of every file a session
//! has read or written, so a write can tell that the file changed underneath it.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Mutex,
};

use crate::fsx;

/// Per session: resolved path → version token at the last read or write.
#[derive(Debug, Default)]
pub struct FileVersions {
    inner: Mutex<HashMap<String, HashMap<PathBuf, String>>>,
}

/// Why a write to an existing file may not go ahead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Guard {
    /// The session never read the file.
    NotObserved,
    /// The file changed since the session read it.
    Stale,
}

impl FileVersions {
    pub fn observe(&self, session_id: &str, path: &Path, token: String) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        inner
            .entry(session_id.to_string())
            .or_default()
            .insert(path.to_path_buf(), token);
    }

    /// Records the file's current token, or forgets it when the file is gone.
    pub fn refresh(&self, session_id: &str, path: &Path) {
        match fsx::version_token(path) {
            Some(token) => self.observe(session_id, path, token),
            None => self.forget(session_id, path),
        }
    }

    pub fn get(&self, session_id: &str, path: &Path) -> Option<String> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        inner.get(session_id)?.get(path).cloned()
    }

    pub fn forget(&self, session_id: &str, path: &Path) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(files) = inner.get_mut(session_id) {
            files.remove(path);
        }
    }

    pub fn clear_session(&self, session_id: &str) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        inner.remove(session_id);
    }

    /// Checks that an existing file at `path` was read in this session and has not
    /// changed since.
    pub fn check(&self, session_id: &str, path: &Path) -> Result<(), Guard> {
        let Some(seen) = self.get(session_id, path) else {
            return Err(Guard::NotObserved);
        };
        match fsx::version_token(path) {
            Some(now) if now == seen => Ok(()),
            _ => Err(Guard::Stale),
        }
    }

    /// [`FileVersions::check`] with the model-facing text of spec 4.3.
    pub fn check_message(&self, session_id: &str, path: &Path, verb: &str) -> Result<(), String> {
        self.check(session_id, path)
            .map_err(|guard| guard_message(&guard, path, verb))
    }
}

pub fn guard_message(guard: &Guard, path: &Path, verb: &str) -> String {
    let shown = fsx::display(path);
    match guard {
        Guard::NotObserved => format!(
            "FS_NOT_OBSERVED: cannot {verb} \"{shown}\": file has not been read — read the file, then retry"
        ),
        Guard::Stale => format!(
            "FS_STALE_VERSION: cannot {verb} \"{shown}\": file changed since it was read — re-read the file, then retry"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_per_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "one").unwrap();
        let versions = FileVersions::default();
        assert_eq!(versions.check("s1", &path), Err(Guard::NotObserved));
        versions.refresh("s1", &path);
        assert_eq!(versions.check("s1", &path), Ok(()));
        assert_eq!(versions.check("s2", &path), Err(Guard::NotObserved));
        std::thread::sleep(std::time::Duration::from_millis(5));
        std::fs::write(&path, "two!").unwrap();
        assert_eq!(versions.check("s1", &path), Err(Guard::Stale));
        let text = versions.check_message("s1", &path, "edit").unwrap_err();
        assert!(text.starts_with("FS_STALE_VERSION"), "{text}");
        versions.clear_session("s1");
        assert_eq!(versions.check("s1", &path), Err(Guard::NotObserved));
    }
}

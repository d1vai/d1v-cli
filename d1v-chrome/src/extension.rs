//! The extension built into the binary, for loading it unpacked until it is in the
//! Web Store.

use std::{
    fs,
    hash::{DefaultHasher, Hash, Hasher},
    io,
    path::Path,
};

use crate::manifest::write_atomic;

/// Every file of `extension/` as (path with `/`, content); listed by `build.rs`.
pub const FILES: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/extension_files.rs"));

/// Writes the extension into `dir`, which is D1V's own: what an older version left
/// there is removed.
pub fn unpack(dir: &Path) -> io::Result<()> {
    for (name, content) in FILES {
        let path = dir.join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        // Left alone when unchanged: Chrome may have it loaded.
        if fs::read(&path).ok().as_deref() != Some(*content) {
            write_atomic(&path, content)?;
        }
    }
    prune(dir, "")
}

/// Brings an unpacked copy in `dir` up to date after D1V was updated, and names the
/// files it now holds. `None` when nothing was unpacked there or writing failed.
pub fn refresh(dir: &Path) -> Option<String> {
    if !dir.join("manifest.json").is_file() {
        return None;
    }
    if let Err(error) = unpack(dir) {
        tracing::warn!(%error, "the unpacked extension could not be updated");
        return None;
    }
    let mut hasher = DefaultHasher::new();
    FILES.hash(&mut hasher);
    Some(format!("{:016x}", hasher.finish()))
}

fn prune(dir: &Path, prefix: &str) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
        if entry.file_type()?.is_dir() {
            let inside = format!("{name}/");
            if FILES.iter().any(|(file, _)| file.starts_with(&inside)) {
                prune(&entry.path(), &inside)?;
            } else {
                fs::remove_dir_all(entry.path())?;
            }
        } else if !FILES.iter().any(|(file, _)| *file == name) {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpacks_the_whole_extension_and_drops_what_is_no_longer_in_it() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("extension");
        fs::create_dir_all(dir.join("old")).unwrap();
        fs::write(dir.join("old/gone.js"), "x").unwrap();
        fs::write(dir.join("gone.js"), "x").unwrap();
        unpack(&dir).unwrap();
        unpack(&dir).unwrap();
        assert!(!dir.join("old").exists() && !dir.join("gone.js").exists());
        let manifest = fs::read(dir.join("manifest.json")).unwrap();
        assert_eq!(manifest, include_bytes!("../extension/manifest.json"));
        assert!(dir.join("_locales/en/messages.json").is_file());
    }

    #[test]
    fn refreshes_only_a_copy_that_was_unpacked_before() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("extension");
        assert_eq!(refresh(&dir), None);
        assert!(!dir.exists());
        unpack(&dir).unwrap();
        fs::write(dir.join("background.js"), "older").unwrap();
        let build = refresh(&dir).unwrap();
        assert_eq!(
            fs::read(dir.join("background.js")).unwrap(),
            include_bytes!("../extension/background.js")
        );
        assert_eq!(refresh(&dir), Some(build));
    }
}

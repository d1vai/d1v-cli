//! `chrome.status` and `chrome.connect`: one-click setup of the D1V extension.

use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};

use d1v_chrome::{
    extension,
    manifest::{self, InstallOptions},
};
use d1v_core::{CoreError, Result};
use d1v_proto::{ChromeBrowser, ChromeStatus};

/// The provider the bridge registers as.
pub use d1v_chrome::tools::PROVIDER;

/// The extension's Web Store page. Not published yet: set it, and add the id the store
/// assigns to the allowed ids (see `d1v-chrome/README.md`).
const STORE_URL: Option<&str> = None;

/// One `connect` at a time: they write the same files.
static WRITING: Mutex<()> = Mutex::new(());

pub struct Chrome {
    /// The user's home, where browsers keep their data.
    home: PathBuf,
    /// The daemon's own root.
    local_home: PathBuf,
}

impl Chrome {
    pub fn new(home: PathBuf, local_home: PathBuf) -> Self {
        Self { home, local_home }
    }

    fn dir(&self) -> PathBuf {
        self.local_home.join("chrome")
    }

    pub fn status(&self, connected: Vec<String>) -> ChromeStatus {
        let browsers = manifest::status(&self.home)
            .into_iter()
            .map(|entry| ChromeBrowser {
                id: entry.browser,
                name: entry.name,
                installed: entry.detected,
                registered: entry.ok,
            })
            .collect();
        let unpacked = self.dir().join("extension");
        let extension_path = (STORE_URL.is_none() && unpacked.join("manifest.json").is_file())
            .then(|| unpacked.to_string_lossy().into_owned());
        ChromeStatus {
            browsers,
            connected,
            store_url: STORE_URL.map(str::to_string),
            extension_path,
        }
    }

    /// Registers this program as the native messaging host of `browser`, or of every
    /// installed one, and writes the extension out while there is no store page.
    pub fn connect(&self, browser: Option<&str>) -> Result<()> {
        if let Some(id) = browser
            && !manifest::browsers().iter().any(|known| known.id == id)
        {
            return Err(CoreError::Invalid(format!("unknown browser \"{id}\"")));
        }
        let (program, host_args) = program()?;
        let _writing = WRITING.lock().unwrap_or_else(|e| e.into_inner());
        manifest::install(&InstallOptions {
            home: self.home.clone(),
            launcher_dir: self.dir(),
            program,
            host_args,
            local_home: self.local_home.clone(),
            extra_ids: manifest::extra_ids_from_env(),
            all: false,
            only: browser.map(str::to_string),
        })?;
        if STORE_URL.is_none() {
            extension::unpack(&self.dir().join("extension"))?;
        }
        Ok(())
    }
}

/// This program and the arguments that make it the bridge.
fn program() -> Result<(PathBuf, &'static [&'static str])> {
    let path = std::env::current_exe()?;
    match path.file_stem().and_then(|stem| stem.to_str()) {
        Some("d1vd") if Path::is_file(&path) => Ok((path, manifest::D1VD_HOST_ARGS)),
        // `d1v daemon run`.
        Some("d1v") if Path::is_file(&path) => Ok((path, manifest::D1V_HOST_ARGS)),
        _ => Err(CoreError::Unavailable(format!(
            "{} cannot be started as the browser bridge; restart D1V",
            path.display()
        ))),
    }
}

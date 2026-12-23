//! The process Chrome starts as the native messaging host: `d1v daemon chrome-bridge`
//! and `d1vd --chrome-bridge`.

use std::path::{Path, PathBuf};

use d1v_core::Paths;
use tracing::instrument::WithSubscriber;

use crate::{BridgeConfig, extension, manifest};

/// The user's home, where browsers keep their data.
pub fn home_dir() -> Option<PathBuf> {
    let variable = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(variable)
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

/// Runs the bridge for the extension Chrome names in `origin`, then ends the process.
///
/// Chrome reads stdout as native messaging frames, so nothing else may go there: logs
/// go to `<local home>/logs/chrome-bridge.log`, and the process exits here instead of
/// returning an error that the caller would print.
pub async fn serve(origin: Option<String>) -> ! {
    let paths = Paths::new(Paths::default_root());
    let dispatch = bridge_log(&paths.logs());
    let extra_ids = manifest::extra_ids_from_env();
    let origin = origin.unwrap_or_default();
    let code = async {
        if !manifest::origin_allowed(&origin, &extra_ids) {
            tracing::error!(%origin, "refused: not the D1V extension");
            return 2;
        }
        tracing::info!(%origin, version = env!("CARGO_PKG_VERSION"), "chrome bridge starting");
        let mut config = BridgeConfig::new(paths.endpoint());
        config.extension_build = extension::refresh(&paths.root.join("chrome").join("extension"));
        if let Some(home) = home_dir() {
            config.browsers = manifest::browser_states(&home);
        }
        match crate::run_stdio(config).await {
            Ok(()) => 0,
            Err(error) => {
                tracing::error!(%error, "chrome bridge failed");
                1
            }
        }
    }
    .with_subscriber(dispatch)
    .await;
    std::process::exit(code);
}

/// A file-only subscriber for the bridge; rotated once past 5 MiB.
fn bridge_log(dir: &Path) -> tracing::Dispatch {
    use tracing_subscriber::{EnvFilter, fmt};

    let path = dir.join("chrome-bridge.log");
    let file = std::fs::create_dir_all(dir).ok().and_then(|()| {
        if std::fs::metadata(&path).is_ok_and(|meta| meta.len() > 5 * 1024 * 1024) {
            let _ = std::fs::rename(&path, dir.join("chrome-bridge.log.1"));
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .ok()
    });
    let filter =
        EnvFilter::try_from_env("D1V_CHROME_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    match file {
        Some(file) => fmt()
            .with_writer(std::sync::Mutex::new(file))
            .with_ansi(false)
            .with_env_filter(filter)
            .finish()
            .into(),
        None => tracing::Dispatch::none(),
    }
}

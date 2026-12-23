//! The native messaging host manifest that tells Chrome (and other Chromium browsers)
//! how to start the bridge, and the origin check the bridge runs when started.

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    io,
    path::{Path, PathBuf},
};

use serde::Serialize;
use serde_json::{Value, json};

/// Native messaging host name; also the manifest file stem.
pub const HOST_NAME: &str = "ai.d1v.chrome_bridge";
/// Id of the D1V extension, fixed by the public `key` in `extension/manifest.json`.
pub const EXTENSION_ID: &str = "pmgjgahooincifekbjadabibajipjdnc";
/// The id the Chrome Web Store assigned to the listing.
pub const STORE_EXTENSION_ID: &str = "hnjgaboolhoifmjdjdldidpnfhhocdbm";
/// Extra extension ids the launcher allows (comma separated), for development builds.
pub const EXTRA_IDS_ENV: &str = "D1V_CHROME_EXTENSION_IDS";
/// How `d1v` is started as the bridge.
pub const D1V_HOST_ARGS: &[&str] = &["daemon", "chrome-bridge"];
/// How `d1vd` is started as the bridge.
pub const D1VD_HOST_ARGS: &[&str] = &["--chrome-bridge"];

/// A Chromium-based browser and where it keeps per-user data, relative to `$HOME`.
#[derive(Debug, Clone, Copy)]
pub struct Browser {
    pub id: &'static str,
    pub name: &'static str,
    pub data_dir: &'static str,
}

#[cfg(target_os = "macos")]
const BROWSERS: &[Browser] = &[
    Browser {
        id: "chrome",
        name: "Google Chrome",
        data_dir: "Library/Application Support/Google/Chrome",
    },
    Browser {
        id: "chrome-beta",
        name: "Google Chrome Beta",
        data_dir: "Library/Application Support/Google/Chrome Beta",
    },
    Browser {
        id: "chrome-dev",
        name: "Google Chrome Dev",
        data_dir: "Library/Application Support/Google/Chrome Dev",
    },
    Browser {
        id: "chrome-canary",
        name: "Google Chrome Canary",
        data_dir: "Library/Application Support/Google/Chrome Canary",
    },
    Browser {
        id: "chromium",
        name: "Chromium",
        data_dir: "Library/Application Support/Chromium",
    },
    Browser {
        id: "edge",
        name: "Microsoft Edge",
        data_dir: "Library/Application Support/Microsoft Edge",
    },
    Browser {
        id: "edge-beta",
        name: "Microsoft Edge Beta",
        data_dir: "Library/Application Support/Microsoft Edge Beta",
    },
    Browser {
        id: "edge-dev",
        name: "Microsoft Edge Dev",
        data_dir: "Library/Application Support/Microsoft Edge Dev",
    },
    Browser {
        id: "brave",
        name: "Brave",
        data_dir: "Library/Application Support/BraveSoftware/Brave-Browser",
    },
    Browser {
        id: "arc",
        name: "Arc",
        data_dir: "Library/Application Support/Arc/User Data",
    },
];

/// Windows: Chrome's channels share one registry key (`Software\Google\Chrome`), as
/// do Edge's, so there is one entry per key, detected by its stable channel's data.
#[cfg(windows)]
const BROWSERS: &[Browser] = &[
    Browser {
        id: "chrome",
        name: "Google Chrome",
        data_dir: r"AppData\Local\Google\Chrome\User Data",
    },
    Browser {
        id: "chromium",
        name: "Chromium",
        data_dir: r"AppData\Local\Chromium\User Data",
    },
    Browser {
        id: "edge",
        name: "Microsoft Edge",
        data_dir: r"AppData\Local\Microsoft\Edge\User Data",
    },
    Browser {
        id: "brave",
        name: "Brave",
        data_dir: r"AppData\Local\BraveSoftware\Brave-Browser\User Data",
    },
];

#[cfg(not(any(target_os = "macos", windows)))]
const BROWSERS: &[Browser] = &[
    Browser {
        id: "chrome",
        name: "Google Chrome",
        data_dir: ".config/google-chrome",
    },
    Browser {
        id: "chrome-beta",
        name: "Google Chrome Beta",
        data_dir: ".config/google-chrome-beta",
    },
    Browser {
        id: "chrome-dev",
        name: "Google Chrome Dev",
        data_dir: ".config/google-chrome-unstable",
    },
    Browser {
        id: "chromium",
        name: "Chromium",
        data_dir: ".config/chromium",
    },
    Browser {
        id: "edge",
        name: "Microsoft Edge",
        data_dir: ".config/microsoft-edge",
    },
    Browser {
        id: "edge-beta",
        name: "Microsoft Edge Beta",
        data_dir: ".config/microsoft-edge-beta",
    },
    Browser {
        id: "edge-dev",
        name: "Microsoft Edge Dev",
        data_dir: ".config/microsoft-edge-dev",
    },
    Browser {
        id: "brave",
        name: "Brave",
        data_dir: ".config/BraveSoftware/Brave-Browser",
    },
];

pub fn browsers() -> &'static [Browser] {
    BROWSERS
}

impl Browser {
    pub fn manifest_path(&self, home: &Path) -> PathBuf {
        home.join(self.data_dir)
            .join("NativeMessagingHosts")
            .join(format!("{HOST_NAME}.json"))
    }

    /// The browser has been run by this user at least once.
    pub fn detected(&self, home: &Path) -> bool {
        home.join(self.data_dir).is_dir()
    }
}

/// What `install` needs to know.
#[derive(Debug, Clone)]
pub struct InstallOptions {
    /// `$HOME`.
    pub home: PathBuf,
    /// Where the launcher script goes (`<local home>/chrome`).
    pub launcher_dir: PathBuf,
    /// The binary the launcher runs, `d1v` or `d1vd`.
    pub program: PathBuf,
    /// What makes it the bridge: [`D1V_HOST_ARGS`] or [`D1VD_HOST_ARGS`].
    pub host_args: &'static [&'static str],
    /// The daemon's local home, baked into the launcher so the bridge finds the socket.
    pub local_home: PathBuf,
    /// Extension ids allowed in addition to [`EXTENSION_ID`].
    pub extra_ids: Vec<String>,
    /// Install for every known browser, even ones that look unused.
    pub all: bool,
    /// Install for this browser only ([`Browser::id`]), whether or not it looks used.
    pub only: Option<String>,
}

/// One browser's state, for `install`, `uninstall` and `status`.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct BrowserStatus {
    pub browser: String,
    pub name: String,
    pub manifest: PathBuf,
    /// The browser's data directory exists.
    pub detected: bool,
    /// The manifest file exists.
    pub installed: bool,
    /// The manifest points at an existing launcher and allows the D1V extension.
    pub ok: bool,
    /// What this command did: `installed`, `skipped`, `removed`, `absent`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

pub fn launcher_path(launcher_dir: &Path) -> PathBuf {
    if cfg!(windows) {
        launcher_dir.join("chrome-bridge.cmd")
    } else {
        launcher_dir.join("chrome-bridge")
    }
}

/// Wraps `s` in single quotes for `sh`.
#[cfg(not(windows))]
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Windows: a batch file Chrome runs through `cmd.exe`. `%` is doubled so a path
/// that contains one is not expanded; paths cannot contain `"`.
#[cfg(windows)]
pub fn launcher_script(
    program: &Path,
    host_args: &[&str],
    local_home: &Path,
    extra_ids: &[String],
) -> String {
    let escape = |path: &Path| path.to_string_lossy().replace('%', "%%");
    let mut script = String::from(
        "@echo off\r\nrem Started by Chrome for the D1V extension. Written by D1V.\r\n",
    );
    script.push_str(&format!(
        "set \"D1V_LOCAL_HOME={}\"\r\n",
        escape(local_home)
    ));
    if !extra_ids.is_empty() {
        script.push_str(&format!(
            "set \"{EXTRA_IDS_ENV}={}\"\r\n",
            extra_ids.join(",")
        ));
    }
    script.push_str(&format!(
        "\"{}\" {} %*\r\n",
        escape(program),
        host_args.join(" ")
    ));
    script
}

/// Chrome cannot pass arguments to a host, so the manifest points at this script.
#[cfg(not(windows))]
pub fn launcher_script(
    program: &Path,
    host_args: &[&str],
    local_home: &Path,
    extra_ids: &[String],
) -> String {
    let mut script =
        String::from("#!/bin/sh\n# Started by Chrome for the D1V extension. Written by D1V.\n");
    script.push_str(&format!(
        "D1V_LOCAL_HOME={}\nexport D1V_LOCAL_HOME\n",
        shell_quote(&local_home.to_string_lossy())
    ));
    if !extra_ids.is_empty() {
        script.push_str(&format!(
            "{EXTRA_IDS_ENV}={}\nexport {EXTRA_IDS_ENV}\n",
            shell_quote(&extra_ids.join(","))
        ));
    }
    script.push_str(&format!(
        "exec {} {} \"$@\"\n",
        shell_quote(&program.to_string_lossy()),
        host_args.join(" ")
    ));
    script
}

pub fn allowed_origins(extra_ids: &[String]) -> Vec<String> {
    [EXTENSION_ID, STORE_EXTENSION_ID]
        .map(str::to_string)
        .into_iter()
        .chain(extra_ids.iter().cloned())
        .map(|id| format!("chrome-extension://{id}/"))
        .collect()
}

pub fn host_manifest(launcher: &Path, extra_ids: &[String]) -> Value {
    json!({
        "name": HOST_NAME,
        "description": "D1V browser bridge: lets the local D1V agent use this browser through the D1V extension",
        "path": launcher,
        "type": "stdio",
        "allowed_origins": allowed_origins(extra_ids),
    })
}

/// A Chrome extension id: 32 letters a–p.
pub fn valid_extension_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| (b'a'..=b'p').contains(&b))
}

/// Chrome passes the caller's origin (`chrome-extension://<id>/`) as the first argument.
pub fn origin_allowed(origin: &str, extra_ids: &[String]) -> bool {
    let Some(rest) = origin.strip_prefix("chrome-extension://") else {
        return false;
    };
    let id = rest.strip_suffix('/').unwrap_or(rest);
    valid_extension_id(id)
        && (id == EXTENSION_ID
            || id == STORE_EXTENSION_ID
            || extra_ids.iter().any(|extra| extra == id))
}

/// Extra ids from [`EXTRA_IDS_ENV`].
pub fn extra_ids_from_env() -> Vec<String> {
    std::env::var(EXTRA_IDS_ENV)
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|id| valid_extension_id(id))
        .map(str::to_string)
        .collect()
}

fn check(browser: &Browser, home: &Path) -> BrowserStatus {
    let manifest = browser.manifest_path(home);
    // Windows: Chrome looks the manifest up in the registry, not in the folder.
    #[cfg(windows)]
    let registered = registry::get(&registry::key(browser, home))
        .is_some_and(|value| PathBuf::from(value) == manifest);
    #[cfg(not(windows))]
    let registered = true;
    let installed = manifest.is_file() && registered;
    let mut problem = None;
    let mut ok = false;
    if installed {
        match std::fs::read(&manifest)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        {
            None => problem = Some("the manifest is not valid JSON".to_string()),
            Some(value) => {
                let path = value["path"].as_str().map(PathBuf::from);
                let allows = value["allowed_origins"].as_array().is_some_and(|list| {
                    list.iter()
                        .any(|o| o == &json!(format!("chrome-extension://{EXTENSION_ID}/")))
                });
                match path {
                    Some(path) if !path.is_file() => {
                        problem = Some(format!("the launcher {} is missing", path.display()))
                    }
                    None => problem = Some("the manifest has no path".to_string()),
                    Some(_) if !allows => {
                        problem = Some("the manifest does not allow the D1V extension".to_string())
                    }
                    Some(_) => ok = true,
                }
            }
        }
    }
    BrowserStatus {
        browser: browser.id.to_string(),
        name: browser.name.to_string(),
        manifest,
        detected: browser.detected(home),
        installed,
        ok,
        action: None,
        problem,
    }
}

/// Per-browser state, for every known browser.
pub fn status(home: &Path) -> Vec<BrowserStatus> {
    browsers()
        .iter()
        .map(|browser| check(browser, home))
        .collect()
}

/// The short per-browser state the bridge hands the extension's settings page.
pub fn browser_states(home: &Path) -> Vec<crate::protocol::BrowserState> {
    status(home)
        .into_iter()
        .map(|entry| crate::protocol::BrowserState {
            browser: entry.browser,
            name: entry.name,
            detected: entry.detected,
            installed: entry.installed,
            ok: entry.ok,
        })
        .collect()
}

/// Writes the launcher and a manifest for each detected browser (or every browser
/// with `all`).
pub fn install(options: &InstallOptions) -> io::Result<Vec<BrowserStatus>> {
    for id in &options.extra_ids {
        if !valid_extension_id(id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{id} is not a Chrome extension id (32 letters a-p)"),
            ));
        }
    }
    std::fs::create_dir_all(&options.launcher_dir)?;
    let launcher = launcher_path(&options.launcher_dir);
    let script = launcher_script(
        &options.program,
        options.host_args,
        &options.local_home,
        &options.extra_ids,
    );
    write_atomic(&launcher, script.as_bytes())?;
    #[cfg(unix)]
    std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755))?;

    let manifest = serde_json::to_vec_pretty(&host_manifest(&launcher, &options.extra_ids))
        .map_err(io::Error::other)?;
    let mut report = Vec::new();
    for browser in browsers() {
        let wanted = match &options.only {
            Some(only) => browser.id == only,
            None => options.all || browser.detected(&options.home),
        };
        let action = if wanted {
            let path = browser.manifest_path(&options.home);
            std::fs::create_dir_all(path.parent().expect("manifest has a parent"))?;
            write_atomic(&path, &manifest)?;
            #[cfg(windows)]
            registry::set(&registry::key(browser, &options.home), &path)?;
            "installed"
        } else {
            "skipped"
        };
        let mut entry = check(browser, &options.home);
        entry.action = Some(action.to_string());
        report.push(entry);
    }
    Ok(report)
}

/// Removes every manifest this host wrote, and the launcher.
pub fn uninstall(home: &Path, launcher_dir: &Path) -> io::Result<Vec<BrowserStatus>> {
    let mut report = Vec::new();
    for browser in browsers() {
        let path = browser.manifest_path(home);
        #[cfg(windows)]
        registry::delete(&registry::key(browser, home))?;
        let action = match std::fs::remove_file(&path) {
            Ok(()) => "removed",
            Err(error) if error.kind() == io::ErrorKind::NotFound => "absent",
            Err(error) => return Err(error),
        };
        let mut entry = check(browser, home);
        entry.action = Some(action.to_string());
        report.push(entry);
    }
    match std::fs::remove_file(launcher_path(launcher_dir)) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    Ok(report)
}

/// `HKCU\<key>` default value = the manifest path, as Chrome and Edge read it on
/// Windows. A `home` other than the user's profile (a test's) registers under
/// `HKCU\Software\ai.d1v\test-hosts\<hash>\…` instead, so tests never touch a
/// browser's keys.
#[cfg(windows)]
mod registry {
    use std::{ffi::OsStr, io, os::windows::ffi::OsStrExt, path::Path};

    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteTreeW, RegGetValueW, RegSetKeyValueW,
    };

    use super::{Browser, HOST_NAME};

    fn wide(text: &OsStr) -> Vec<u16> {
        text.encode_wide().chain(std::iter::once(0)).collect()
    }

    pub fn key(browser: &Browser, home: &Path) -> String {
        let vendor = match browser.id {
            "chromium" => r"Software\Chromium",
            "edge" => r"Software\Microsoft\Edge",
            "brave" => r"Software\BraveSoftware\Brave-Browser",
            _ => r"Software\Google\Chrome",
        };
        let real_home = std::env::var_os("USERPROFILE").map(std::path::PathBuf::from);
        let prefix = if real_home.as_deref() == Some(home) {
            String::new()
        } else {
            let mut hash = 0xcbf29ce484222325u64;
            for byte in home.to_string_lossy().to_ascii_lowercase().bytes() {
                hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
            }
            format!(r"Software\ai.d1v\test-hosts\{hash:016x}\")
        };
        format!(r"{prefix}{vendor}\NativeMessagingHosts\{HOST_NAME}")
    }

    pub fn set(key: &str, manifest: &Path) -> io::Result<()> {
        let key = wide(OsStr::new(key));
        let value = wide(manifest.as_os_str());
        // SAFETY: NUL-terminated key and value; `cbData` counts the NUL as REG_SZ wants.
        let rc = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                std::ptr::null(),
                REG_SZ,
                value.as_ptr().cast(),
                (value.len() * 2) as u32,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(rc as i32))
        }
    }

    pub fn get(key: &str) -> Option<String> {
        let key = wide(OsStr::new(key));
        let mut buf = vec![0u16; 1024];
        let mut bytes = (buf.len() * 2) as u32;
        // SAFETY: `buf` has `bytes` writable bytes; the call NUL-terminates REG_SZ.
        let rc = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                std::ptr::null(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        if rc != 0 {
            return None;
        }
        let len = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..len]))
    }

    pub fn delete(key: &str) -> io::Result<()> {
        let key = wide(OsStr::new(key));
        // SAFETY: a NUL-terminated key under HKCU.
        let rc = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, key.as_ptr()) };
        // ERROR_FILE_NOT_FOUND: nothing was registered.
        if rc == 0 || rc == 2 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(rc as i32))
        }
    }
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(home: &Path, all: bool) -> InstallOptions {
        InstallOptions {
            home: home.to_path_buf(),
            launcher_dir: home.join("local dir/chrome"),
            program: PathBuf::from("/opt/it's d1v/bin/d1v"),
            host_args: D1V_HOST_ARGS,
            local_home: home.join("local dir"),
            extra_ids: vec![],
            all,
            only: None,
        }
    }

    #[test]
    fn installs_only_for_detected_browsers_and_uninstalls_cleanly() {
        let home = tempfile::tempdir().unwrap();
        let chrome = &browsers()[0];
        std::fs::create_dir_all(home.path().join(chrome.data_dir)).unwrap();

        let report = install(&options(home.path(), false)).unwrap();
        let chrome_entry = report
            .iter()
            .find(|entry| entry.browser == "chrome")
            .unwrap();
        assert_eq!(chrome_entry.action.as_deref(), Some("installed"));
        assert!(chrome_entry.ok, "{chrome_entry:?}");
        let skipped = report
            .iter()
            .filter(|entry| entry.action.as_deref() == Some("skipped"));
        assert_eq!(skipped.count(), browsers().len() - 1);
        // No stray directories for browsers the user does not have.
        assert!(!home.path().join(browsers()[1].data_dir).exists());

        let manifest: Value =
            serde_json::from_slice(&std::fs::read(chrome.manifest_path(home.path())).unwrap())
                .unwrap();
        assert_eq!(manifest["name"], HOST_NAME);
        assert_eq!(manifest["type"], "stdio");
        assert_eq!(
            manifest["allowed_origins"],
            json!([
                format!("chrome-extension://{EXTENSION_ID}/"),
                format!("chrome-extension://{STORE_EXTENSION_ID}/")
            ])
        );
        let launcher = PathBuf::from(manifest["path"].as_str().unwrap());
        assert!(launcher.is_absolute());
        #[cfg(unix)]
        {
            let mode = std::fs::metadata(&launcher).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755);
            let script = std::fs::read_to_string(&launcher).unwrap();
            assert!(script.contains(r"exec '/opt/it'\''s d1v/bin/d1v' daemon chrome-bridge"));
        }
        #[cfg(windows)]
        {
            let script = std::fs::read_to_string(&launcher).unwrap();
            assert!(
                script.contains("\"/opt/it's d1v/bin/d1v\" daemon chrome-bridge %*\r\n"),
                "{script}"
            );
            assert_eq!(
                registry::get(&registry::key(chrome, home.path())),
                Some(
                    chrome
                        .manifest_path(home.path())
                        .to_string_lossy()
                        .into_owned()
                )
            );
        }

        let report = uninstall(home.path(), &home.path().join("local dir/chrome")).unwrap();
        assert_eq!(
            report
                .iter()
                .find(|e| e.browser == "chrome")
                .unwrap()
                .action
                .as_deref(),
            Some("removed")
        );
        assert!(!chrome.manifest_path(home.path()).exists());
        assert!(!launcher.exists());
        assert!(status(home.path()).iter().all(|entry| !entry.installed));
    }

    #[test]
    fn all_installs_everywhere_and_status_notices_a_missing_launcher() {
        let home = tempfile::tempdir().unwrap();
        let options = options(home.path(), true);
        install(&options).unwrap();
        assert!(
            status(home.path())
                .iter()
                .all(|entry| entry.installed && entry.ok)
        );
        std::fs::remove_file(launcher_path(&options.launcher_dir)).unwrap();
        let after = status(home.path());
        assert!(after.iter().all(|entry| entry.installed && !entry.ok));
        assert!(after[0].problem.as_deref().unwrap().contains("missing"));
    }

    #[test]
    fn one_browser_can_be_chosen_and_d1vd_is_started_with_its_flag() {
        let home = tempfile::tempdir().unwrap();
        let mut options = options(home.path(), false);
        options.only = Some("edge".into());
        options.program = PathBuf::from("/Applications/D1V.app/Contents/Helpers/d1vd");
        options.host_args = D1VD_HOST_ARGS;
        let report = install(&options).unwrap();
        let installed: Vec<&str> = report
            .iter()
            .filter(|entry| entry.action.as_deref() == Some("installed"))
            .map(|entry| entry.browser.as_str())
            .collect();
        assert_eq!(installed, ["edge"]);
        let script = std::fs::read_to_string(launcher_path(&options.launcher_dir)).unwrap();
        assert!(script.contains("/d1vd"), "{script}");
        assert!(script.contains(" --chrome-bridge "), "{script}");
    }

    #[test]
    fn extra_ids_are_validated_and_allowed() {
        let home = tempfile::tempdir().unwrap();
        let mut bad = options(home.path(), true);
        bad.extra_ids = vec!["not-an-id".into()];
        assert!(install(&bad).is_err());

        let extra = "abcdefghijklmnopabcdefghijklmnop".to_string();
        let mut good = options(home.path(), true);
        good.extra_ids = vec![extra.clone()];
        install(&good).unwrap();
        let manifest: Value = serde_json::from_slice(
            &std::fs::read(browsers()[0].manifest_path(home.path())).unwrap(),
        )
        .unwrap();
        assert_eq!(manifest["allowed_origins"].as_array().unwrap().len(), 3);
        let script = std::fs::read_to_string(launcher_path(&good.launcher_dir)).unwrap();
        #[cfg(not(windows))]
        assert!(script.contains(&format!("{EXTRA_IDS_ENV}='{extra}'")));
        #[cfg(windows)]
        assert!(script.contains(&format!("set \"{EXTRA_IDS_ENV}={extra}\"")));
    }

    #[test]
    fn the_extension_key_gives_the_pinned_id_and_asks_for_sites_at_runtime() {
        use base64::Engine;
        use sha2::Digest;

        let manifest: Value =
            serde_json::from_str(include_str!("../extension/manifest.json")).unwrap();
        let der = base64::engine::general_purpose::STANDARD
            .decode(manifest["key"].as_str().unwrap())
            .unwrap();
        let hash = sha2::Sha256::digest(&der);
        let id: String = hash[..16]
            .iter()
            .flat_map(|byte| [byte >> 4, byte & 0xf])
            .map(|nibble| (b'a' + nibble) as char)
            .collect();
        assert_eq!(id, EXTENSION_ID);

        assert_eq!(manifest["manifest_version"], 3);
        let permissions: Vec<&str> = manifest["permissions"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        for needed in [
            "nativeMessaging",
            "tabs",
            "tabGroups",
            "scripting",
            "debugger",
            "activeTab",
        ] {
            assert!(permissions.contains(&needed), "{needed}");
        }
        assert_eq!(
            manifest["host_permissions"],
            json!(["http://*/*", "https://*/*"]),
            "web pages, not files or other schemes"
        );
        assert!(!include_str!("../extension/manifest.json").contains("<all_urls>"));
    }

    #[test]
    fn the_toolbar_icon_opens_the_side_panel_and_settings_have_a_page() {
        let manifest: Value =
            serde_json::from_str(include_str!("../extension/manifest.json")).unwrap();
        assert!(manifest["action"].get("default_popup").is_none());
        assert_eq!(manifest["side_panel"]["default_path"], "panel.html");
        assert_eq!(manifest["options_ui"]["page"], "options.html");
        assert!(
            manifest["permissions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p == "sidePanel")
        );
        // Names come from _locales, English by default.
        assert_eq!(manifest["default_locale"], "en");
        assert_eq!(manifest["name"], "__MSG_extName__");
        let english: Value =
            serde_json::from_str(include_str!("../extension/_locales/en/messages.json")).unwrap();
        assert!(english["extName"]["message"].is_string());
        assert!(english["extDescription"]["message"].is_string());
    }

    #[test]
    fn only_the_d1v_extension_origin_is_accepted() {
        assert!(origin_allowed(
            &format!("chrome-extension://{EXTENSION_ID}/"),
            &[]
        ));
        assert!(origin_allowed(
            &format!("chrome-extension://{EXTENSION_ID}"),
            &[]
        ));
        assert!(!origin_allowed(
            "chrome-extension://abcdefghijklmnopabcdefghijklmnop/",
            &[]
        ));
        assert!(origin_allowed(
            "chrome-extension://abcdefghijklmnopabcdefghijklmnop/",
            &["abcdefghijklmnopabcdefghijklmnop".to_string()]
        ));
        assert!(!origin_allowed(&format!("https://{EXTENSION_ID}/"), &[]));
        assert!(!origin_allowed("", &[]));
        assert!(!origin_allowed(
            &format!("chrome-extension://{EXTENSION_ID}/../evil"),
            &[]
        ));
    }
}

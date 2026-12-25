//! `<local root>/remote.json`: keys, the host token and the devices let in. Mode 0600,
//! written atomically. Nothing private is printed by `Debug` or logged.

use std::path::Path;

use d1v_core::{CoreError, Result};
use d1v_proto::{Millis, RemoteAccess};
use serde::{Deserialize, Serialize};

use super::crypto;
use crate::models::write_private;

const FILE: &str = "remote.json";

/// A device the user let in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Device {
    pub device_id: String,
    pub name: String,
    pub platform: String,
    pub model: String,
    pub public_key: String,
    pub access: RemoteAccess,
    pub added_at: Millis,
    pub last_seen_at: Millis,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    pub enabled: bool,
    pub keep_awake: bool,
    pub name: String,
    pub private_key: Option<String>,
    pub host_token: Option<String>,
    pub account_id: Option<String>,
    pub account_label: Option<String>,
    pub devices: Vec<Device>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            enabled: false,
            keep_awake: true,
            name: String::new(),
            private_key: None,
            host_token: None,
            account_id: None,
            account_label: None,
            devices: Vec::new(),
        }
    }
}

impl std::fmt::Debug for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("State")
            .field("enabled", &self.enabled)
            .field("account_id", &self.account_id)
            .field("devices", &self.devices.len())
            .finish_non_exhaustive()
    }
}

impl State {
    /// A file that cannot be read leaves it off, with the reason for the user; it is
    /// set aside, so turning it on again does not destroy it.
    pub fn load(root: &Path) -> (Self, Option<String>) {
        let path = root.join(FILE);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return (Self::default(), None);
            }
            Err(error) => {
                tracing::warn!(kind = %error.kind(), "could not read remote.json");
                return (Self::default(), Some("remote.json cannot be read.".into()));
            }
        };
        match serde_json::from_str(&text) {
            Ok(state) => (state, None),
            Err(error) => {
                // Only the position: the message may quote a key.
                tracing::warn!(line = error.line(), "remote.json is not valid");
                let _ = std::fs::rename(&path, root.join("remote.json.bad"));
                (
                    Self::default(),
                    Some("remote.json was not valid and was set aside.".into()),
                )
            }
        }
    }

    pub fn save(&self, root: &Path) -> Result<()> {
        let text = serde_json::to_string_pretty(self)
            .map_err(|_| CoreError::Other("could not encode remote.json".into()))?;
        write_private(&root.join(FILE), text.as_bytes())
    }

    pub fn keys(&self) -> Option<crypto::KeyPair> {
        let private = crypto::decode_key(self.private_key.as_deref()?)?;
        let public = crypto::public_of(&private).ok()?;
        Some(crypto::KeyPair { private, public })
    }

    pub fn set_keys(&mut self, keys: &crypto::KeyPair) {
        self.private_key = Some(crypto::encode(&keys.private));
    }

    pub fn device(&self, device_id: &str) -> Option<&Device> {
        self.devices.iter().find(|d| d.device_id == device_id)
    }

    pub fn device_mut(&mut self, device_id: &str) -> Option<&mut Device> {
        self.devices.iter_mut().find(|d| d.device_id == device_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> State {
        let mut state = State {
            enabled: true,
            host_token: Some("hst_secret".into()),
            account_id: Some("42".into()),
            devices: vec![Device {
                device_id: "d".into(),
                name: "iPhone".into(),
                platform: "ios".into(),
                model: "iPhone 17".into(),
                public_key: crypto::encode(&[7; 32]),
                access: RemoteAccess::View,
                added_at: 1,
                last_seen_at: 2,
            }],
            ..State::default()
        };
        state.set_keys(&crypto::generate().unwrap());
        state
    }

    #[test]
    fn the_file_is_private_and_comes_back() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(State::load(dir.path()), (State::default(), None));
        let state = sample();
        state.save(dir.path()).unwrap();
        assert!(d1v_core::secure::is_private(&dir.path().join(FILE)).unwrap());
        assert_eq!(State::load(dir.path()), (state, None));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn debug_shows_no_secrets() {
        let state = sample();
        let text = format!("{state:?}");
        assert!(!text.contains("hst_secret"));
        assert!(!text.contains(state.private_key.as_deref().unwrap()));
    }

    #[test]
    fn a_broken_file_leaves_it_off_and_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(FILE), "{\"enabled\": tru").unwrap();
        let (state, problem) = State::load(dir.path());
        assert!(!state.enabled && problem.is_some());
        assert!(dir.path().join("remote.json.bad").exists());
    }
}

//! Cloud Computer: the user's other devices controlling this computer's sessions. See
//! `docs/local-daemon/remote-control.md`.

use serde::{Deserialize, Serialize};

use crate::Millis;

/// What a paired device may do. Ordered: each level includes the ones before it.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum RemoteAccess {
    View,
    Control,
    Full,
}

/// The computer's connection to the relay.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RemoteConnection {
    #[default]
    Off,
    Connecting,
    Online,
    /// Not reachable; being retried.
    Offline,
    /// The relay no longer accepts the host token: turn it off and on.
    Rejected,
}

/// A device that was let in.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteDevice {
    pub device_id: String,
    pub name: String,
    pub platform: String,
    pub model: String,
    pub access: RemoteAccess,
    pub online: bool,
    pub added_at: Millis,
    pub last_seen_at: Millis,
}

/// A device waiting to be let in.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteRequest {
    pub request_id: String,
    pub device_id: String,
    pub name: String,
    pub platform: String,
    pub model: String,
    /// Six digits, the same on the device.
    pub code: String,
    pub expires_at: Millis,
}

/// A device of the account that was never let in, as the relay lists it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteSignedIn {
    pub device_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub platform: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub last_seen_at: Millis,
}

/// `remote.status`, the result of every `remote.*` change and `remote.changed`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteStatus {
    pub enabled: bool,
    pub connection: RemoteConnection,
    /// Why it is not online, for people.
    pub problem: Option<String>,
    pub name: String,
    /// The relay paused this computer because the plan does not cover it.
    #[serde(default)]
    pub paused: bool,
    /// The account's plan, as the relay last said (at most 32 characters).
    pub plan: Option<String>,
    /// How many computers the plan covers, when the relay said so.
    pub max_computers: Option<u32>,
    /// `null` until it was turned on once, as are the account fields.
    pub host_id: Option<String>,
    pub account_id: Option<String>,
    pub account_label: Option<String>,
    pub keep_awake: bool,
    pub devices: Vec<RemoteDevice>,
    pub requests: Vec<RemoteRequest>,
    pub signed_in: Vec<RemoteSignedIn>,
}

/// `remote.enable`. `Debug` never prints the token.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteEnableParams {
    pub user_token: String,
    pub account_id: String,
    #[serde(default)]
    pub account_label: String,
    #[serde(default)]
    pub name: String,
}

impl std::fmt::Debug for RemoteEnableParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteEnableParams")
            .field("user_token", &"<redacted>")
            .field("account_id", &self.account_id)
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// `remote.disable`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteDisableParams {
    /// Signing out: keys and devices are forgotten too.
    #[serde(default)]
    pub forget: bool,
}

/// `remote.set`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteSetParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_awake: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// `remote.respond`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteRespondParams {
    pub request_id: String,
    pub allow: bool,
    /// Control when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<RemoteAccess>,
}

/// `remote.update_device`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteUpdateDeviceParams {
    pub device_id: String,
    pub access: RemoteAccess,
}

/// `remote.remove_device`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteDeviceRef {
    pub device_id: String,
}

/// `remote.self` and `remote.access_changed`: what the asking device may do.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteSelf {
    pub access: RemoteAccess,
    pub name: String,
    /// `macos`, `windows` or `linux`.
    pub platform: String,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn remote_shapes_on_the_wire() {
        assert!(RemoteAccess::View < RemoteAccess::Control);
        assert!(RemoteAccess::Control < RemoteAccess::Full);
        let status = RemoteStatus {
            keep_awake: true,
            devices: vec![RemoteDevice {
                device_id: "d".into(),
                name: "iPhone".into(),
                platform: "ios".into(),
                model: "iPhone 17".into(),
                access: RemoteAccess::Control,
                online: true,
                added_at: 1,
                last_seen_at: 2,
            }],
            ..RemoteStatus::default()
        };
        assert_eq!(
            serde_json::to_value(&status).unwrap(),
            json!({"enabled": false, "connection": "off", "problem": null, "name": "",
                "paused": false, "plan": null, "max_computers": null,
                "host_id": null, "account_id": null, "account_label": null,
                "keep_awake": true, "requests": [], "signed_in": [],
                "devices": [{"device_id": "d", "name": "iPhone", "platform": "ios",
                    "model": "iPhone 17", "access": "control", "online": true,
                    "added_at": 1, "last_seen_at": 2}]})
        );
        let respond: RemoteRespondParams =
            serde_json::from_value(json!({"request_id": "r", "allow": true})).unwrap();
        assert_eq!(respond.access, None);
        let disable: RemoteDisableParams = serde_json::from_value(json!({})).unwrap();
        assert!(!disable.forget);
        let enable: RemoteEnableParams = serde_json::from_value(json!({
            "user_token": "secret-token", "account_id": "42",
            "account_label": "me@example.com", "name": "Mac"}))
        .unwrap();
        assert!(!format!("{enable:?}").contains("secret-token"));
        assert!(serde_json::from_value::<RemoteAccess>(json!("admin")).is_err());
    }
}

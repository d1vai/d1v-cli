//! Cloud Computer: the user's other devices control this computer's sessions through a
//! relay, end to end encrypted. Off until it is turned on on this computer. See
//! `docs/local-daemon/remote-control.md`.

#[cfg(windows)]
mod awake;
pub mod crypto;
mod link;
pub mod policy;
mod state;

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock, Weak},
    time::Duration,
};

use d1v_core::{CancellationToken, CoreError, Paths, Result, now_ms};
use d1v_proto::{
    RemoteAccess, RemoteConnection, RemoteDevice, RemoteDeviceRef, RemoteDisableParams,
    RemoteEnableParams, RemoteRequest, RemoteRespondParams, RemoteSelf, RemoteSetParams,
    RemoteSignedIn, RemoteStatus, RemoteUpdateDeviceParams, notifications,
};
use serde::Deserialize;
use tokio::sync::oneshot;

use crate::{
    hub::{Conn, Hub},
    rpc::Rpc,
};
use state::{Device, State};

const DEFAULT_RELAY: &str = "https://relay.d1v.ai";
/// How long a pairing request waits for the user.
const PAIRING_TTL: Duration = Duration::from_secs(5 * 60);
/// Pairing requests at once, and connections of devices at once.
const MAX_PENDING: usize = 3;
const MAX_PHONES: usize = 16;
/// Longest name of the computer or a device, in characters.
const MAX_NAME: usize = 80;
/// `last_seen_at` alone rewrites the file no more often than this.
const SEEN_SAVE_MS: i64 = 60_000;

/// The user's answer to a pairing request.
enum Answer {
    Allowed(RemoteAccess),
    Declined,
}

/// One connection of a device, as the relay opened it.
struct Phone {
    device_id: String,
    /// Ends the connection.
    cancel: CancellationToken,
    /// Set once the encrypted session stands.
    conn: Option<Arc<Conn>>,
    pairing: Option<Pairing>,
}

struct Pairing {
    /// `None` until the device has revealed its key.
    request: Option<(RemoteRequest, crypto::Key)>,
    answer: Option<oneshot::Sender<Answer>>,
}

#[derive(Default)]
struct Inner {
    state: State,
    connection: RemoteConnection,
    problem: Option<String>,
    signed_in: Vec<RemoteSignedIn>,
    /// The relay's last `plan` frame; kept across retries, cleared when turned off.
    paused: bool,
    plan: Option<String>,
    max_computers: Option<u32>,
    /// By the relay's connection id.
    phones: HashMap<String, Phone>,
    /// Ends the running relay link.
    link: Option<CancellationToken>,
    caffeinate: Option<tokio::process::Child>,
    #[cfg(windows)]
    awake: Option<awake::KeepAwake>,
    /// Counts enables and disables, so an older one that finishes late changes nothing.
    generation: u64,
    saved_at: i64,
}

pub struct Remote {
    paths: Paths,
    hub: Arc<Hub>,
    relay: String,
    rpc: OnceLock<Weak<Rpc>>,
    inner: Mutex<Inner>,
    /// Held while one `remote.changed` is read and queued, so the last one is current.
    notify_order: Mutex<()>,
}

fn computer_platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "macos",
        "windows" => "windows",
        _ => "linux",
    }
}

/// A name from outside: one line, at most [`MAX_NAME`] characters.
fn clean_name(name: &str, fallback: &str) -> String {
    let name: String = name
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_NAME)
        .collect();
    match name.trim() {
        "" => fallback.to_string(),
        name => name.to_string(),
    }
}

impl Remote {
    pub fn new(paths: &Paths, hub: Arc<Hub>, relay: Option<String>) -> Arc<Self> {
        let relay = relay
            .or_else(|| std::env::var("D1V_RELAY_URL").ok())
            .filter(|url| !url.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_RELAY.into());
        let (state, problem) = State::load(&paths.root);
        Arc::new(Self {
            paths: paths.clone(),
            hub,
            relay: relay.trim().trim_end_matches('/').to_string(),
            rpc: OnceLock::new(),
            inner: Mutex::new(Inner {
                state,
                problem,
                ..Inner::default()
            }),
            notify_order: Mutex::default(),
        })
    }

    /// Connects when it was left on.
    pub(crate) fn start(self: &Arc<Self>, rpc: &Arc<Rpc>) {
        let _ = self.rpc.set(Arc::downgrade(rpc));
        let mut inner = self.lock();
        if inner.state.enabled {
            self.connect(&mut inner);
        }
    }

    pub(crate) fn shutdown(&self) {
        let mut inner = self.lock();
        inner.generation += 1;
        disconnect(&mut inner);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap()
    }

    fn save(&self, inner: &mut Inner) -> Result<()> {
        inner.saved_at = now_ms();
        inner.state.save(&self.paths.root)
    }

    pub fn status(&self) -> RemoteStatus {
        let inner = self.lock();
        let state = &inner.state;
        let online = |device_id: &str| {
            inner
                .phones
                .values()
                .any(|phone| phone.conn.is_some() && phone.device_id == device_id)
        };
        let devices = state
            .devices
            .iter()
            .map(|device| RemoteDevice {
                device_id: device.device_id.clone(),
                name: device.name.clone(),
                platform: device.platform.clone(),
                model: device.model.clone(),
                access: device.access,
                online: online(&device.device_id),
                added_at: device.added_at,
                last_seen_at: device.last_seen_at,
            })
            .collect();
        let mut requests: Vec<RemoteRequest> = inner
            .phones
            .values()
            .filter_map(|phone| phone.pairing.as_ref()?.request.as_ref())
            .map(|(request, _)| request.clone())
            .collect();
        requests.sort_by_key(|request| request.expires_at);
        RemoteStatus {
            enabled: state.enabled,
            connection: inner.connection,
            problem: inner.problem.clone(),
            name: state.name.clone(),
            paused: inner.paused,
            plan: inner.plan.clone(),
            max_computers: inner.max_computers,
            host_id: state.keys().map(|keys| crypto::id_of(&keys.public)),
            account_id: state.account_id.clone(),
            account_label: state.account_label.clone(),
            keep_awake: state.keep_awake,
            devices,
            requests,
            signed_in: inner
                .signed_in
                .iter()
                .filter(|signed| state.device(&signed.device_id).is_none())
                .cloned()
                .collect(),
        }
    }

    /// Tells this computer's clients, and only them.
    fn changed(&self) {
        let _order = self.notify_order.lock().unwrap();
        let status = self.status();
        self.hub
            .broadcast_local(notifications::REMOTE_CHANGED, &status);
    }

    fn told(&self) -> Result<RemoteStatus> {
        self.changed();
        Ok(self.status())
    }

    /// Registers the computer with the relay and connects. The user token is used for
    /// that one request and not kept.
    pub async fn enable(self: &Arc<Self>, params: RemoteEnableParams) -> Result<RemoteStatus> {
        if params.user_token.is_empty() || params.account_id.is_empty() {
            return Err(CoreError::Invalid("sign in to D1V first".into()));
        }
        let name = clean_name(&params.name, "My Computer");
        let (keys, generation) = {
            let mut inner = self.lock();
            let keys = match inner.state.keys() {
                Some(keys) => keys,
                None => {
                    let keys = crypto::generate()?;
                    inner.state.set_keys(&keys);
                    self.save(&mut inner)?;
                    keys
                }
            };
            inner.generation += 1;
            (keys, inner.generation)
        };
        let registered = register(&self.relay, &params.user_token, &keys, &name).await?;
        {
            let mut inner = self.lock();
            if inner.generation != generation {
                return Err(CoreError::Conflict(
                    "Cloud Computer was changed meanwhile; try again".into(),
                ));
            }
            disconnect(&mut inner);
            if inner.state.account_id.as_deref() != Some(registered.account_id.as_str()) {
                inner.state.devices.clear();
                inner.signed_in.clear();
                inner.paused = false;
                inner.plan = None;
                inner.max_computers = None;
            }
            inner.state.enabled = true;
            inner.state.name = name;
            inner.state.account_id = Some(registered.account_id);
            inner.state.account_label = Some(params.account_label);
            inner.state.host_token = Some(registered.host_token);
            self.save(&mut inner)?;
            self.connect(&mut inner);
        }
        self.told()
    }

    pub fn disable(&self, params: RemoteDisableParams) -> Result<RemoteStatus> {
        {
            let mut inner = self.lock();
            inner.generation += 1;
            disconnect(&mut inner);
            inner.state.enabled = false;
            inner.problem = None;
            inner.paused = false;
            inner.plan = None;
            inner.max_computers = None;
            if params.forget {
                // Best effort: the relay forgets the computer too.
                if let (Some(keys), Some(token)) =
                    (inner.state.keys(), inner.state.host_token.clone())
                {
                    let url = format!("{}/v1/hosts/{}", self.relay, crypto::id_of(&keys.public));
                    tokio::spawn(forget(url, token));
                }
                inner.state = State::default();
                inner.signed_in.clear();
            }
            self.save(&mut inner)?;
        }
        self.told()
    }

    pub fn set(&self, params: RemoteSetParams) -> Result<RemoteStatus> {
        {
            let mut inner = self.lock();
            if let Some(name) = &params.name {
                inner.state.name = clean_name(name, "My Computer");
            }
            if let Some(keep_awake) = params.keep_awake {
                inner.state.keep_awake = keep_awake;
                keep_awake_as_wanted(&mut inner);
            }
            self.save(&mut inner)?;
        }
        self.told()
    }

    pub fn respond(&self, params: RemoteRespondParams) -> Result<RemoteStatus> {
        {
            let mut inner = self.lock();
            let gone = || CoreError::NotFound(format!("pairing request {}", params.request_id));
            let (conn_id, request, key) = inner
                .phones
                .iter()
                .find_map(|(id, phone)| {
                    let (request, key) = phone.pairing.as_ref()?.request.as_ref()?;
                    (request.request_id == params.request_id && request.expires_at > now_ms())
                        .then(|| (id.clone(), request.clone(), *key))
                })
                .ok_or_else(gone)?;
            let answer = if params.allow {
                let access = params.access.unwrap_or(RemoteAccess::Control);
                let before = inner.state.devices.clone();
                inner
                    .state
                    .devices
                    .retain(|d| d.device_id != request.device_id);
                inner.state.devices.push(Device {
                    device_id: request.device_id.clone(),
                    name: request.name,
                    platform: request.platform,
                    model: request.model,
                    public_key: crypto::encode(&key),
                    access,
                    added_at: now_ms(),
                    last_seen_at: now_ms(),
                });
                if let Err(error) = self.save(&mut inner) {
                    inner.state.devices = before;
                    return Err(error);
                }
                // Paired again: connections made with the old grant end.
                end_phones(&mut inner, |id, phone| {
                    id != conn_id && phone.device_id == request.device_id
                });
                Answer::Allowed(access)
            } else {
                Answer::Declined
            };
            let pairing = inner
                .phones
                .get_mut(&conn_id)
                .and_then(|p| p.pairing.take());
            if let Some(sender) = pairing.and_then(|p| p.answer) {
                let _ = sender.send(answer);
            }
        }
        self.told()
    }

    pub fn update_device(&self, params: RemoteUpdateDeviceParams) -> Result<RemoteStatus> {
        {
            let mut inner = self.lock();
            let device = inner
                .state
                .devices
                .iter_mut()
                .find(|d| d.device_id == params.device_id)
                .ok_or_else(|| CoreError::NotFound(format!("device {}", params.device_id)))?;
            let before = std::mem::replace(&mut device.access, params.access);
            // Live connections follow at once, even when the file cannot be written
            // and the level goes down.
            let saved = self.save(&mut inner);
            if let Err(error) = saved {
                if params.access > before {
                    if let Some(device) = inner.state.device_mut(&params.device_id) {
                        device.access = before;
                    }
                    return Err(error);
                }
                tracing::warn!(%error, "the new access level is not saved");
            }
            if before != params.access {
                let told = RemoteSelf {
                    access: params.access,
                    name: inner.state.name.clone(),
                    platform: computer_platform().into(),
                };
                for phone in inner.phones.values() {
                    if phone.device_id == params.device_id
                        && let Some(conn) = &phone.conn
                    {
                        conn.set_remote_access(Some(params.access));
                        conn.notify(notifications::REMOTE_ACCESS_CHANGED, &told);
                    }
                }
            }
        }
        self.told()
    }

    pub fn remove_device(&self, params: RemoteDeviceRef) -> Result<RemoteStatus> {
        {
            let mut inner = self.lock();
            if inner.state.device(&params.device_id).is_none() {
                return Err(CoreError::NotFound(format!("device {}", params.device_id)));
            }
            end_phones(&mut inner, |_, phone| phone.device_id == params.device_id);
            inner
                .state
                .devices
                .retain(|d| d.device_id != params.device_id);
            self.save(&mut inner)?;
        }
        self.told()
    }

    /// `remote.self`.
    pub fn describe(&self, conn: &Conn) -> Result<RemoteSelf> {
        let Some(Some(access)) = conn.remote_access() else {
            return Err(CoreError::Invalid(
                "remote.self is for connected devices".into(),
            ));
        };
        Ok(RemoteSelf {
            access,
            name: self.lock().state.name.clone(),
            platform: computer_platform().into(),
        })
    }

    /// Starts the relay link. Call with the state enabled.
    fn connect(self: &Arc<Self>, inner: &mut Inner) {
        keep_awake_as_wanted(inner);
        let (Some(keys), Some(token)) = (inner.state.keys(), inner.state.host_token.clone()) else {
            inner.connection = RemoteConnection::Rejected;
            inner.problem = Some("Turn Cloud Computer off and on again.".into());
            return;
        };
        let cancel = CancellationToken::new();
        inner.link = Some(cancel.clone());
        inner.connection = RemoteConnection::Connecting;
        inner.problem = None;
        tokio::spawn(link::run(self.clone(), keys, token, cancel));
    }
}

/// Ends the connections `which` picks. They may do nothing from this moment on.
fn end_phones(inner: &mut Inner, which: impl Fn(&str, &Phone) -> bool) {
    inner.phones.retain(|id, phone| {
        if !which(id, phone) {
            return true;
        }
        if let Some(conn) = &phone.conn {
            conn.set_remote_access(None);
            conn.closed.cancel();
        }
        phone.cancel.cancel();
        false
    });
}

/// Closes every device connection and the relay link, and lets the Mac sleep.
fn disconnect(inner: &mut Inner) {
    end_phones(inner, |_, _| true);
    if let Some(link) = inner.link.take() {
        link.cancel();
    }
    inner.connection = RemoteConnection::Off;
    inner.problem = None;
    stop_caffeinate(inner);
}

fn stop_caffeinate(inner: &mut Inner) {
    #[cfg(windows)]
    {
        inner.awake = None;
    }
    if let Some(mut child) = inner.caffeinate.take() {
        let _ = child.start_kill();
    }
}

/// While this is on and keeping awake is wanted: on macOS `caffeinate` runs, and ends
/// with the daemon (`-w`); on Windows a thread asks the system to stay awake. Other
/// systems: nothing.
fn keep_awake_as_wanted(inner: &mut Inner) {
    if !(inner.state.enabled && inner.state.keep_awake) {
        stop_caffeinate(inner);
        return;
    }
    #[cfg(windows)]
    if inner.awake.is_none() {
        match awake::KeepAwake::start() {
            Ok(awake) => inner.awake = Some(awake),
            Err(error) => tracing::warn!(%error, "could not keep the computer awake"),
        }
    }
    if cfg!(target_os = "macos") && inner.caffeinate.is_none() {
        let spawned = tokio::process::Command::new("/usr/bin/caffeinate")
            .args(["-s", "-w", &std::process::id().to_string()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn();
        match spawned {
            Ok(child) => inner.caffeinate = Some(child),
            Err(error) => tracing::warn!(%error, "could not keep the computer awake"),
        }
    }
}

#[derive(Deserialize)]
struct Registered {
    host_token: String,
    account_id: String,
}

fn http() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        // The token goes to the relay and nowhere it points to.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| CoreError::Other(format!("no HTTP client: {error}")))
}

async fn register(
    relay: &str,
    user_token: &str,
    keys: &crypto::KeyPair,
    name: &str,
) -> Result<Registered> {
    let response = http()?
        .post(format!("{relay}/v1/hosts"))
        .bearer_auth(user_token)
        .json(&serde_json::json!({
            "host_id": crypto::id_of(&keys.public),
            "name": name,
            "platform": computer_platform(),
            "public_key": crypto::encode(&keys.public),
        }))
        .send()
        .await
        .map_err(|error| CoreError::Unavailable(format!("the relay cannot be reached: {error}")))?;
    let status = response.status();
    if !status.is_success() {
        return Err(match status.as_u16() {
            401 => CoreError::Denied("the sign-in was refused: sign in again".into()),
            429 => CoreError::Conflict("this account has too many computers".into()),
            code => CoreError::Unavailable(format!("the relay answered {code}")),
        });
    }
    // Not the serde error: it could quote the token.
    response
        .json()
        .await
        .map_err(|_| CoreError::Unavailable("the relay's answer cannot be read".into()))
}

async fn forget(url: String, host_token: String) {
    let Ok(client) = http() else { return };
    if let Err(error) = client.delete(url).bearer_auth(host_token).send().await {
        tracing::debug!(%error, "the relay did not forget this computer");
    }
}

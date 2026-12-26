//! The websocket to the relay, and the devices multiplexed over it: pairing, the Noise
//! session, and the daemon's JSON-RPC inside it.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use d1v_core::{CancellationToken, new_id, now_ms};
use d1v_proto::{RemoteConnection, RemoteRequest, RemoteSignedIn};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use snow::TransportState;
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{
        self, Message,
        client::IntoClientRequest,
        http::{HeaderValue, header::AUTHORIZATION},
        protocol::{WebSocketConfig, frame::coding::CloseCode},
    },
};

use super::{
    Answer, MAX_PENDING, MAX_PHONES, PAIRING_TTL, Pairing, Phone, Remote, SEEN_SAVE_MS, clean_name,
    crypto, end_phones,
};
use crate::{hub::Conn, server};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const PING_EVERY: Duration = Duration::from_secs(25);
/// A link with no frame for this long is dead.
const SILENCE: Duration = Duration::from_secs(60);
/// Longest plan name kept, in characters.
const MAX_PLAN: usize = 32;
/// Largest websocket message taken: the relay's limit and its envelope.
const MAX_MESSAGE: usize = 512 * 1024;
/// Frames waiting to go to the relay; a full queue holds the senders back.
const OUTBOUND: usize = 64;
/// Frames of one device waiting to be read; a device this far ahead is cut off.
const INBOUND: usize = 256;
/// Time for the handshake, from the connection (or the pairing) on.
const HANDSHAKE: Duration = Duration::from_secs(20);
/// Plaintext in one Noise message.
const CHUNK: usize = 60_000;
/// How long output is gathered into one message.
const GATHER: Duration = Duration::from_millis(50);
/// Longest line a device may send.
const MAX_LINE: usize = 1024 * 1024;
/// Requests of one device being worked on at once.
const IN_FLIGHT: usize = 32;
/// The relay replaced this connection by a newer one.
const REPLACED: u16 = 4409;

/// How one connection to the relay ended.
enum End {
    Cancelled,
    Rejected,
    Lost { replaced: bool },
}

/// A frame from the relay.
#[derive(Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum FromRelay {
    Open {
        c: String,
        device_id: String,
    },
    Msg {
        c: String,
        d: String,
    },
    Close {
        c: String,
    },
    Devices {
        devices: Vec<RemoteSignedIn>,
    },
    Plan {
        #[serde(default)]
        paused: bool,
        plan: Option<String>,
        max_computers: Option<u32>,
    },
}

fn url(relay: &str) -> String {
    let relay = match relay.split_once("://") {
        Some(("https", rest)) => format!("wss://{rest}"),
        Some(("http", rest)) => format!("ws://{rest}"),
        _ => relay.to_string(),
    };
    format!("{relay}/v1/host")
}

/// Keeps the computer connected until `cancel`.
pub(super) async fn run(
    remote: Arc<Remote>,
    keys: crypto::KeyPair,
    token: String,
    cancel: CancellationToken,
) {
    let mut backoff = 1;
    loop {
        let started = Instant::now();
        let end = tokio::select! {
            end = connection(&remote, &keys, &token, &cancel) => end,
            _ = cancel.cancelled() => End::Cancelled,
        };
        {
            let mut inner = remote.lock();
            // A newer link owns the state once this one is cancelled.
            if cancel.is_cancelled() {
                return;
            }
            end_phones(&mut inner, |_, _| true);
            inner.signed_in.clear();
            match end {
                End::Cancelled => return,
                End::Rejected => {
                    inner.connection = RemoteConnection::Rejected;
                    inner.problem = Some("Turn Cloud Computer off and on again.".into());
                }
                End::Lost { replaced } => {
                    inner.connection = RemoteConnection::Offline;
                    inner.problem = Some("The relay cannot be reached.".into());
                    if replaced {
                        backoff = 60;
                    } else if started.elapsed() > SILENCE {
                        backoff = 1;
                    }
                }
            }
        }
        remote.changed();
        if matches!(end, End::Rejected) {
            return;
        }
        // Between half and all of the step, so computers do not return in a crowd.
        let jitter = crypto::random().map_or(255, |bytes| bytes[0]);
        let wait = Duration::from_millis(backoff * (500 + u64::from(jitter) * 500 / 255));
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = cancel.cancelled() => return,
        }
        backoff = (backoff * 2).min(60);
    }
}

async fn connection(
    remote: &Arc<Remote>,
    keys: &crypto::KeyPair,
    token: &str,
    cancel: &CancellationToken,
) -> End {
    let lost = End::Lost { replaced: false };
    let Ok(mut request) = url(&remote.relay).into_client_request() else {
        return lost;
    };
    let Ok(mut bearer) = HeaderValue::from_str(&format!("Bearer {token}")) else {
        return End::Rejected;
    };
    bearer.set_sensitive(true);
    request.headers_mut().insert(AUTHORIZATION, bearer);
    let config = WebSocketConfig {
        max_message_size: Some(MAX_MESSAGE),
        max_frame_size: Some(MAX_MESSAGE),
        ..WebSocketConfig::default()
    };
    let connecting = connect_async_with_config(request, Some(config), false);
    let socket = match tokio::time::timeout(CONNECT_TIMEOUT, connecting).await {
        Ok(Ok((socket, _))) => socket,
        Ok(Err(tungstenite::Error::Http(response)))
            if matches!(response.status().as_u16(), 401 | 403 | 404) =>
        {
            return End::Rejected;
        }
        Ok(Err(error)) => {
            tracing::debug!(%error, "could not reach the relay");
            return lost;
        }
        Err(_) => return lost,
    };
    {
        let mut inner = remote.lock();
        if cancel.is_cancelled() {
            return End::Cancelled;
        }
        inner.connection = RemoteConnection::Online;
        inner.problem = None;
    }
    remote.changed();

    let (mut sink, mut stream) = socket.split();
    let (out, mut queued) = mpsc::channel::<String>(OUTBOUND);
    let write = async {
        let mut ping = tokio::time::interval(PING_EVERY);
        ping.tick().await;
        loop {
            let text = tokio::select! {
                _ = ping.tick() => "ping".to_string(),
                text = queued.recv() => match text {
                    Some(text) => text,
                    None => return,
                },
            };
            if sink.send(Message::Text(text)).await.is_err() {
                return;
            }
        }
    };
    // Inbound frames of each open device connection.
    let mut inbound = std::collections::HashMap::new();
    let read = async {
        loop {
            let message = match tokio::time::timeout(SILENCE, stream.next()).await {
                Ok(Some(Ok(message))) => message,
                _ => return lost,
            };
            match message {
                Message::Text(text) => {
                    // `pong` and frames of a newer relay are not JSON we know.
                    if let Ok(frame) = serde_json::from_str::<FromRelay>(&text) {
                        relayed(remote, keys, frame, &mut inbound, &out, cancel);
                    }
                }
                Message::Close(frame) => {
                    let replaced = frame.is_some_and(|f| f.code == CloseCode::Library(REPLACED));
                    return End::Lost { replaced };
                }
                _ => {}
            }
        }
    };
    tokio::select! {
        end = read => end,
        _ = write => End::Lost { replaced: false },
    }
}

fn close_frame(conn_id: &str) -> String {
    json!({"t": "close", "c": conn_id}).to_string()
}

fn message_frame(conn_id: &str, data: &Value) -> String {
    json!({"t": "msg", "c": conn_id, "d": data.to_string()}).to_string()
}

fn relayed(
    remote: &Arc<Remote>,
    keys: &crypto::KeyPair,
    frame: FromRelay,
    inbound: &mut std::collections::HashMap<String, mpsc::Sender<String>>,
    out: &mpsc::Sender<String>,
    link: &CancellationToken,
) {
    match frame {
        FromRelay::Open { c, device_id } => {
            // Connections that ended on this side.
            inbound.retain(|_, tx| !tx.is_closed());
            let cancel = link.child_token();
            {
                let mut inner = remote.lock();
                if link.is_cancelled() {
                    return;
                }
                if inner.phones.len() >= MAX_PHONES || inner.phones.contains_key(&c) {
                    let busy = json!({"k": "error", "code": "busy"});
                    let _ = out.try_send(message_frame(&c, &busy));
                    let _ = out.try_send(close_frame(&c));
                    return;
                }
                inner.phones.insert(
                    c.clone(),
                    Phone {
                        device_id: device_id.clone(),
                        cancel: cancel.clone(),
                        conn: None,
                        pairing: None,
                    },
                );
            }
            let (tx, rx) = mpsc::channel(INBOUND);
            inbound.insert(c.clone(), tx);
            let session = Session {
                remote: remote.clone(),
                id: c,
                device_id,
                inbound: rx,
                out: out.clone(),
                cancel,
            };
            tokio::spawn(session.run(keys.clone()));
        }
        FromRelay::Msg { c, d } => {
            if let Some(tx) = inbound.get(&c)
                && tx.try_send(d).is_err()
            {
                // Gone, or too far ahead: closing the queue ends it.
                inbound.remove(&c);
            }
        }
        FromRelay::Close { c } => {
            inbound.remove(&c);
            if let Some(phone) = remote.lock().phones.get(&c) {
                phone.cancel.cancel();
            }
        }
        FromRelay::Devices { mut devices } => {
            devices.truncate(32);
            {
                let mut inner = remote.lock();
                if link.is_cancelled() {
                    return;
                }
                inner.signed_in = devices;
            }
            remote.changed();
        }
        FromRelay::Plan {
            paused,
            plan,
            max_computers,
        } => {
            let plan: Option<String> = plan.map(|plan| plan.chars().take(MAX_PLAN).collect());
            {
                let mut inner = remote.lock();
                if link.is_cancelled() {
                    return;
                }
                if (inner.paused, &inner.plan, inner.max_computers)
                    == (paused, &plan, max_computers)
                {
                    return;
                }
                inner.paused = paused;
                inner.plan = plan;
                inner.max_computers = max_computers;
            }
            remote.changed();
        }
    }
}

/// One connection of a device.
struct Session {
    remote: Arc<Remote>,
    id: String,
    device_id: String,
    inbound: mpsc::Receiver<String>,
    out: mpsc::Sender<String>,
    cancel: CancellationToken,
}

/// What ends a connection: the `error` code it is told, or nothing.
type Stop = Option<&'static str>;

/// The `n` field of a `hs` or `data` frame.
fn noise_bytes(frame: &Value) -> Result<Vec<u8>, Stop> {
    frame["n"]
        .as_str()
        .and_then(crypto::decode)
        .filter(|bytes| bytes.len() <= crypto::NOISE_MAX)
        .ok_or(Some("bad_handshake"))
}

fn key_field(frame: &Value, name: &str) -> Result<crypto::Key, Stop> {
    frame[name]
        .as_str()
        .and_then(crypto::decode_key)
        .ok_or(Some("bad_handshake"))
}

impl Session {
    async fn run(mut self, keys: crypto::KeyPair) {
        let cancel = self.cancel.clone();
        let stop = tokio::select! {
            stop = self.serve(&keys) => stop,
            _ = cancel.cancelled() => None,
        };
        let removed = {
            let mut inner = self.remote.lock();
            inner.phones.remove(&self.id)
        };
        if let Some(code) = stop {
            self.send(&json!({"k": "error", "code": code})).await;
        }
        let _ = self.out.send(close_frame(&self.id)).await;
        // Removed by someone else: they tell the clients.
        if removed.is_some() {
            self.remote.changed();
        }
    }

    async fn send(&self, data: &Value) {
        let _ = self.out.send(message_frame(&self.id, data)).await;
    }

    /// The next frame from the device, by `deadline`.
    async fn next(&mut self, deadline: tokio::time::Instant) -> Result<Value, Stop> {
        let text = tokio::time::timeout_at(deadline, self.inbound.recv())
            .await
            .map_err(|_| None)?
            .ok_or(None)?;
        serde_json::from_str(&text).map_err(|_| Some("bad_handshake"))
    }

    async fn serve(&mut self, keys: &crypto::KeyPair) -> Stop {
        let mut deadline = tokio::time::Instant::now() + HANDSHAKE;
        let mut paired = false;
        loop {
            let frame = match self.next(deadline).await {
                Ok(frame) => frame,
                Err(stop) => return stop,
            };
            match frame["k"].as_str() {
                Some("hs") => {
                    return match self.session(keys, &frame).await {
                        Ok(()) => None,
                        Err(stop) => stop,
                    };
                }
                Some("pair_request") if !paired => {
                    if let Err(stop) = self.pair(keys, &frame, deadline).await {
                        return stop;
                    }
                    paired = true;
                    deadline = tokio::time::Instant::now() + HANDSHAKE;
                }
                _ => return Some("bad_handshake"),
            }
        }
    }

    /// Returns once the user let the device in.
    async fn pair(
        &mut self,
        keys: &crypto::KeyPair,
        request: &Value,
        deadline: tokio::time::Instant,
    ) -> Result<(), Stop> {
        if request["v"] != 1 {
            return Err(Some("version"));
        }
        let commit = key_field(request, "commit")?;
        if request["device_id"] != self.device_id.as_str() {
            return Err(Some("bad_handshake"));
        }
        let text = |name: &str, fallback: &str| {
            clean_name(request[name].as_str().unwrap_or_default(), fallback)
        };
        let name = text("name", "Unnamed device");
        let platform = text("platform", "unknown");
        let model = text("model", "unknown");
        if !matches!(platform.as_str(), "ios" | "ipados" | "android") {
            return Err(Some("bad_handshake"));
        }
        let replaced = {
            let mut inner = self.remote.lock();
            // A new request from the same device replaces the old one.
            let (id, device) = (self.id.clone(), self.device_id.clone());
            let before = inner.phones.len();
            end_phones(&mut inner, |other, phone| {
                other != id && phone.device_id == device && phone.pairing.is_some()
            });
            let pending = inner
                .phones
                .values()
                .filter(|p| p.pairing.is_some())
                .count();
            if pending >= MAX_PENDING {
                return Err(Some("busy"));
            }
            let phone = inner.phones.get_mut(&self.id).ok_or(None)?;
            phone.pairing = Some(Pairing {
                request: None,
                answer: None,
            });
            before != inner.phones.len()
        };
        if replaced {
            self.remote.changed();
        }
        let host_nonce = crypto::random().map_err(|_| None)?;
        self.send(&json!({
            "k": "pair_challenge",
            "host_key": crypto::encode(&keys.public),
            "host_nonce": crypto::encode(&host_nonce),
        }))
        .await;
        let reveal = self.next(deadline).await?;
        if reveal["k"] != "pair_reveal" {
            return Err(Some("bad_handshake"));
        }
        let device_key = key_field(&reveal, "device_key")?;
        let device_nonce = key_field(&reveal, "device_nonce")?;
        if !crypto::same(&crypto::commit(&device_key, &device_nonce), &commit)
            || crypto::id_of(&device_key) != self.device_id
        {
            return Err(Some("bad_handshake"));
        }
        let (sender, answer) = oneshot::channel();
        {
            let mut inner = self.remote.lock();
            let phone = inner.phones.get_mut(&self.id).ok_or(None)?;
            phone.pairing = Some(Pairing {
                request: Some((
                    RemoteRequest {
                        request_id: new_id("pair"),
                        device_id: self.device_id.clone(),
                        name,
                        platform,
                        model,
                        code: crypto::code(&device_key, &keys.public, &device_nonce, &host_nonce),
                        expires_at: now_ms() + PAIRING_TTL.as_millis() as i64,
                    },
                    device_key,
                )),
                answer: Some(sender),
            });
        }
        self.remote.changed();
        let reason = tokio::select! {
            answer = answer => match answer {
                Ok(Answer::Allowed(access)) => {
                    self.send(&json!({"k": "pair_result", "allowed": true, "access": access}))
                        .await;
                    return Ok(());
                }
                Ok(Answer::Declined) => "declined",
                Err(_) => return Err(None),
            },
            _ = tokio::time::sleep(PAIRING_TTL) => "expired",
            // Nothing is expected while the user decides; a closed queue ends it.
            _ = self.inbound.recv() => return Err(None),
        };
        self.send(&json!({"k": "pair_result", "allowed": false, "reason": reason}))
            .await;
        Err(None)
    }

    /// The handshake, then the daemon's protocol until either side ends it.
    async fn session(&mut self, keys: &crypto::KeyPair, first: &Value) -> Result<(), Stop> {
        let first = noise_bytes(first)?;
        let device_key = self
            .remote
            .lock()
            .state
            .device(&self.device_id)
            .and_then(|device| crypto::decode_key(&device.public_key))
            .filter(|key| crypto::id_of(key) == self.device_id)
            .ok_or(Some("not_paired"))?;
        let prologue = crypto::prologue(&crypto::id_of(&keys.public), &self.device_id);
        let mut handshake = crypto::responder(&keys.private, &device_key, &prologue)
            .map_err(|_| Some("bad_handshake"))?;
        let mut buffer = vec![0; crypto::NOISE_MAX];
        let read = handshake
            .read_message(&first, &mut buffer)
            .map_err(|_| Some("bad_handshake"))?;
        if read != 0 {
            return Err(Some("bad_handshake"));
        }
        let written = handshake
            .write_message(&[], &mut buffer)
            .map_err(|_| Some("bad_handshake"))?;
        let reply = json!({"k": "hs", "n": crypto::encode(&buffer[..written])});
        let noise = handshake
            .into_transport_mode()
            .map_err(|_| Some("bad_handshake"))?;

        let rpc = self.remote.rpc.get().and_then(std::sync::Weak::upgrade);
        let rpc = rpc.ok_or(None)?;
        // The guard takes the connection away on every way out, a dropped future too.
        let (conn, outgoing, _guard) = {
            let mut inner = self.remote.lock();
            // Removed or turned off since the handshake began: no session.
            if self.cancel.is_cancelled() || !inner.state.enabled {
                return Err(None);
            }
            let device = inner.state.device_mut(&self.device_id);
            let device = device.ok_or(Some("not_paired"))?;
            device.last_seen_at = now_ms();
            let access = device.access;
            let phone = inner.phones.get_mut(&self.id).ok_or(None)?;
            let (conn, outgoing) = self.remote.hub.open_remote(&self.device_id, access);
            phone.conn = Some(conn.clone());
            self.saw(&mut inner);
            let guard = Leave(conn.clone(), self.remote.clone(), rpc.clone());
            (conn, outgoing, guard)
        };
        self.send(&reply).await;
        self.remote.changed();
        self.speak(noise, &conn, outgoing, &rpc).await
    }

    /// Writes `last_seen_at` out, at most about once a minute.
    fn saw(&self, inner: &mut super::Inner) {
        if now_ms() - inner.saved_at >= SEEN_SAVE_MS
            && let Err(error) = self.remote.save(inner)
        {
            tracing::warn!(%error, "could not save when a device was last seen");
        }
    }

    fn touch(&self) {
        let mut inner = self.remote.lock();
        if let Some(device) = inner.state.device_mut(&self.device_id) {
            device.last_seen_at = now_ms();
            self.saw(&mut inner);
        }
    }

    async fn speak(
        &mut self,
        mut noise: TransportState,
        conn: &Arc<Conn>,
        mut outgoing: mpsc::Receiver<String>,
        rpc: &Arc<crate::rpc::Rpc>,
    ) -> Result<(), Stop> {
        let permits = Arc::new(Semaphore::new(IN_FLIGHT));
        let mut incoming: Vec<u8> = Vec::new();
        let mut gathered: Vec<u8> = Vec::new();
        let mut flush_at = None;
        let mut buffer = vec![0; crypto::NOISE_MAX];
        loop {
            // A complete line waits for a free slot; output keeps flowing meanwhile.
            while let Some(end) = incoming.iter().position(|byte| *byte == b'\n') {
                if end > MAX_LINE {
                    return Err(None);
                }
                let Ok(permit) = permits.clone().try_acquire_owned() else {
                    break;
                };
                let line: Vec<u8> = incoming.drain(..=end).collect();
                let line = std::str::from_utf8(&line[..end]).map_err(|_| None)?;
                if !line.trim().is_empty() {
                    server::dispatch(line, conn, rpc, Some(permit));
                }
            }
            let waiting = incoming.contains(&b'\n');
            // More than one line's worth waiting to be worked on is a flood.
            if incoming.len() > 2 * MAX_LINE || (!waiting && incoming.len() > MAX_LINE) {
                return Err(None);
            }
            tokio::select! {
                _ = conn.closed.cancelled() => return Ok(()),
                _ = permits.acquire(), if waiting => {}
                frame = self.inbound.recv() => {
                    let Some(frame) = frame else { return Ok(()) };
                    let frame: Value = serde_json::from_str(&frame).map_err(|_| None)?;
                    if frame["k"] != "data" {
                        return Err(Some("bad_handshake"));
                    }
                    let sealed = noise_bytes(&frame)?;
                    // A message that does not decrypt ends the connection.
                    let read = noise.read_message(&sealed, &mut buffer).map_err(|_| None)?;
                    incoming.extend_from_slice(&buffer[..read]);
                    self.touch();
                }
                line = outgoing.recv() => {
                    let Some(line) = line else { return Ok(()) };
                    gathered.extend_from_slice(line.as_bytes());
                    gathered.push(b'\n');
                    while gathered.len() >= CHUNK {
                        self.seal(&mut noise, &gathered[..CHUNK], &mut buffer).await?;
                        gathered.drain(..CHUNK);
                    }
                    flush_at = (!gathered.is_empty())
                        .then(|| flush_at.unwrap_or_else(|| tokio::time::Instant::now() + GATHER));
                }
                _ = tokio::time::sleep_until(flush_at.unwrap_or_else(tokio::time::Instant::now)),
                    if flush_at.is_some() =>
                {
                    self.seal(&mut noise, &gathered, &mut buffer).await?;
                    gathered.clear();
                    flush_at = None;
                }
            }
        }
    }

    async fn seal(
        &self,
        noise: &mut TransportState,
        plaintext: &[u8],
        buffer: &mut [u8],
    ) -> Result<(), Stop> {
        let written = noise.write_message(plaintext, buffer).map_err(|_| None)?;
        self.send(&json!({"k": "data", "n": crypto::encode(&buffer[..written])}))
            .await;
        Ok(())
    }
}

/// Takes the hub connection away when the session's future ends, finished or dropped.
struct Leave(Arc<Conn>, Arc<Remote>, Arc<crate::rpc::Rpc>);

impl Drop for Leave {
    fn drop(&mut self) {
        server::finish(&self.0, &self.1.hub, &self.2);
    }
}

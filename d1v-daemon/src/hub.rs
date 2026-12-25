//! Connected clients and the fan-out of notifications to them.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex, OnceLock, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use d1v_core::{CancellationToken, CoreError, EventSink, Result, Store};
use d1v_proto::{
    Event, Frame, InboxChanged, InboxEntry, JsonRpc, Notification, RemoteAccess, Request, RpcError,
    SessionInfo, StreamDelta, TaskInfo, notifications,
};
use serde::Serialize;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

/// Frames a client may have waiting. A client that falls this far behind is
/// disconnected and reconnects with `after_seq`, instead of slowing the others down.
pub const QUEUE_CAPACITY: usize = 4096;

#[derive(Default)]
struct Subscriptions {
    hello: bool,
    client: String,
    all_sessions: bool,
    sessions: HashSet<String>,
}

pub struct Conn {
    pub id: u64,
    tx: mpsc::Sender<String>,
    subs: Mutex<Subscriptions>,
    pending: Mutex<HashMap<u64, oneshot::Sender<std::result::Result<Value, RpcError>>>>,
    next_request: AtomicU64,
    pub closed: CancellationToken,
    /// Set for a paired device's connection, from before it can receive anything, and
    /// never unset. Only the relay link sets it.
    remote: Option<Remote>,
}

/// The device behind a remote connection and what it may do now.
struct Remote {
    device_id: String,
    /// `None` once the device was removed or remote access turned off.
    access: RwLock<Option<RemoteAccess>>,
}

/// The only notifications a remote connection receives: all a level `view` can read.
const REMOTE_NOTIFICATIONS: &[&str] = &[
    notifications::EVENT,
    notifications::STREAM_DELTA,
    notifications::SESSION_CHANGED,
    notifications::TASK_CHANGED,
    notifications::INBOX_CHANGED,
    notifications::REMOTE_ACCESS_CHANGED,
];

impl Conn {
    pub fn new(id: u64) -> (Arc<Self>, mpsc::Receiver<String>) {
        Self::build(id, None)
    }

    fn build(id: u64, remote: Option<Remote>) -> (Arc<Self>, mpsc::Receiver<String>) {
        let (tx, rx) = mpsc::channel(QUEUE_CAPACITY);
        let conn = Arc::new(Self {
            id,
            tx,
            subs: Mutex::default(),
            pending: Mutex::default(),
            next_request: AtomicU64::new(1),
            closed: CancellationToken::new(),
            remote,
        });
        (conn, rx)
    }

    pub fn is_remote(&self) -> bool {
        self.remote.is_some()
    }

    /// The paired device of a remote connection.
    pub fn device_id(&self) -> Option<&str> {
        self.remote.as_ref().map(|remote| remote.device_id.as_str())
    }

    /// `None` for a local connection; `Some(None)` for a remote one that may do
    /// nothing any more.
    pub fn remote_access(&self) -> Option<Option<RemoteAccess>> {
        self.remote
            .as_ref()
            .map(|remote| *remote.access.read().unwrap())
    }

    /// Changes what a live remote connection may do. No effect on a local one.
    pub(crate) fn set_remote_access(&self, access: Option<RemoteAccess>) {
        if let Some(remote) = &self.remote {
            *remote.access.write().unwrap() = access;
        }
    }

    pub fn mark_hello(&self, client: &str) {
        let mut subs = self.subs.lock().unwrap();
        subs.hello = true;
        subs.client = client.to_string();
    }

    pub fn said_hello(&self) -> bool {
        self.subs.lock().unwrap().hello
    }

    pub fn client(&self) -> String {
        self.subs.lock().unwrap().client.clone()
    }

    pub fn subscribe(&self, session_id: Option<&str>) {
        let mut subs = self.subs.lock().unwrap();
        match session_id {
            Some(id) => {
                subs.sessions.insert(id.to_string());
            }
            None => subs.all_sessions = true,
        }
    }

    fn wants_session(&self, session_id: &str) -> bool {
        let subs = self.subs.lock().unwrap();
        subs.hello && (subs.all_sessions || subs.sessions.contains(session_id))
    }

    /// Queues one frame. A full queue closes the connection.
    pub fn send_frame(&self, frame: &Frame) {
        let Ok(line) = serde_json::to_string(frame) else {
            return;
        };
        if self.tx.try_send(line).is_err() {
            self.closed.cancel();
        }
    }

    pub fn notify(&self, method: &str, params: &impl Serialize) {
        if self.is_remote() && !REMOTE_NOTIFICATIONS.contains(&method) {
            return;
        }
        let Ok(params) = serde_json::to_value(params) else {
            return;
        };
        self.send_frame(&Frame::Notification(Notification {
            jsonrpc: JsonRpc,
            method: method.to_string(),
            params,
        }));
    }

    /// Daemon → client request, for capability providers.
    pub async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let id = self.next_request.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        self.send_frame(&Frame::Request(Request {
            jsonrpc: JsonRpc,
            id,
            method: method.to_string(),
            params,
        }));
        let outcome = tokio::select! {
            // An answer that arrived just before the connection closed still counts.
            biased;
            outcome = rx => outcome.ok(),
            _ = tokio::time::sleep(timeout) => None,
            _ = self.closed.cancelled() => None,
        };
        self.pending.lock().unwrap().remove(&id);
        match outcome {
            Some(Ok(value)) => Ok(value),
            Some(Err(error)) => Err(CoreError::Other(error.message)),
            None => Err(CoreError::Unavailable("the client did not answer".into())),
        }
    }

    pub fn resolve(&self, id: u64, outcome: std::result::Result<Value, RpcError>) {
        if let Some(tx) = self.pending.lock().unwrap().remove(&id) {
            let _ = tx.send(outcome);
        }
    }
}

#[derive(Default)]
pub struct Hub {
    conns: RwLock<HashMap<u64, Arc<Conn>>>,
    next_conn: AtomicU64,
    /// Where `inbox.changed` reads the pending list; unset in hubs without a store.
    store: OnceLock<Arc<dyn Store>>,
    /// Held while one `inbox.changed` is read and queued, so a list read after a later
    /// change is always queued after one read before it: the last notification a
    /// client gets is the current list.
    inbox_order: Mutex<()>,
}

impl Hub {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Lets the hub read pending inbox items for `inbox.changed`.
    pub fn set_store(&self, store: Arc<dyn Store>) {
        let _ = self.store.set(store);
    }

    pub fn open(&self) -> (Arc<Conn>, mpsc::Receiver<String>) {
        self.add(None)
    }

    /// A paired device's connection.
    pub(crate) fn open_remote(
        &self,
        device_id: &str,
        access: RemoteAccess,
    ) -> (Arc<Conn>, mpsc::Receiver<String>) {
        self.add(Some(Remote {
            device_id: device_id.to_string(),
            access: RwLock::new(Some(access)),
        }))
    }

    fn add(&self, remote: Option<Remote>) -> (Arc<Conn>, mpsc::Receiver<String>) {
        let id = self.next_conn.fetch_add(1, Ordering::Relaxed) + 1;
        let (conn, rx) = Conn::build(id, remote);
        self.conns.write().unwrap().insert(id, conn.clone());
        (conn, rx)
    }

    pub fn close(&self, id: u64) {
        if let Some(conn) = self.conns.write().unwrap().remove(&id) {
            conn.closed.cancel();
        }
    }

    pub fn get(&self, id: u64) -> Option<Arc<Conn>> {
        self.conns.read().unwrap().get(&id).cloned()
    }

    fn each(&self, mut visit: impl FnMut(&Arc<Conn>)) {
        for conn in self.conns.read().unwrap().values() {
            visit(conn);
        }
    }

    /// To this computer's own clients that said hello.
    pub(crate) fn broadcast_local(&self, method: &str, params: &impl serde::Serialize) {
        self.each(|conn| {
            if !conn.is_remote() && conn.said_hello() {
                conn.notify(method, params);
            }
        });
    }

    /// To every client that said hello.
    pub fn broadcast(&self, method: &str, params: &impl serde::Serialize) {
        self.each(|conn| {
            if conn.said_hello() {
                conn.notify(method, params);
            }
        });
    }

    /// True when at least one client that can show an approval is listening to the session.
    /// A device that only views cannot answer one, so it does not count.
    pub fn can_ask(&self, session_id: &str) -> bool {
        let mut found = false;
        self.each(|conn| {
            let answers = conn
                .remote_access()
                .is_none_or(|access| access >= Some(RemoteAccess::Control));
            found |= answers && conn.wants_session(session_id);
        });
        found
    }
}

impl EventSink for Hub {
    fn event(&self, event: &Event) {
        self.each(|conn| {
            if conn.wants_session(&event.session_id) {
                conn.notify(notifications::EVENT, event);
            }
        });
    }

    fn delta(&self, delta: &StreamDelta) {
        self.each(|conn| {
            if conn.wants_session(&delta.session_id) {
                conn.notify(notifications::STREAM_DELTA, delta);
            }
        });
    }

    fn session_changed(&self, session: &SessionInfo) {
        self.each(|conn| {
            if conn.said_hello() {
                conn.notify(notifications::SESSION_CHANGED, session);
            }
        });
    }

    fn task_changed(&self, task: &TaskInfo) {
        self.each(|conn| {
            if conn.said_hello() {
                conn.notify(notifications::TASK_CHANGED, task);
            }
        });
    }

    fn inbox_changed(&self, session_id: &str) {
        let Some(store) = self.store.get() else {
            return;
        };
        let _order = self.inbox_order.lock().unwrap();
        // Nobody listening to the session: skip the read.
        let mut listening = false;
        self.each(|conn| listening |= conn.wants_session(session_id));
        if !listening {
            return;
        }
        let items = match store.pending_inbox(session_id) {
            Ok(items) => items.into_iter().map(InboxEntry::from).collect(),
            Err(error) => {
                tracing::warn!(session_id, %error, "could not list the inbox");
                return;
            }
        };
        let changed = InboxChanged {
            session_id: session_id.to_string(),
            items,
        };
        self.each(|conn| {
            if conn.wants_session(session_id) {
                conn.notify(notifications::INBOX_CHANGED, &changed);
            }
        });
    }
}

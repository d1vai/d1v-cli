//! The bridge loop: native messaging with the extension on one side, a JSON-RPC
//! client of the daemon's endpoint (Unix socket or Windows named pipe) on the other.
//!
//! The bridge registers the `chrome` capability provider, forwards each
//! `provider.call` to the extension and returns its answer. Chrome starts the bridge
//! and closes stdin when the extension disconnects; that ends the bridge. The daemon
//! may come and go: the bridge reconnects with backoff and tells the extension.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use d1v_core::{
    CancellationToken,
    ipc::{self, WriteHalf as OwnedWriteHalf},
};
use d1v_proto::{
    ErrorCode, Frame, HelloParams, JsonRpc, PROTOCOL_VERSION, ProviderCall, ProviderResult,
    ProvidersRegisterParams, Request, Response, RpcError, methods, notifications, provider,
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{Notify, mpsc, oneshot},
    task::JoinSet,
};
use tracing::instrument::WithSubscriber;

use crate::{
    framing::{MAX_FROM_CHROME, MAX_TO_CHROME, MessageReader, MessageWriter},
    protocol::{BrowserState, DaemonState, FromExtension, ToExtension, wrap_output},
    tools,
};

mod panel;

#[derive(Debug, Clone)]
pub struct BridgeConfig {
    /// The daemon's endpoint (`Paths::endpoint`).
    pub socket: PathBuf,
    pub client_version: String,
    /// Longest wait for the extension to answer one call. Below the daemon's own
    /// 120 s provider timeout, so the model gets the bridge's clearer message.
    pub call_timeout: Duration,
    pub reconnect_min: Duration,
    pub reconnect_max: Duration,
    /// Calls the bridge works on at once; more are refused, not queued.
    pub max_in_flight: usize,
    /// Capacity of the queues towards Chrome and towards the daemon.
    pub queue: usize,
    /// Registration per browser, shown on the extension's Connection page.
    pub browsers: Vec<BrowserState>,
    /// The folder the side panel's sessions work in. They are told apart from all other
    /// sessions by it.
    pub panel_dir: PathBuf,
    /// Names the files of the unpacked extension, which reloads itself when they changed.
    pub extension_build: Option<String>,
}

impl BridgeConfig {
    pub fn new(socket: PathBuf) -> Self {
        Self {
            panel_dir: panel::default_dir(&socket),
            socket,
            client_version: env!("CARGO_PKG_VERSION").to_string(),
            call_timeout: Duration::from_secs(100),
            reconnect_min: Duration::from_millis(250),
            reconnect_max: Duration::from_secs(10),
            max_in_flight: 16,
            queue: 256,
            browsers: Vec::new(),
            extension_build: None,
        }
    }
}

struct ExtReply {
    ok: bool,
    output: String,
    image: Option<String>,
    image_mime: Option<String>,
    origin: Option<String>,
    elapsed_ms: Option<f64>,
}

struct Shared {
    config: BridgeConfig,
    to_ext: mpsc::Sender<ToExtension>,
    pending: Mutex<HashMap<u64, oneshot::Sender<ExtReply>>>,
    next_call: AtomicU64,
    /// False after the user pressed "Stop agent control" in the extension.
    control: AtomicBool,
    reregister: Notify,
    shutdown: CancellationToken,
    state: Mutex<Option<(DaemonState, Option<String>)>>,
    last_session: Mutex<Option<String>>,
    /// The browser's name and the extension's install id.
    browser: Mutex<(Option<String>, Option<String>)>,
    /// Sessions that used the browser during their current turn: their state changes go
    /// to the extension until the turn ends.
    working: Mutex<HashSet<String>>,
    /// Sessions that have used this browser. A side panel chat started on a tab one of
    /// them brought in takes over its permission preset.
    drivers: Mutex<HashSet<String>>,
    /// The connection to the daemon once registered, for the side panel's requests.
    daemon: Mutex<Option<Arc<DaemonConn>>>,
    /// Replies and notifications for the side panel, in order. Unlike tool calls they
    /// wait for room towards Chrome instead of being dropped.
    to_panel: mpsc::UnboundedSender<ToExtension>,
    /// Sessions known to be the side panel's own.
    panel_sessions: Mutex<HashSet<String>>,
    /// Side panel requests being served.
    panel_busy: AtomicUsize,
}

impl Shared {
    /// Tells the extension, once per change.
    fn set_state(&self, daemon: DaemonState, detail: Option<String>) {
        let mut state = self.state.lock().unwrap();
        let next = Some((daemon, detail.clone()));
        if *state == next {
            return;
        }
        *state = next;
        tracing::info!(?daemon, ?detail, "daemon connection state");
        let _ = self.to_ext.try_send(ToExtension::Status { daemon, detail });
    }
}

/// Runs the bridge until Chrome closes `from_chrome`.
pub async fn run<R, W>(from_chrome: R, to_chrome: W, config: BridgeConfig) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (to_ext, ext_rx) = mpsc::channel(config.queue);
    let (to_panel, panel_rx) = mpsc::unbounded_channel();
    let shared = Arc::new(Shared {
        config,
        to_ext,
        pending: Mutex::default(),
        next_call: AtomicU64::new(1),
        control: AtomicBool::new(true),
        reregister: Notify::new(),
        shutdown: CancellationToken::new(),
        state: Mutex::default(),
        last_session: Mutex::default(),
        browser: Mutex::default(),
        working: Mutex::default(),
        drivers: Mutex::default(),
        daemon: Mutex::default(),
        to_panel,
        panel_sessions: Mutex::default(),
        panel_busy: AtomicUsize::new(0),
    });
    let forwarder = tokio::spawn(panel::forward(
        panel_rx,
        shared.to_ext.clone(),
        shared.shutdown.clone(),
    ));
    let writer = tokio::spawn(
        ext_writer(to_chrome, ext_rx, shared.shutdown.clone()).with_current_subscriber(),
    );
    let reader = tokio::spawn(ext_reader(from_chrome, shared.clone()).with_current_subscriber());
    let _ = shared
        .to_ext
        .send(ToExtension::Welcome {
            version: shared.config.client_version.clone(),
            tools: tools::descriptors().into_iter().map(|t| t.name).collect(),
            socket: Some(shared.config.socket.display().to_string()),
            browsers: shared.config.browsers.clone(),
            build: shared.config.extension_build.clone(),
        })
        .await;

    daemon_loop(&shared).await;

    shared.shutdown.cancel();
    let _ = reader.await;
    let _ = forwarder.await;
    let _ = writer.await;
    tracing::info!("bridge stopped");
    Ok(())
}

/// Runs the bridge on stdin and stdout, as Chrome starts it.
pub async fn run_stdio(config: BridgeConfig) -> anyhow::Result<()> {
    run(tokio::io::stdin(), tokio::io::stdout(), config).await
}

async fn ext_writer<W: AsyncWrite + Unpin>(
    writer: W,
    mut messages: mpsc::Receiver<ToExtension>,
    shutdown: CancellationToken,
) {
    let mut out = MessageWriter::new(writer, MAX_TO_CHROME);
    loop {
        let message = tokio::select! {
            message = messages.recv() => message,
            _ = shutdown.cancelled() => None,
        };
        let Some(message) = message else { break };
        let Ok(value) = serde_json::to_value(&message) else {
            continue;
        };
        if let Err(error) = out.send(&value).await {
            tracing::warn!(%error, "writing to Chrome failed");
            shutdown.cancel();
            break;
        }
    }
    let _ = out.shutdown().await;
}

async fn ext_reader<R: AsyncRead + Unpin>(reader: R, shared: Arc<Shared>) {
    let mut input = MessageReader::new(reader, MAX_FROM_CHROME);
    loop {
        let message = tokio::select! {
            message = input.next() => message,
            _ = shared.shutdown.cancelled() => break,
        };
        let value = match message {
            Ok(Some(value)) => value,
            Ok(None) => {
                tracing::info!("Chrome closed the connection");
                break;
            }
            Err(error) => {
                tracing::warn!(%error, "unreadable message from Chrome");
                break;
            }
        };
        match serde_json::from_value::<FromExtension>(value) {
            Ok(FromExtension::Result {
                id,
                ok,
                output,
                image,
                image_mime,
                origin,
                elapsed_ms,
            }) => {
                if let Some(tx) = shared.pending.lock().unwrap().remove(&id) {
                    let _ = tx.send(ExtReply {
                        ok,
                        output,
                        image,
                        image_mime,
                        origin,
                        elapsed_ms,
                    });
                }
            }
            Ok(FromExtension::Hello {
                version,
                control,
                browser,
                install_id,
            }) => {
                tracing::info!(?version, control, ?browser, "extension said hello");
                let browser = (browser, install_id);
                let known =
                    std::mem::replace(&mut *shared.browser.lock().unwrap(), browser.clone());
                set_control(&shared, control);
                if known != browser {
                    shared.reregister.notify_one();
                }
            }
            Ok(FromExtension::Focus) => shared.reregister.notify_one(),
            Ok(FromExtension::Control { enabled }) => set_control(&shared, enabled),
            Ok(FromExtension::Panel { id, method, params }) => {
                panel::serve(&shared, id, method, params);
            }
            Ok(FromExtension::Ping) => {}
            Ok(FromExtension::Log { level, message }) => {
                tracing::info!(target: "d1v_chrome::extension", %level, "{message}");
            }
            Err(error) => tracing::debug!(%error, "ignored a message from Chrome"),
        }
    }
    shared.shutdown.cancel();
}

fn set_control(shared: &Shared, enabled: bool) {
    if shared.control.swap(enabled, Ordering::SeqCst) != enabled {
        tracing::info!(enabled, "agent control changed in Chrome");
        shared.reregister.notify_one();
    }
}

async fn daemon_loop(shared: &Arc<Shared>) {
    let config = &shared.config;
    let mut backoff = config.reconnect_min;
    shared.set_state(DaemonState::Connecting, None);
    loop {
        let connected = tokio::select! {
            connected = ipc::connect(&config.socket) => connected,
            _ = shared.shutdown.cancelled() => return,
        };
        match connected {
            Ok(stream) => {
                let (registered, reason) = serve_daemon(stream, shared).await;
                if shared.shutdown.is_cancelled() {
                    return;
                }
                if registered {
                    backoff = config.reconnect_min;
                }
                shared.set_state(DaemonState::Unavailable, Some(reason));
            }
            Err(error) => shared.set_state(
                DaemonState::Unavailable,
                Some(format!(
                    "the d1v daemon is not running ({}: {error})",
                    config.socket.display()
                )),
            ),
        }
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = shared.shutdown.cancelled() => return,
        }
        backoff = (backoff * 2).min(config.reconnect_max);
    }
}

type RpcOutcome = Result<Value, RpcError>;

/// One connection to the daemon.
struct DaemonConn {
    tx: mpsc::Sender<String>,
    pending: Mutex<HashMap<u64, oneshot::Sender<RpcOutcome>>>,
    next_id: AtomicU64,
    closed: CancellationToken,
}

impl DaemonConn {
    /// Queues one frame. A full queue means the daemon stopped reading: give up on it.
    fn send(&self, frame: &Frame) {
        let Ok(line) = serde_json::to_string(frame) else {
            return;
        };
        if self.tx.try_send(line).is_err() {
            self.closed.cancel();
        }
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        self.send(&Frame::Request(Request {
            jsonrpc: JsonRpc,
            id,
            method: method.to_string(),
            params,
        }));
        let outcome = tokio::select! {
            outcome = rx => outcome.map_err(|_| "connection closed".to_string()),
            _ = tokio::time::sleep(timeout) => Err(format!("{method} timed out")),
            _ = self.closed.cancelled() => Err("connection closed".to_string()),
        };
        self.pending.lock().unwrap().remove(&id);
        outcome?.map_err(|error| format!("{method}: {}", error.message))
    }

    fn resolve(&self, id: u64, outcome: RpcOutcome) {
        if let Some(tx) = self.pending.lock().unwrap().remove(&id) {
            let _ = tx.send(outcome);
        }
    }

    fn respond(&self, id: u64, outcome: RpcOutcome) {
        let (result, error) = match outcome {
            Ok(value) => (Some(value), None),
            Err(error) => (None, Some(error)),
        };
        self.send(&Frame::Response(Response {
            jsonrpc: JsonRpc,
            id,
            result,
            error,
        }));
    }
}

async fn daemon_writer(
    mut write: OwnedWriteHalf,
    mut lines: mpsc::Receiver<String>,
    closed: CancellationToken,
) {
    loop {
        let line = tokio::select! {
            line = lines.recv() => line,
            _ = closed.cancelled() => None,
        };
        let Some(mut line) = line else { break };
        line.push('\n');
        if write.write_all(line.as_bytes()).await.is_err() {
            closed.cancel();
            break;
        }
    }
    let _ = write.shutdown().await;
}

async fn hello_and_register(conn: &DaemonConn, shared: &Shared) -> Result<(), String> {
    let hello = HelloParams {
        protocol: PROTOCOL_VERSION,
        client: tools::PROVIDER.to_string(),
        client_version: shared.config.client_version.clone(),
    };
    let hello = serde_json::to_value(hello).map_err(|e| e.to_string())?;
    conn.request(methods::HELLO, hello, Duration::from_secs(10))
        .await?;
    register(conn, shared).await
}

/// Registers the tools, or an empty list while the user has stopped agent control:
/// a newer registration of the same provider replaces the older one.
async fn register(conn: &DaemonConn, shared: &Shared) -> Result<(), String> {
    let enabled = shared.control.load(Ordering::SeqCst);
    let (instance, instance_id) = shared.browser.lock().unwrap().clone();
    let params = ProvidersRegisterParams {
        provider: tools::PROVIDER.to_string(),
        instance,
        instance_id,
        tools: if enabled {
            tools::descriptors()
        } else {
            Vec::new()
        },
    };
    let params = serde_json::to_value(params).map_err(|e| e.to_string())?;
    conn.request(methods::PROVIDERS_REGISTER, params, Duration::from_secs(10))
        .await?;
    tracing::info!(enabled, "registered the chrome provider");
    Ok(())
}

/// Serves one daemon connection until it drops or Chrome goes away. Returns whether
/// the provider got registered, and why the connection ended.
async fn serve_daemon(stream: ipc::Stream, shared: &Arc<Shared>) -> (bool, String) {
    let (read, write) = stream.split();
    let (tx, rx) = mpsc::channel(shared.config.queue);
    let conn = Arc::new(DaemonConn {
        tx,
        pending: Mutex::default(),
        next_id: AtomicU64::new(1),
        closed: CancellationToken::new(),
    });
    let writer =
        tokio::spawn(daemon_writer(write, rx, conn.closed.clone()).with_current_subscriber());
    let mut lines = BufReader::new(read).lines();
    let mut calls: JoinSet<()> = JoinSet::new();
    // Boxed so dropping it below releases its handle on the connection.
    let mut setup = Box::pin({
        let (conn, shared) = (conn.clone(), shared.clone());
        async move { hello_and_register(&conn, &shared).await }
    });
    let mut registered = false;
    let mut graceful = false;

    let reason = loop {
        tokio::select! {
            line = lines.next_line() => match line {
                Ok(Some(line)) => on_line(&line, &conn, shared, &mut calls),
                Ok(None) => break "the d1v daemon closed the connection".to_string(),
                Err(error) => break format!("reading from the d1v daemon failed: {error}"),
            },
            outcome = &mut setup, if !registered => match outcome {
                Ok(()) => {
                    registered = true;
                    *shared.daemon.lock().unwrap() = Some(conn.clone());
                    shared.set_state(DaemonState::Connected, None);
                }
                Err(error) => break format!("the d1v daemon refused the bridge: {error}"),
            },
            _ = shared.reregister.notified(), if registered => {
                let (conn, shared) = (conn.clone(), shared.clone());
                tokio::spawn(async move {
                    if let Err(error) = register(&conn, &shared).await {
                        tracing::warn!(%error, "re-registering failed");
                    }
                }.with_current_subscriber());
            },
            Some(_) = calls.join_next(), if !calls.is_empty() => {},
            _ = conn.closed.cancelled() => break "the connection to the d1v daemon was lost".to_string(),
            _ = shared.shutdown.cancelled() => {
                graceful = true;
                break "Chrome closed the bridge".to_string();
            }
        }
    };
    shared.daemon.lock().unwrap().take();

    if graceful {
        // Calls in flight answer the daemon with a failure; let those replies out.
        let answered = !calls.is_empty();
        let drain = async { while calls.join_next().await.is_some() {} };
        if tokio::time::timeout(Duration::from_secs(2), drain)
            .await
            .is_err()
        {
            calls.abort_all();
        }
        if answered {
            // The daemon's provider request selects between "reply arrived" and
            // "connection closed" without bias; closing right behind the reply can
            // turn it into "did not answer". Give the reply a head start.
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        // Side requests still waiting (a session title lookup) give up now.
        conn.closed.cancel();
    } else {
        // Nobody to answer: in-flight calls tell the extension to stop and end.
        conn.closed.cancel();
        let drain = async { while calls.join_next().await.is_some() {} };
        if tokio::time::timeout(Duration::from_secs(2), drain)
            .await
            .is_err()
        {
            calls.abort_all();
        }
    }
    drop(setup);
    drop(conn);
    let mut writer = writer;
    if tokio::time::timeout(Duration::from_secs(2), &mut writer)
        .await
        .is_err()
    {
        writer.abort();
    }
    tracing::info!(%reason, "daemon connection ended");
    (registered, reason)
}

fn on_line(line: &str, conn: &Arc<DaemonConn>, shared: &Arc<Shared>, calls: &mut JoinSet<()>) {
    if line.trim().is_empty() {
        return;
    }
    match serde_json::from_str::<Frame>(line) {
        Ok(Frame::Response(response)) => {
            let outcome = match (response.result, response.error) {
                (_, Some(error)) => Err(error),
                (result, None) => Ok(result.unwrap_or_default()),
            };
            conn.resolve(response.id, outcome);
        }
        Ok(Frame::Request(request)) if request.method == provider::CALL => {
            if calls.len() >= shared.config.max_in_flight {
                let busy = ProviderResult {
                    ok: false,
                    output: format!(
                        "Chrome is already working on {} calls; try again when they finish",
                        calls.len()
                    ),
                    image: None,
                    image_mime: None,
                };
                conn.respond(request.id, Ok(json!(busy)));
                return;
            }
            let (conn, shared) = (conn.clone(), shared.clone());
            calls.spawn(
                async move {
                    let id = request.id;
                    let (reply, mime) = match serde_json::from_value::<ProviderCall>(request.params)
                    {
                        Ok(call) => match call_extension(&conn, &shared, call).await {
                            Some(reply) => reply,
                            None => return,
                        },
                        Err(error) => (failure(format!("invalid provider.call: {error}")), None),
                    };
                    let mut reply = reply;
                    if reply.image.is_some() {
                        reply.image_mime = mime;
                    }
                    conn.respond(id, Ok(json!(reply)));
                }
                .with_current_subscriber(),
            );
        }
        Ok(Frame::Request(request)) => conn.respond(
            request.id,
            Err(RpcError::new(
                ErrorCode::MethodNotFound,
                format!("the chrome bridge does not serve {}", request.method),
            )),
        ),
        Ok(Frame::Notification(notification))
            if notification.method == notifications::SESSION_CHANGED =>
        {
            forward_session_state(shared, &notification.params);
            panel::on_notification(shared, &notification.method, notification.params);
        }
        Ok(Frame::Notification(notification)) => {
            panel::on_notification(shared, &notification.method, notification.params);
        }
        Err(error) => tracing::debug!(%error, "unreadable frame from the daemon"),
    }
}

fn failure(output: String) -> ProviderResult {
    ProviderResult {
        ok: false,
        output,
        image: None,
        image_mime: None,
    }
}

/// Passes a `session.changed` on to the extension for a session that used the browser
/// in its current turn, and forgets the session once the turn is over.
fn forward_session_state(shared: &Shared, session: &Value) {
    let Some(id) = session["id"].as_str() else {
        return;
    };
    let state = session["state"].as_str().unwrap_or("idle");
    {
        let mut working = shared.working.lock().unwrap();
        if !working.contains(id) {
            return;
        }
        if !matches!(state, "running" | "waiting") {
            working.remove(id);
        }
    }
    let text = |name: &str| {
        session[name]
            .as_str()
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    let _ = shared.to_ext.try_send(ToExtension::SessionState {
        session_id: id.to_string(),
        state: state.to_string(),
        title: text("title"),
        emoji: text("emoji"),
    });
}

/// Lets the extension show which session is driving the browser.
fn announce_session(conn: &Arc<DaemonConn>, shared: &Arc<Shared>, session_id: &str) {
    shared
        .drivers
        .lock()
        .unwrap()
        .insert(session_id.to_string());
    shared
        .working
        .lock()
        .unwrap()
        .insert(session_id.to_string());
    {
        let mut last = shared.last_session.lock().unwrap();
        if last.as_deref() == Some(session_id) {
            return;
        }
        *last = Some(session_id.to_string());
    }
    let _ = shared.to_ext.try_send(ToExtension::Session {
        session_id: session_id.to_string(),
        title: None,
        emoji: None,
    });
    let (conn, shared, session_id) = (conn.clone(), shared.clone(), session_id.to_string());
    tokio::spawn(
        async move {
            let params = json!({ "session_id": session_id });
            let Ok(reply) = conn
                .request(methods::SESSIONS_GET, params, Duration::from_secs(5))
                .await
            else {
                return;
            };
            let field = |name: &str| reply["session"][name].as_str().map(str::to_string);
            let (title, emoji) = (field("title"), field("emoji"));
            if title.is_some() || emoji.is_some() {
                let _ = shared.to_ext.try_send(ToExtension::Session {
                    session_id,
                    title,
                    emoji,
                });
            }
        }
        .with_current_subscriber(),
    );
}

/// Forwards one call to the extension: its result and the image's MIME type. `None`
/// when the daemon connection dropped and there is nobody left to answer.
async fn call_extension(
    conn: &Arc<DaemonConn>,
    shared: &Arc<Shared>,
    call: ProviderCall,
) -> Option<(ProviderResult, Option<String>)> {
    let started = Instant::now();
    if !tools::is_known(&call.tool) {
        return Some((failure(format!("unknown tool {}", call.tool)), None));
    }
    if !shared.control.load(Ordering::SeqCst) {
        return Some((
            failure(
                "The user stopped agent control in Chrome. Do not retry; ask the user to \
                 press Resume in the D1V extension if they want you to continue."
                    .to_string(),
            ),
            None,
        ));
    }
    announce_session(conn, shared, &call.session_id);

    let id = shared.next_call.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = oneshot::channel();
    shared.pending.lock().unwrap().insert(id, tx);
    let timeout = tools::call_timeout(&call.tool, &call.arguments, shared.config.call_timeout);
    let message = ToExtension::Call {
        id,
        tool: call.tool.clone(),
        arguments: call.arguments,
        session_id: call.session_id,
    };
    let cancel = |reason: &str| {
        let _ = shared.to_ext.try_send(ToExtension::Cancel {
            id,
            reason: reason.to_string(),
        });
    };
    let sent = tokio::select! {
        sent = shared.to_ext.send(message) => sent.is_ok(),
        _ = tokio::time::sleep(timeout) => false,
    };
    let outcome = if !sent {
        Some(Err("Chrome is not connected to the D1V bridge".to_string()))
    } else {
        tokio::select! {
            reply = rx => Some(reply.map_err(|_| "Chrome dropped the call".to_string())),
            _ = tokio::time::sleep(timeout) => {
                cancel("timeout");
                Some(Err(format!(
                    "Chrome did not answer {} within {} s; the page may still be busy",
                    call.tool,
                    timeout.as_secs()
                )))
            }
            _ = conn.closed.cancelled() => {
                cancel("the daemon connection was lost");
                None
            }
            _ = shared.shutdown.cancelled() => Some(Err(format!(
                "Chrome closed the D1V bridge before {} finished; it may or may not have taken effect",
                call.tool
            ))),
        }
    };
    shared.pending.lock().unwrap().remove(&id);
    let outcome = outcome?;
    // One line per call, for latency measurements (tests/browser/bench.mjs).
    tracing::info!(
        target: "d1v_chrome::timing",
        tool = %call.tool,
        ok = outcome.as_ref().is_ok_and(|reply| reply.ok),
        bridge_ms = started.elapsed().as_secs_f64() * 1000.0,
        extension_ms = outcome.as_ref().ok().and_then(|reply| reply.elapsed_ms).unwrap_or(-1.0),
        image_bytes = outcome.as_ref().ok().and_then(|reply| reply.image.as_ref()).map_or(0, String::len),
        "call finished"
    );
    Some(match outcome {
        Ok(reply) => {
            let output = if reply.ok || reply.origin.is_some() {
                wrap_output(&call.tool, reply.origin.as_deref(), &reply.output)
            } else {
                reply.output
            };
            (
                ProviderResult {
                    ok: reply.ok,
                    output,
                    image: reply.image,
                    image_mime: None,
                },
                reply.image_mime,
            )
        }
        Err(message) => (failure(message), None),
    })
}

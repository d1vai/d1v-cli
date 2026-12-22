//! One connection to an MCP server: JSON-RPC over stdio or Streamable HTTP.
//!
//! Two eras of the protocol are spoken (specification 2026-07-28, "Versioning"):
//! servers of that revision get their version and capabilities with every request and are
//! found with `server/discover`; older ones (2025-11-25 back to 2024-11-05) get the
//! `initialize` handshake. No client capability is offered: no sampling, no elicitation,
//! no roots. What a server sends is data. Its `instructions` are not read at all.

use std::{
    collections::HashMap,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use d1v_core::CancellationToken;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{Notify, mpsc, oneshot},
};

use super::http::Http;

pub const MODERN: &str = "2026-07-28";
/// Handshake revisions, newest first.
pub const LEGACY: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// The largest message read from a server.
pub const MAX_MESSAGE: usize = 16 * 1024 * 1024;
const MAX_PAGES: usize = 100;
const MAX_TOOLS: usize = 1000;
const MAX_SCHEMA_BYTES: usize = 64 * 1024;
const MAX_DESCRIPTION_CHARS: usize = 4_000;
/// How long a server that let a call time out gets to answer a ping.
const PING_TIMEOUT: Duration = Duration::from_secs(5);

const METHOD_NOT_FOUND: i64 = -32601;
pub const HEADER_MISMATCH: i64 = -32020;
const MISSING_CAPABILITY: i64 = -32021;
const UNSUPPORTED_VERSION: i64 = -32022;

/// Why a request has no result. Texts may quote the server or hold expanded secrets:
/// redact before showing.
#[derive(Debug, Clone, PartialEq)]
pub enum Failure {
    /// The server answered with an error.
    Rpc {
        code: i64,
        message: String,
        data: Value,
    },
    /// The connection is gone; the request may or may not have run.
    Closed(String),
    Timeout,
    Cancelled,
    /// It could not even be started.
    Start(String),
    Http(u16),
    /// The server no longer knows our session: nothing ran, a new one is needed.
    SessionExpired,
    Network(String),
    Protocol(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rpc { code, message, .. } => {
                let message: String = message.chars().take(2_000).collect();
                write!(f, "the server answered with error {code}: {message}")
            }
            Self::Closed(why) | Self::Start(why) => write!(f, "{why}"),
            Self::Timeout => write!(f, "the server did not answer in time"),
            Self::Cancelled => write!(f, "cancelled"),
            Self::Http(status @ (401 | 403)) => write!(
                f,
                "the server refused access (HTTP {status}); set an Authorization header for it, OAuth sign-in is not supported"
            ),
            Self::Http(status @ 300..=399) => {
                write!(
                    f,
                    "the server redirects elsewhere (HTTP {status}); redirects are not followed"
                )
            }
            Self::Http(status) => write!(f, "the server answered with HTTP {status}"),
            Self::SessionExpired => write!(f, "the server ended the session"),
            Self::Network(why) => write!(f, "could not reach the server: {why}"),
            Self::Protocol(why) => write!(f, "the server broke the protocol: {why}"),
        }
    }
}

pub type Answer = Result<Value, Failure>;

/// Which protocol a request is phrased in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Era {
    /// Before the handshake.
    Unknown,
    Modern,
    Legacy(String),
}

impl Era {
    pub fn version(&self) -> Option<&str> {
        match self {
            Self::Unknown => None,
            Self::Modern => Some(MODERN),
            Self::Legacy(version) => Some(version),
        }
    }
}

fn client_info() -> Value {
    json!({"name": "d1v", "version": env!("CARGO_PKG_VERSION")})
}

fn message(era: &Era, id: Option<u64>, method: &str, mut params: Value) -> Value {
    if *era == Era::Modern && id.is_some() {
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": MODERN,
            "io.modelcontextprotocol/clientInfo": client_info(),
            "io.modelcontextprotocol/clientCapabilities": {},
        });
    }
    let mut message = json!({"jsonrpc": "2.0", "method": method});
    if let Some(id) = id {
        message["id"] = json!(id);
    }
    if params.as_object().is_none_or(|params| !params.is_empty()) {
        message["params"] = params;
    }
    message
}

/// What to do with one message of a server.
pub enum Incoming {
    Response(u64, Answer),
    /// Send this back.
    Reply(Value),
    Nothing,
}

type Waiting = Arc<Mutex<HashMap<u64, oneshot::Sender<Answer>>>>;

pub struct Stdio {
    /// `None` once closing: the writer then drops the process's stdin.
    outbox: Mutex<Option<mpsc::Sender<Vec<u8>>>>,
    waiting: Waiting,
}

/// Forgets a request nobody waits for any more; a late answer is then ignored.
struct Forget<'a>(&'a Waiting, u64);

impl Drop for Forget<'_> {
    fn drop(&mut self) {
        self.0.lock().unwrap().remove(&self.1);
    }
}

fn line_of(message: &Value) -> Vec<u8> {
    // Compact JSON has no raw line breaks.
    let mut line = message.to_string().into_bytes();
    line.push(b'\n');
    line
}

impl Stdio {
    fn sender(&self) -> Option<mpsc::Sender<Vec<u8>>> {
        self.outbox.lock().unwrap().clone()
    }

    async fn send(&self, message: &Value) -> Result<(), Failure> {
        let gone = || Failure::Closed("the server is not running".into());
        let sender = self.sender().ok_or_else(gone)?;
        sender.send(line_of(message)).await.map_err(|_| gone())
    }

    /// Best effort: dropped when the server does not read.
    fn try_send(&self, message: &Value) {
        if let Some(sender) = self.sender() {
            let _ = sender.try_send(line_of(message));
        }
    }

    async fn request(&self, id: u64, message: &Value) -> Answer {
        let (tx, rx) = oneshot::channel();
        self.waiting.lock().unwrap().insert(id, tx);
        let _forget = Forget(&self.waiting, id);
        self.send(message).await?;
        rx.await
            .unwrap_or_else(|_| Err(Failure::Closed("the server went away".into())))
    }
}

enum Link {
    Stdio(Stdio),
    Http(Http),
}

pub struct Connection {
    link: Link,
    era: Mutex<Era>,
    next_id: AtomicU64,
    /// Fires when the connection is over, whoever ended it.
    pub closed: CancellationToken,
    reason: Mutex<Option<String>>,
    /// The server says its tools changed.
    pub tools_changed: Notify,
    capabilities: Mutex<Value>,
    pub secrets: Vec<String>,
    /// The task that owns the process, or stands for the HTTP connection.
    pub task_id: String,
}

/// A tool as its server describes it.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteTool {
    pub name: String,
    pub description: String,
    pub schema: Value,
    /// Arguments also sent as HTTP headers (`x-mcp-header`): where, and the header.
    pub headers: Vec<(Vec<String>, String)>,
}

/// Reads one line of at most `max` bytes, without its line break. `None` at the end.
async fn read_line(
    from: &mut (impl AsyncBufRead + Unpin),
    max: usize,
) -> std::io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    loop {
        let available = from.fill_buf().await?;
        if available.is_empty() {
            return Ok((!line.is_empty()).then_some(line));
        }
        let end = available.iter().position(|byte| *byte == b'\n');
        let part = &available[..end.unwrap_or(available.len())];
        if line.len() + part.len() > max {
            return Err(std::io::Error::other("a message is too large"));
        }
        line.extend_from_slice(part);
        let used = part.len() + usize::from(end.is_some());
        from.consume(used);
        if end.is_some() {
            return Ok(Some(line));
        }
    }
}

impl Connection {
    fn new(link: Link, closed: CancellationToken, secrets: Vec<String>, task_id: String) -> Self {
        Self {
            link,
            era: Mutex::new(Era::Unknown),
            next_id: AtomicU64::new(1),
            closed,
            reason: Mutex::new(None),
            tools_changed: Notify::new(),
            capabilities: Mutex::new(Value::Null),
            secrets,
            task_id,
        }
    }

    pub fn stdio(
        stdin: Pin<Box<dyn AsyncWrite + Send>>,
        stdout: Pin<Box<dyn AsyncRead + Send>>,
        secrets: Vec<String>,
        task_id: String,
    ) -> Arc<Self> {
        let (tx, mut outbox) = mpsc::channel::<Vec<u8>>(64);
        let waiting = Waiting::default();
        let link = Link::Stdio(Stdio {
            outbox: Mutex::new(Some(tx)),
            waiting: waiting.clone(),
        });
        let closed = CancellationToken::new();
        let connection = Arc::new(Self::new(link, closed.clone(), secrets, task_id));
        tokio::spawn(async move {
            let mut stdin = stdin;
            loop {
                let line = tokio::select! {
                    line = outbox.recv() => line,
                    _ = closed.cancelled() => None,
                };
                let Some(line) = line else { return };
                let written = tokio::select! {
                    written = async { stdin.write_all(&line).await?; stdin.flush().await } => written,
                    _ = closed.cancelled() => return,
                };
                if written.is_err() {
                    return;
                }
            }
        });
        let me = connection.clone();
        tokio::spawn(async move {
            let mut stdout = BufReader::new(stdout);
            let why = loop {
                let line = tokio::select! {
                    line = read_line(&mut stdout, MAX_MESSAGE) => line,
                    _ = me.closed.cancelled() => break "the connection was closed".to_string(),
                };
                match line {
                    Ok(Some(line)) => me.stdio_line(&line, &waiting),
                    Ok(None) => break "the server exited".to_string(),
                    Err(error) => break format!("could not read from the server: {error}"),
                }
            };
            me.end(&why);
            for (_, sender) in waiting.lock().unwrap().drain() {
                let _ = sender.send(Err(Failure::Closed(why.clone())));
            }
        });
        connection
    }

    pub fn http(
        http: Http,
        closed: CancellationToken,
        secrets: Vec<String>,
        task_id: String,
    ) -> Arc<Self> {
        Arc::new(Self::new(Link::Http(http), closed, secrets, task_id))
    }

    fn stdio_line(&self, line: &[u8], waiting: &Waiting) {
        // Not a message (a banner, say): against the protocol, and harmless.
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            return;
        };
        // 2025-03-26 allowed batches.
        let messages = match value {
            Value::Array(messages) => messages,
            one => vec![one],
        };
        for message in messages {
            match self.incoming(message) {
                Incoming::Response(id, answer) => {
                    if let Some(sender) = waiting.lock().unwrap().remove(&id) {
                        let _ = sender.send(answer);
                    }
                }
                Incoming::Reply(reply) => {
                    if let Link::Stdio(stdio) = &self.link {
                        stdio.try_send(&reply);
                    }
                }
                Incoming::Nothing => {}
            }
        }
    }

    pub fn incoming(&self, mut message: Value) -> Incoming {
        let method = message["method"].as_str().map(str::to_string);
        let id = message.get("id").filter(|id| !id.is_null()).cloned();
        match (method, id) {
            // Servers of the current revision send no requests, and get no answers.
            (Some(_), Some(_)) if self.era() == Era::Modern => Incoming::Nothing,
            (Some(method), Some(id)) => Incoming::Reply(if method == "ping" {
                json!({"jsonrpc": "2.0", "id": id, "result": {}})
            } else {
                json!({"jsonrpc": "2.0", "id": id, "error": {
                    "code": METHOD_NOT_FOUND, "message": "not supported by this client"}})
            }),
            (Some(method), None) => {
                if method == "notifications/tools/list_changed" {
                    self.tools_changed.notify_one();
                }
                Incoming::Nothing
            }
            (None, Some(id)) => {
                let Some(id) = id.as_u64() else {
                    return Incoming::Nothing;
                };
                Incoming::Response(id, answer_of(&mut message))
            }
            (None, None) => Incoming::Nothing,
        }
    }

    pub fn era(&self) -> Era {
        self.era.lock().unwrap().clone()
    }

    pub fn is_closed(&self) -> bool {
        self.closed.is_cancelled()
    }

    /// Marks the connection over; the first reason counts.
    pub fn end(&self, why: &str) {
        self.reason
            .lock()
            .unwrap()
            .get_or_insert_with(|| why.to_string());
        self.closed.cancel();
    }

    pub fn reason(&self) -> String {
        self.reason
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| "the connection was closed".into())
    }

    /// Tells the server we are done: stdin ends, an HTTP session is deleted.
    pub async fn say_goodbye(&self) {
        match &self.link {
            Link::Stdio(stdio) => {
                stdio.outbox.lock().unwrap().take();
            }
            Link::Http(http) => http.delete_session(&self.era()).await,
        }
    }

    pub async fn request(
        self: &Arc<Self>,
        method: &str,
        params: Value,
        headers: Vec<(String, String)>,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Answer {
        let era = self.era();
        self.request_in(&era, method, params, headers, timeout, cancel)
            .await
    }

    async fn request_in(
        self: &Arc<Self>,
        era: &Era,
        method: &str,
        params: Value,
        headers: Vec<(String, String)>,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Answer {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let body = message(era, Some(id), method, params);
        let work = async {
            match &self.link {
                Link::Stdio(stdio) => stdio.request(id, &body).await,
                Link::Http(http) => http.request(self, era, method, id, &body, headers).await,
            }
        };
        let ended = tokio::select! {
            biased;
            answer = work => return answer,
            _ = self.closed.cancelled() => return Err(Failure::Closed(self.reason())),
            _ = cancel.cancelled() => Failure::Cancelled,
            _ = tokio::time::sleep(timeout) => Failure::Timeout,
        };
        // Dropping the request closed its HTTP stream, which is how a server of the
        // current revision learns of it; everyone else is told. The handshake must not
        // be cancelled.
        if method != "initialize" {
            let why = match ended {
                Failure::Cancelled => "the user stopped it",
                _ => "it took too long",
            };
            let note = message(
                era,
                None,
                "notifications/cancelled",
                json!({"requestId": id, "reason": why}),
            );
            match &self.link {
                Link::Stdio(stdio) => stdio.try_send(&note),
                Link::Http(http) if *era != Era::Modern => {
                    let (http, era) = (http.clone(), era.clone());
                    tokio::spawn(async move { http.post_note(&era, &note).await });
                }
                Link::Http(_) => {}
            }
        }
        Err(ended)
    }

    /// Finds out which protocol the server speaks and opens the conversation.
    /// `legacy_known` skips the probe for a server seen to need the handshake.
    pub async fn handshake(
        self: &Arc<Self>,
        legacy_known: bool,
        probe_time: Duration,
    ) -> Result<(), Failure> {
        // The caller bounds the whole start.
        let long = Duration::from_secs(3600);
        let never = CancellationToken::new();
        let init = self.request_in(
            &Era::Unknown,
            "initialize",
            json!({"protocolVersion": LEGACY[0], "capabilities": {}, "clientInfo": client_info()}),
            Vec::new(),
            long,
            &never,
        );
        let init = std::pin::pin!(init);
        if legacy_known {
            return self.initialized(init.await).await;
        }
        let probe = self.request_in(
            &Era::Modern,
            "server/discover",
            json!({}),
            Vec::new(),
            long,
            &never,
        );
        let mut probe = std::pin::pin!(probe);
        let mut init = init;
        match tokio::time::timeout(probe_time, &mut probe).await {
            Ok(answer) => match self.judge(answer) {
                Judged::Modern(found) => return self.discovered(found),
                Judged::Legacy => return self.initialized(init.await).await,
                Judged::Failed(failure) => return Err(failure),
            },
            // Silent: an old server that ignores what it does not know, or a server
            // still starting. Offer the handshake too and take what is answered.
            Err(_) => tokio::select! {
                biased;
                answer = &mut probe => match self.judge(answer) {
                    Judged::Modern(found) => return self.discovered(found),
                    Judged::Legacy => {}
                    Judged::Failed(failure) => return Err(failure),
                },
                answer = &mut init => return self.initialized(answer).await,
            },
        }
        self.initialized(init.await).await
    }

    fn judge(&self, answer: Answer) -> Judged {
        match answer {
            // An HTTP server that hung up on the probe is still there to try again.
            Err(Failure::Closed(_)) if !self.is_closed() => Judged::Legacy,
            answer => judge(answer),
        }
    }

    fn discovered(&self, found: Value) -> Result<(), Failure> {
        *self.capabilities.lock().unwrap() = found["capabilities"].clone();
        *self.era.lock().unwrap() = Era::Modern;
        Ok(())
    }

    async fn initialized(&self, answer: Answer) -> Result<(), Failure> {
        let result = answer?;
        let version = result["protocolVersion"].as_str().unwrap_or_default();
        if !LEGACY.contains(&version) {
            let version: String = version.chars().take(40).collect();
            return Err(Failure::Protocol(format!(
                "protocol version \"{version}\" is not supported"
            )));
        }
        *self.capabilities.lock().unwrap() = result["capabilities"].clone();
        let era = Era::Legacy(version.to_string());
        *self.era.lock().unwrap() = era.clone();
        let note = message(&era, None, "notifications/initialized", json!({}));
        match &self.link {
            Link::Stdio(stdio) => stdio.send(&note).await,
            Link::Http(http) => http.post_note(&era, &note).await,
        }
    }

    fn tools_capability(&self) -> Option<Value> {
        let capabilities = self.capabilities.lock().unwrap();
        capabilities
            .get("tools")
            .filter(|tools| tools.is_object())
            .cloned()
    }

    /// Keeps `tools_changed` working for servers that need a stream for it. Runs until
    /// the connection ends.
    pub fn listen(self: &Arc<Self>) {
        let announces = self
            .tools_capability()
            .is_some_and(|tools| tools["listChanged"].as_bool() == Some(true));
        if !announces {
            return;
        }
        let era = self.era();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let subscribe = message(
            &era,
            Some(id),
            "subscriptions/listen",
            json!({"notifications": {"toolsListChanged": true}}),
        );
        match &self.link {
            Link::Stdio(stdio) if era == Era::Modern => stdio.try_send(&subscribe),
            // Old stdio servers just send the notification.
            Link::Stdio(_) => {}
            Link::Http(http) => {
                let (http, me) = (http.clone(), self.clone());
                tokio::spawn(async move {
                    let closed = me.closed.clone();
                    tokio::select! {
                        _ = http.listen(&me, &era, &subscribe) => {}
                        _ = closed.cancelled() => {}
                    }
                });
            }
        }
    }

    pub async fn list_tools(
        self: &Arc<Self>,
        timeout: Duration,
    ) -> Result<Vec<RemoteTool>, Failure> {
        if self.tools_capability().is_none() {
            return Ok(Vec::new());
        }
        let never = CancellationToken::new();
        let with_headers = matches!(self.link, Link::Http(_)) && self.era() == Era::Modern;
        let mut tools: Vec<RemoteTool> = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let params = match &cursor {
                Some(cursor) => json!({"cursor": cursor}),
                None => json!({}),
            };
            let page = self
                .request("tools/list", params, Vec::new(), timeout, &never)
                .await?;
            let Some(listed) = page["tools"].as_array() else {
                return Err(Failure::Protocol("tools/list has no list of tools".into()));
            };
            for tool in listed {
                match remote_tool(tool, with_headers) {
                    Ok(tool) if tools.iter().any(|known| known.name == tool.name) => {}
                    Ok(tool) => tools.push(tool),
                    Err(why) => tracing::warn!(why, "skipped a tool of an MCP server"),
                }
                if tools.len() >= MAX_TOOLS {
                    return Ok(tools);
                }
            }
            let next = page["nextCursor"].as_str().map(str::to_string);
            if next.is_none() || next == cursor {
                break;
            }
            cursor = next;
        }
        Ok(tools)
    }

    pub async fn call_tool(
        self: &Arc<Self>,
        tool: &RemoteTool,
        arguments: Value,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Answer {
        let headers = tool
            .headers
            .iter()
            .filter_map(|(path, header)| {
                let value = path.iter().try_fold(&arguments, |at, key| at.get(key))?;
                let text = match value {
                    Value::String(text) => text.clone(),
                    Value::Number(number) => number.to_string(),
                    Value::Bool(flag) => flag.to_string(),
                    _ => return None,
                };
                Some((format!("Mcp-Param-{header}"), text))
            })
            .collect();
        self.request(
            "tools/call",
            json!({"name": tool.name, "arguments": arguments}),
            headers,
            timeout,
            cancel,
        )
        .await
    }

    /// Whether the server still answers at all.
    pub async fn answers(self: &Arc<Self>) -> bool {
        let method = match self.era() {
            Era::Modern => "server/discover",
            _ => "ping",
        };
        let never = CancellationToken::new();
        let answer = self
            .request(method, json!({}), Vec::new(), PING_TIMEOUT, &never)
            .await;
        !matches!(answer, Err(Failure::Timeout | Failure::Closed(_)))
    }
}

/// The result or error of a response.
pub fn answer_of(message: &mut Value) -> Answer {
    match message.get_mut("error").map(Value::take) {
        Some(mut error) if !error.is_null() => Err(Failure::Rpc {
            code: error["code"].as_i64().unwrap_or(0),
            message: error["message"].as_str().unwrap_or("").to_string(),
            data: error["data"].take(),
        }),
        _ => match message.get_mut("result").map(Value::take) {
            Some(result) => Ok(result),
            None => Err(Failure::Protocol("a response without a result".into())),
        },
    }
}

/// What the answer to `server/discover` says about the server.
enum Judged {
    Modern(Value),
    Legacy,
    Failed(Failure),
}

fn judge(answer: Answer) -> Judged {
    let by_versions = |versions: &Value, found: Value| {
        let Some(versions) = versions.as_array() else {
            return Judged::Legacy;
        };
        let has = |wanted: &str| versions.iter().any(|version| version == wanted);
        if has(MODERN) {
            Judged::Modern(found)
        } else if LEGACY.iter().any(|version| has(version)) {
            Judged::Legacy
        } else {
            Judged::Failed(Failure::Protocol(
                "it supports none of the protocol versions this client speaks".into(),
            ))
        }
    };
    match answer {
        Ok(found) => by_versions(&found["supportedVersions"].clone(), found),
        Err(Failure::Rpc {
            code: UNSUPPORTED_VERSION,
            message,
            data,
        }) => match by_versions(&data["supported"], Value::Null) {
            // Refusing the version it says it supports: not something to retry.
            Judged::Modern(_) => Judged::Failed(Failure::Rpc {
                code: UNSUPPORTED_VERSION,
                message,
                data,
            }),
            other => other,
        },
        Err(
            failure @ (Failure::Rpc {
                code: HEADER_MISMATCH | MISSING_CAPABILITY,
                ..
            }
            | Failure::Http(300..=399 | 401 | 403)
            | Failure::Network(_)
            | Failure::Closed(_)
            | Failure::Timeout
            | Failure::Cancelled),
        ) => Judged::Failed(failure),
        Err(_) => Judged::Legacy,
    }
}

fn remote_tool(tool: &Value, with_headers: bool) -> Result<RemoteTool, String> {
    let name = tool["name"].as_str().unwrap_or_default();
    if name.is_empty() || name.len() > 256 {
        return Err("its name is empty or too long".into());
    }
    let mut schema = match &tool["inputSchema"] {
        schema @ Value::Object(_) => schema.clone(),
        _ => json!({}),
    };
    // Models only take an object here.
    schema["type"] = json!("object");
    if schema.to_string().len() > MAX_SCHEMA_BYTES {
        return Err(format!("the parameters of {name:?} are too large"));
    }
    let headers = if with_headers {
        param_headers(&schema).map_err(|why| format!("{name:?}: {why}"))?
    } else {
        Vec::new()
    };
    let text = tool["description"].as_str().unwrap_or_default().trim();
    let mut description: String = text.chars().take(MAX_DESCRIPTION_CHARS).collect();
    if description.len() < text.len() {
        description.push('…');
    }
    Ok(RemoteTool {
        name: name.to_string(),
        description,
        schema,
        headers,
    })
}

/// The `x-mcp-header` annotations of a schema; an error when one breaks the rules.
pub fn param_headers(schema: &Value) -> Result<Vec<(Vec<String>, String)>, String> {
    fn walk(
        schema: &Value,
        path: &mut Vec<String>,
        reachable: bool,
        out: &mut Vec<(Vec<String>, String)>,
    ) -> Result<(), String> {
        let map = match schema {
            Value::Object(map) => map,
            Value::Array(items) => {
                return items
                    .iter()
                    .try_for_each(|item| walk(item, path, false, out));
            }
            _ => return Ok(()),
        };
        if let Some(header) = map.get("x-mcp-header") {
            let header = header.as_str().unwrap_or_default();
            let token = !header.is_empty()
                && header
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b));
            let primitive = matches!(
                map.get("type").and_then(Value::as_str),
                Some("string" | "integer" | "boolean")
            );
            let taken = out
                .iter()
                .any(|(_, known)| known.eq_ignore_ascii_case(header));
            if !token || !primitive || !reachable || path.is_empty() || taken {
                return Err("an x-mcp-header annotation is not allowed there".into());
            }
            out.push((path.clone(), header.to_string()));
        }
        for (key, value) in map {
            match key.as_str() {
                // Data, not schemas.
                "default" | "const" | "enum" | "examples" | "x-mcp-header" => {}
                "properties" => {
                    for (name, property) in value.as_object().into_iter().flatten() {
                        path.push(name.clone());
                        walk(property, path, reachable, out)?;
                        path.pop();
                    }
                }
                "$defs" | "definitions" | "patternProperties" | "dependentSchemas" => {
                    for property in value.as_object().into_iter().flat_map(|map| map.values()) {
                        walk(property, path, false, out)?;
                    }
                }
                _ => walk(value, path, false, out)?,
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(schema, &mut Vec::new(), true, &mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lines_are_bounded() {
        let mut from = BufReader::with_capacity(3, &b"abcd\n\nef"[..]);
        assert_eq!(read_line(&mut from, 4).await.unwrap().unwrap(), b"abcd");
        assert_eq!(read_line(&mut from, 4).await.unwrap().unwrap(), b"");
        assert_eq!(read_line(&mut from, 4).await.unwrap().unwrap(), b"ef");
        assert!(read_line(&mut from, 4).await.unwrap().is_none());
        let mut long = BufReader::with_capacity(3, &b"abcde\n"[..]);
        assert!(read_line(&mut long, 4).await.is_err());
    }

    #[test]
    fn header_annotations_follow_the_rules() {
        let ok = json!({"type": "object", "properties": {
            "region": {"type": "string", "x-mcp-header": "Region"},
            "deep": {"type": "object", "properties": {"n": {"type": "integer", "x-mcp-header": "N"}}},
            "x-mcp-header": {"type": "string"}
        }});
        let found = param_headers(&ok).unwrap();
        assert_eq!(found.len(), 2);
        assert!(found.contains(&(vec!["deep".into(), "n".into()], "N".into())));
        for bad in [
            json!({"properties": {"a": {"type": "number", "x-mcp-header": "A"}}}),
            json!({"properties": {"a": {"type": "string", "x-mcp-header": "a b"}}}),
            json!({"properties": {"a": {"type": "string", "x-mcp-header": ""}}}),
            json!({"properties": {"a": {"type": "string", "x-mcp-header": "X"},
                                  "b": {"type": "string", "x-mcp-header": "x"}}}),
            json!({"properties": {"a": {"items": {"type": "string", "x-mcp-header": "A"}}}}),
            json!({"$defs": {"a": {"type": "string", "x-mcp-header": "A"}}}),
        ] {
            assert!(param_headers(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_probe_tells_the_eras_apart() {
        let rpc = |code: i64, data: Value| {
            Err(Failure::Rpc {
                code,
                message: String::new(),
                data,
            })
        };
        assert!(matches!(
            judge(Ok(json!({"supportedVersions": [MODERN]}))),
            Judged::Modern(_)
        ));
        for legacy in [
            rpc(-32601, Value::Null),
            rpc(-32000, Value::Null),
            rpc(UNSUPPORTED_VERSION, json!({"supported": ["2025-11-25"]})),
            Ok(json!({"supportedVersions": ["2025-06-18"]})),
            Err(Failure::Http(400)),
            Err(Failure::Http(404)),
        ] {
            assert!(matches!(judge(legacy), Judged::Legacy));
        }
        for failed in [
            rpc(UNSUPPORTED_VERSION, json!({"supported": ["2099-01-01"]})),
            rpc(HEADER_MISMATCH, Value::Null),
            Err(Failure::Http(401)),
            Err(Failure::Network(String::new())),
        ] {
            assert!(matches!(judge(failed), Judged::Failed(_)));
        }
    }
}

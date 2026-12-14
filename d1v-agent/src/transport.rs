//! What the three model clients share: SSE framing, the request/stream driver (cancel,
//! idle timeout, HTTP error bodies, `retry-after`), error classification (spec 5.5) and
//! the in-process memo of opaque reasoning that must be replayed verbatim.
//!
//! Retries themselves belong to the turn loop ([`crate::agent`]); a client sends exactly
//! one request per call.

use std::{
    collections::{HashMap, VecDeque},
    sync::{LazyLock, Mutex},
    time::Duration,
};

use d1v_core::{CancellationToken, LlmError, ToolCallRequest};
use d1v_proto::StreamChannel;
use futures_util::StreamExt;
use regex::{Regex, RegexSet};
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;

/// DSH `DEFAULT_STREAM_IDLE_TIMEOUT_MS`.
pub const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
/// Longest error body kept in an [`LlmError`].
const ERROR_BODY_MAX: usize = 4_000;
/// Longest non-SSE body kept for parsing as plain JSON.
const RAW_BODY_MAX: usize = 1 << 20;

pub(crate) type Delta = (StreamChannel, String);

// ---------------------------------------------------------------------------------------
// SSE framing

/// One dispatched server-sent event.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SseEvent {
    /// The `event:` field, when the server sent one.
    pub event: Option<String>,
    pub data: String,
}

/// SSE framing. Bytes may be split anywhere, including inside a UTF-8 sequence: lines
/// are decoded only once complete. Also keeps the start of the body while it does not
/// look like SSE, so a plain JSON reply (an error object, a non-streamed completion)
/// can still be read.
#[derive(Default)]
pub(crate) struct SseFramer {
    buffer: Vec<u8>,
    event: Option<String>,
    data: Option<String>,
    /// Every `data:` payload dispatched so far.
    events: usize,
    raw: Vec<u8>,
}

impl SseFramer {
    pub(crate) fn feed(&mut self, bytes: &[u8]) -> Vec<SseEvent> {
        if self.events == 0 && self.data.is_none() && self.raw.len() < RAW_BODY_MAX {
            self.raw.extend_from_slice(bytes);
        }
        self.buffer.extend_from_slice(bytes);
        let mut out = Vec::new();
        while let Some(position) = self.buffer.iter().position(|byte| *byte == b'\n') {
            let mut line: Vec<u8> = self.buffer.drain(..=position).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            let line = String::from_utf8_lossy(&line).into_owned();
            self.line(&line, &mut out);
        }
        out
    }

    /// The whole body, when nothing in it was SSE and it starts like a JSON object.
    pub(crate) fn plain_body(&self) -> Option<String> {
        if self.events != 0 || self.data.is_some() {
            return None;
        }
        let raw = String::from_utf8_lossy(&self.raw).into_owned();
        raw.trim_start()
            .starts_with('{')
            .then(|| raw.trim().to_string())
    }

    /// Ends the stream: the trailing unterminated line and pending event, if any.
    pub(crate) fn finish(&mut self) -> Vec<SseEvent> {
        let mut out = Vec::new();
        let rest = std::mem::take(&mut self.buffer);
        let rest = String::from_utf8_lossy(&rest).into_owned();
        if !rest.is_empty() {
            self.line(&rest, &mut out);
        }
        self.dispatch(&mut out);
        out
    }

    fn line(&mut self, line: &str, out: &mut Vec<SseEvent>) {
        if line.is_empty() {
            self.dispatch(out);
            return;
        }
        if line.starts_with(':') {
            return;
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        match field {
            "data" => match &mut self.data {
                Some(data) => {
                    data.push('\n');
                    data.push_str(value);
                }
                None => self.data = Some(value.to_string()),
            },
            "event" => self.event = Some(value.to_string()),
            _ => {}
        }
    }

    fn dispatch(&mut self, out: &mut Vec<SseEvent>) {
        let event = self.event.take();
        let Some(data) = self.data.take() else {
            return;
        };
        self.events += 1;
        out.push(SseEvent { event, data });
    }
}

// ---------------------------------------------------------------------------------------
// Request driver

/// A protocol's stream assembler, fed raw body bytes.
pub(crate) trait StreamDecoder {
    type Output;
    fn feed(&mut self, bytes: &[u8]) -> Result<Vec<Delta>, LlmError>;
    /// The protocol's own end-of-stream marker was seen; stop reading.
    fn is_done(&self) -> bool;
    /// Ends the stream. Returns deltas from a trailing unterminated event and the reply.
    fn finish(self) -> (Vec<Delta>, Result<Self::Output, LlmError>);
}

/// How a protocol reads a non-2xx reply: status, `retry-after` in ms, body.
pub(crate) type HttpClassifier = fn(u16, Option<u64>, &str) -> LlmError;

/// Sends `builder` and streams the reply through `decoder`. Deltas go to `deltas` as
/// they are decoded.
pub(crate) async fn stream_request<D: StreamDecoder>(
    builder: reqwest::RequestBuilder,
    mut decoder: D,
    deltas: &UnboundedSender<Delta>,
    cancel: &CancellationToken,
    idle_timeout: Duration,
    classify: HttpClassifier,
) -> Result<D::Output, LlmError> {
    let response = tokio::select! {
        _ = cancel.cancelled() => return Err(LlmError::Cancelled),
        sent = builder.send() => sent.map_err(|error| LlmError::Transport(error_chain(&error)))?,
    };

    let status = response.status().as_u16();
    if !response.status().is_success() {
        let retry_after = retry_after_ms(response.headers());
        let text = tokio::select! {
            _ = cancel.cancelled() => return Err(LlmError::Cancelled),
            text = tokio::time::timeout(Duration::from_secs(30), response.text()) => {
                text.ok().and_then(Result::ok).unwrap_or_default()
            }
        };
        return Err(classify(status, retry_after, &text));
    }

    let mut stream = response.bytes_stream();
    loop {
        let next = tokio::select! {
            _ = cancel.cancelled() => return Err(LlmError::Cancelled),
            next = tokio::time::timeout(idle_timeout, stream.next()) => next,
        };
        match next {
            Err(_) => {
                return Err(LlmError::Transport(format!(
                    "no data from the provider for {} s",
                    idle_timeout.as_secs()
                )));
            }
            Ok(None) => break,
            Ok(Some(Err(error))) => return Err(LlmError::Transport(error_chain(&error))),
            Ok(Some(Ok(bytes))) => {
                for delta in decoder.feed(&bytes)? {
                    let _ = deltas.send(delta);
                }
                if decoder.is_done() {
                    break;
                }
            }
        }
    }
    let (tail, response) = decoder.finish();
    for delta in tail {
        let _ = deltas.send(delta);
    }
    response
}

pub(crate) fn error_chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(inner) = source {
        text.push_str(": ");
        text.push_str(&inner.to_string());
        source = inner.source();
    }
    text
}

pub(crate) fn retry_after_ms(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    if let Some(ms) = header("retry-after-ms").and_then(|value| value.trim().parse::<f64>().ok())
        && ms >= 0.0
    {
        return Some(ms as u64);
    }
    header("retry-after")
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|secs| *secs >= 0.0)
        .map(|secs| (secs * 1000.0) as u64)
}

// ---------------------------------------------------------------------------------------
// Error classification

/// OC `isContextOverflowMessage` patterns (spec 5.5).
static OVERFLOW: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new(
        [
            r"prompt is too long",
            r"input is too long for (?:the )?(?:requested|selected) model",
            r"too large for the model'?s configured input limit",
            r"input tokens exceeds? the model'?s? context limit",
            r"exceeded this model context window limit",
            r"exceeds the context window",
            r"exceeds (?:the )?(?:model'?s )?maximum context length(?: of [\d,]+ tokens?|\s*\([\d,]+\))",
            r"input token count.*exceeds the maximum",
            r"number of input tokens exceeds maximum length",
            r"tokens in request more than max tokens allowed",
            r"maximum prompt length is \d+",
            r"reduce the length of the messages",
            r"requested input length \d+ exceeds maximum input length",
            r"maximum context length is \d+ tokens",
            r"exceeds (?:the )?maximum allowed input length of [\d,]+ tokens?",
            r"input(?: \(\d+ tokens\))? is longer than the model'?s context length",
            r"exceeds the limit of \d+",
            r"exceeds the available context size",
            r"greater than the context length",
            r"`inputs` tokens \+ `max_new_tokens` must be <= \d+",
            r"context window exceeds limit",
            r"context window exceeded",
            r"exceeded model token limit",
            r"context[_ ]length[_ ]exceeded",
            r"context length is only \d+ tokens",
            r"input length.*exceeds.*context length",
            r"prompt (?:too long|exceeds max length|超长)",
            r"too large for model with \d+ maximum context length",
            r"prompt has [\d,]+ tokens?, but the configured context size is [\d,]+ tokens?",
            r"model_context_window_exceeded",
            r"range of input length should be",
            r"too many tokens",
            r"token limit exceeded",
        ]
        .map(|pattern| format!("(?i){pattern}")),
    )
    .expect("overflow patterns compile")
});

/// Phrases that look like an overflow but are not (spec 5.5, bug 9).
static NOT_OVERFLOW: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new(
        [
            r"^(throttling error|service unavailable):",
            r"rate limit",
            r"too many requests",
            r"\brequest size exceeds the limit of\b",
            r"\brequest bodies must be at most\b",
            r"max[_ ]tokens must be less than",
            r"too many tokens(?: per day)?, please wait",
        ]
        .map(|pattern| format!("(?i){pattern}")),
    )
    .expect("exclusion patterns compile")
});

/// Request-body size caps, checked before overflow (bug 10).
pub(crate) static PAYLOAD_TOO_LARGE: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new(
        [
            r"request entity too large",
            r"payload too large",
            r"request too large",
            r"\brequest body(?: is)? too large\b",
            r"request_too_large",
        ]
        .map(|pattern| format!("(?i){pattern}")),
    )
    .expect("payload patterns compile")
});

pub(crate) static QUOTA: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)insufficient[_ ]quota|exceeded your current quota|quota (?:exceeded|exhausted)|billing|insufficient (?:balance|credit)")
        .expect("quota pattern compiles")
});

static OVERFLOW_CODES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"context_length_exceeded|model_context_window_exceeded")
        .expect("code pattern compiles")
});

/// True when `text` reads as a context-window overflow.
pub fn is_context_overflow(text: &str) -> bool {
    let text = text.trim();
    !NOT_OVERFLOW.is_match(text) && (OVERFLOW.is_match(text) || OVERFLOW_CODES.is_match(text))
}

/// OC: a context overflow and an oversized request body (413, or a payload-size message
/// on anything but a 429) both go to compaction rather than to the retry policy.
pub(crate) fn needs_compaction(error: &LlmError) -> bool {
    match error {
        LlmError::ContextOverflow(_) => true,
        LlmError::Http { status: 413, .. } => true,
        LlmError::Http { status, body } => *status != 429 && PAYLOAD_TOO_LARGE.is_match(body),
        _ => false,
    }
}

/// Wording of OC's `UNREACHABLE_CODES` (`ENOTFOUND`, `EAI_AGAIN`, `ENETUNREACH`,
/// `EHOSTUNREACH`, `ENETDOWN`) as the system and the HTTP client report them. A refused
/// connection is not among them.
static UNREACHABLE: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new(
        [
            r"dns error",
            r"failed to lookup address",
            r"nodename nor servname provided",
            r"name or service not known",
            r"temporary failure in name resolution",
            r"network is unreachable",
            r"no route to host",
            r"host is unreachable",
            r"network is down",
            r"\b(?:ENOTFOUND|EAI_AGAIN|ENETUNREACH|EHOSTUNREACH|ENETDOWN)\b",
        ]
        .map(|pattern| format!("(?i){pattern}")),
    )
    .expect("unreachable patterns compile")
});

/// True when no network path to the provider exists (OC's separate one-hour budget).
pub(crate) fn is_unreachable(error: &LlmError) -> bool {
    matches!(error, LlmError::Transport(message) if UNREACHABLE.is_match(message))
}

/// True when the request never reached the endpoint: no network path (see
/// [`is_unreachable`]), or the connection itself failed (refused, or the TCP connect
/// gave up). Nothing was sent, so nothing was streamed.
pub fn cannot_connect(error: &LlmError) -> bool {
    if is_unreachable(error) {
        return true;
    }
    let LlmError::Transport(message) = error else {
        return false;
    };
    let message = message.to_ascii_lowercase();
    message.contains("connection refused") || message.contains("tcp connect error")
}

/// True for a request that timed out: a 408, the client's own timeout, or a stream that
/// went quiet for longer than the idle timeout (OC `MAX_TIMEOUT_RETRIES`).
pub(crate) fn is_timeout(error: &LlmError) -> bool {
    let LlmError::Transport(message) = error else {
        return false;
    };
    let message = message.to_lowercase();
    message.contains("timed out") || message.starts_with("no data from the provider for")
}

pub(crate) fn excerpt(text: &str) -> String {
    let text = text.trim();
    if text.len() <= ERROR_BODY_MAX {
        return text.to_string();
    }
    let mut end = ERROR_BODY_MAX;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// `error.message` of a JSON error body, else the body itself.
fn error_message(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| {
            let error = value.get("error")?;
            error
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| error.as_str().map(str::to_string))
        })
        .unwrap_or_else(|| excerpt(body))
}

/// A non-2xx reply of an OpenAI-style endpoint (also used for Anthropic, whose error
/// bodies share the `{"error": {"message": ...}}` shape).
pub(crate) fn classify_http(status: u16, retry_after_ms: Option<u64>, body: &str) -> LlmError {
    match status {
        401 | 403 => LlmError::Auth(excerpt(&error_message(body))),
        429 if QUOTA.is_match(body) => LlmError::Http {
            status,
            body: excerpt(body),
        },
        429 => LlmError::RateLimited { retry_after_ms },
        408 => LlmError::Transport(format!("request timed out (408): {}", excerpt(body))),
        400..=499 => {
            if body.trim().is_empty() && matches!(status, 400 | 413) {
                LlmError::ContextOverflow(format!("{status} (no body)"))
            } else if PAYLOAD_TOO_LARGE.is_match(body) {
                LlmError::Http {
                    status,
                    body: excerpt(body),
                }
            } else if is_context_overflow(body) {
                LlmError::ContextOverflow(excerpt(&error_message(body)))
            } else {
                LlmError::Http {
                    status,
                    body: excerpt(body),
                }
            }
        }
        // OC: a server error that says when to come back is retried no earlier.
        500.. if let Some(retry_after_ms) = retry_after_ms => LlmError::ServerBusy {
            status,
            body: excerpt(body),
            retry_after_ms,
        },
        _ => LlmError::Http {
            status,
            body: excerpt(body),
        },
    }
}

/// An `{"error": ...}` object inside an otherwise successful Chat Completions stream.
pub(crate) fn classify_stream_error(error: &Value) -> LlmError {
    let text = error.to_string();
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| error.as_str().map(str::to_string).unwrap_or(text.clone()));
    let code = error
        .get("code")
        .and_then(|code| code.as_u64().or_else(|| code.as_str()?.parse().ok()))
        .filter(|code| (400..600).contains(code))
        .map(|code| code as u16);
    if PAYLOAD_TOO_LARGE.is_match(&text) {
        return LlmError::Http {
            status: code.unwrap_or(413),
            body: excerpt(&message),
        };
    }
    if code != Some(429) && is_context_overflow(&text) {
        return LlmError::ContextOverflow(excerpt(&message));
    }
    if matches!(code, Some(401 | 403)) {
        return LlmError::Auth(excerpt(&message));
    }
    let lower = text.to_lowercase();
    if !QUOTA.is_match(&text)
        && (code == Some(429) || lower.contains("rate limit") || lower.contains("rate_limit"))
    {
        return LlmError::RateLimited {
            retry_after_ms: None,
        };
    }
    LlmError::Http {
        status: code.unwrap_or(500),
        body: excerpt(&message),
    }
}

// ---------------------------------------------------------------------------------------
// Opaque reasoning memo

/// Entries kept per client before the oldest is forgotten.
const MEMO_CAPACITY: usize = 4_096;

/// Provider items that must go back to the provider exactly as received (Responses
/// reasoning items with `encrypted_content`, Anthropic thinking blocks with signatures),
/// keyed by the assistant message they belong to.
///
/// The turn loop rebuilds history from logged events, which carry reasoning text only,
/// so the client remembers the opaque items for the life of the process. After a daemon
/// restart they are gone and the message is replayed without them.
#[derive(Default)]
pub(crate) struct ReplayMemo {
    inner: Mutex<MemoInner>,
}

/// Items by key, and keys in insertion order for eviction.
type MemoInner = (HashMap<String, Vec<Value>>, VecDeque<String>);

impl ReplayMemo {
    /// The key of an assistant message: its tool-call ids, else a hash of its text.
    pub(crate) fn key(text: &str, calls: &[ToolCallRequest]) -> Option<String> {
        if !calls.is_empty() {
            let ids: Vec<&str> = calls.iter().map(|call| call.id.as_str()).collect();
            return Some(format!("calls:{}", ids.join("\u{1f}")));
        }
        if text.is_empty() {
            return None;
        }
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut hasher);
        Some(format!("text:{:016x}:{}", hasher.finish(), text.len()))
    }

    pub(crate) fn insert(&self, key: String, items: Vec<Value>) {
        let mut inner = self.inner.lock().unwrap();
        let (map, order) = &mut *inner;
        if map.insert(key.clone(), items).is_none() {
            order.push_back(key);
        }
        while order.len() > MEMO_CAPACITY {
            if let Some(oldest) = order.pop_front() {
                map.remove(&oldest);
            }
        }
    }

    pub(crate) fn get(&self, key: &str) -> Option<Vec<Value>> {
        self.inner.lock().unwrap().0.get(key).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framer_keeps_event_names_and_joins_data_lines() {
        let mut framer = SseFramer::default();
        let text = "event: a\ndata: 1\ndata: 2\n\n: c\n\ndata: x\r\n\r\nevent: tail\ndata: t";
        let mut events = Vec::new();
        for piece in text.as_bytes().chunks(3) {
            events.extend(framer.feed(piece));
        }
        events.extend(framer.finish());
        assert_eq!(
            events,
            vec![
                SseEvent {
                    event: Some("a".into()),
                    data: "1\n2".into()
                },
                SseEvent {
                    event: None,
                    data: "x".into()
                },
                SseEvent {
                    event: Some("tail".into()),
                    data: "t".into()
                },
            ]
        );
        assert!(framer.plain_body().is_none());

        let mut framer = SseFramer::default();
        framer.feed(b" {\"error\":1}");
        assert_eq!(framer.plain_body().as_deref(), Some("{\"error\":1}"));
    }

    #[test]
    fn failure_classes_for_retry_and_recovery() {
        let transport = |text: &str| LlmError::Transport(text.into());
        assert!(is_unreachable(&transport(
            "error sending request: client error (Connect): dns error: failed to lookup address information: nodename nor servname provided, or not known"
        )));
        assert!(is_unreachable(&transport(
            "connect error: Network is unreachable (os error 51)"
        )));
        assert!(!is_unreachable(&transport(
            "connect error: Connection refused (os error 61)"
        )));
        assert!(!is_unreachable(&LlmError::Http {
            status: 502,
            body: "dns error".into()
        }));
        assert!(is_timeout(&transport("request timed out (408): ")));
        assert!(is_timeout(&transport(
            "no data from the provider for 300 s"
        )));
        assert!(!is_timeout(&transport("connection reset by peer")));
        assert!(needs_compaction(&LlmError::ContextOverflow("x".into())));
        assert!(needs_compaction(&classify_http(413, None, "nginx says no")));
        assert!(needs_compaction(&classify_http(
            400,
            None,
            r#"{"error":{"message":"request body too large"}}"#
        )));
        assert!(!needs_compaction(&classify_http(429, None, "slow down")));
        assert!(!needs_compaction(&LlmError::Http {
            status: 429,
            body: "request too large".into()
        }));
    }

    #[test]
    fn memo_is_bounded_and_keyed_by_calls_or_text() {
        let call = |id: &str| ToolCallRequest {
            id: id.into(),
            name: "n".into(),
            arguments: String::new(),
        };
        assert_eq!(ReplayMemo::key("", &[]), None);
        assert_ne!(
            ReplayMemo::key("x", &[call("a")]),
            ReplayMemo::key("x", &[call("b")])
        );
        assert_ne!(ReplayMemo::key("x", &[]), ReplayMemo::key("y", &[]));
        let memo = ReplayMemo::default();
        for index in 0..MEMO_CAPACITY + 1 {
            memo.insert(format!("k{index}"), vec![Value::from(index)]);
        }
        assert!(memo.get("k0").is_none());
        assert_eq!(memo.get("k1"), Some(vec![Value::from(1)]));
    }
}

/// A local HTTP server answering each connection with the next canned reply. No network.
#[cfg(test)]
pub(crate) mod fake_server {
    use serde_json::Value;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// One recorded request: the head (request line and headers) and the JSON body.
    #[derive(Debug, Clone)]
    pub struct Recorded {
        pub head: String,
        pub body: Value,
    }

    impl Recorded {
        /// A header value, by case-insensitive name.
        pub fn header(&self, name: &str) -> Option<String> {
            self.head.lines().find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.trim()
                    .eq_ignore_ascii_case(name)
                    .then(|| value.trim().to_string())
            })
        }
    }

    /// A 200 SSE reply that ends when the connection closes.
    pub fn sse(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}"
        )
    }

    /// A non-2xx reply with extra header lines (`name: value\r\n` each).
    pub fn error(status: u16, headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status} Error\r\n{headers}content-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    async fn read_request(socket: &mut tokio::net::TcpStream) -> Recorded {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            let read = socket.read(&mut chunk).await.unwrap();
            assert!(read > 0, "client closed early");
            buffer.extend_from_slice(&chunk[..read]);
            if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buffer[..end]).to_string();
                let length: usize = head
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().ok())?
                    })
                    .unwrap_or(0);
                while buffer.len() < end + 4 + length {
                    let read = socket.read(&mut chunk).await.unwrap();
                    buffer.extend_from_slice(&chunk[..read]);
                }
                let body = serde_json::from_slice(&buffer[end + 4..end + 4 + length])
                    .unwrap_or(Value::Null);
                return Recorded { head, body };
            }
        }
    }

    /// Serves `replies` in order, one per connection, written in 13-byte pieces. Returns
    /// the base address (`http://127.0.0.1:port`) and a handle yielding the requests.
    pub async fn serve(replies: Vec<String>) -> (String, tokio::task::JoinHandle<Vec<Recorded>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let mut seen = Vec::new();
            for reply in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                seen.push(read_request(&mut socket).await);
                for piece in reply.as_bytes().chunks(13) {
                    if socket.write_all(piece).await.is_err() {
                        break;
                    }
                    let _ = socket.flush().await;
                }
                let _ = socket.shutdown().await;
            }
            seen
        });
        (format!("http://{address}"), handle)
    }

    pub fn http() -> reqwest::Client {
        reqwest::Client::builder().no_proxy().build().unwrap()
    }
}

#[cfg(test)]
mod server_busy_tests {
    use super::classify_http;
    use d1v_core::LlmError;

    #[test]
    fn a_server_error_with_retry_after_says_when_to_come_back() {
        let error = classify_http(503, Some(12_000), "overloaded");
        assert!(matches!(
            error,
            LlmError::ServerBusy {
                status: 503,
                retry_after_ms: 12_000,
                ..
            }
        ));
        assert!(error.is_retryable());
        assert_eq!(error.retry_after_ms(), Some(12_000));
        assert!(matches!(
            classify_http(503, None, "overloaded"),
            LlmError::Http { status: 503, .. }
        ));
    }
}

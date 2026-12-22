//! The Streamable HTTP transport: every message is a POST; an answer is one JSON object
//! or a stream of server-sent events. Redirects are not followed: only the address the
//! user knows about is contacted, and only it gets the configured headers.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use reqwest::{
    RequestBuilder, Response, StatusCode, Url,
    header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue},
};
use serde_json::Value;

use super::client::{Answer, Connection, Era, Failure, Incoming, MAX_MESSAGE, answer_of};

const SESSION: &str = "mcp-session-id";
const VERSION: &str = "mcp-protocol-version";
const EVENT_STREAM: &str = "text/event-stream";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Notifications and the farewell do not hold anything up for longer.
const NOTE_TIMEOUT: Duration = Duration::from_secs(5);
/// What the error page of a failed request may weigh.
const MAX_ERROR_BYTES: usize = 64 * 1024;
/// The longest pause a server may ask for before a stream is resumed.
const MAX_RETRY: Duration = Duration::from_secs(10);
const LISTEN_FAILURES: u32 = 5;

#[derive(Clone)]
pub struct Http(Arc<Inner>);

struct Inner {
    client: reqwest::Client,
    url: Url,
    headers: HeaderMap,
    session: Mutex<Option<HeaderValue>>,
}

/// Where a stream was, so it can be resumed.
#[derive(Default)]
struct Cursor {
    last_id: Option<String>,
    retry: Option<Duration>,
}

impl Http {
    pub fn new(url: &str, headers: &[(String, String)]) -> Result<Self, String> {
        let url = Url::parse(url).map_err(|_| "the address is not valid".to_string())?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            return Err("the address must start with http:// or https://".into());
        }
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            let header = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| format!("\"{name}\" is not a header name"))?;
            let mut value = HeaderValue::from_str(value)
                .map_err(|_| format!("the value of the header {name} is not allowed"))?;
            value.set_sensitive(true);
            map.insert(header, value);
        }
        let mut client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .user_agent(concat!("d1v/", env!("CARGO_PKG_VERSION")));
        // A proxy would look for this machine's own servers on its own.
        if matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")) {
            client = client.no_proxy();
        }
        Ok(Self(Arc::new(Inner {
            client: client
                .build()
                .map_err(|_| "could not set up HTTP".to_string())?,
            url,
            headers: map,
            session: Mutex::new(None),
        })))
    }

    /// The configured headers first: the protocol's own win over them.
    fn with_headers(&self, request: RequestBuilder, era: &Era) -> RequestBuilder {
        let mut headers = self.0.headers.clone();
        for ours in [SESSION, VERSION, "mcp-method", "mcp-name"] {
            headers.remove(ours);
        }
        if let Some(version) = era.version().and_then(|v| HeaderValue::from_str(v).ok()) {
            headers.insert(VERSION, version);
        }
        if let Era::Legacy(_) = era
            && let Some(session) = self.0.session.lock().unwrap().clone()
        {
            headers.insert(SESSION, session);
        }
        request.headers(headers)
    }

    fn post(&self, era: &Era, body: &Value) -> RequestBuilder {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/json, text/event-stream"),
        );
        self.with_headers(self.0.client.post(self.0.url.clone()), era)
            .headers(headers)
            .body(body.to_string())
    }

    fn get(&self, era: &Era, cursor: &Cursor) -> RequestBuilder {
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static(EVENT_STREAM));
        if let Some(id) = cursor
            .last_id
            .as_ref()
            .and_then(|id| HeaderValue::from_str(id).ok())
        {
            headers.insert("last-event-id", id);
        }
        self.with_headers(self.0.client.get(self.0.url.clone()), era)
            .headers(headers)
    }

    /// Sends a notification, or the answer to a server's request.
    pub async fn post_note(&self, era: &Era, note: &Value) -> Result<(), Failure> {
        let response = self
            .post(era, note)
            .timeout(NOTE_TIMEOUT)
            .send()
            .await
            .map_err(network)?;
        match response.status() {
            status if status.is_success() => Ok(()),
            status => Err(Failure::Http(status.as_u16())),
        }
    }

    pub async fn delete_session(&self, era: &Era) {
        if self.0.session.lock().unwrap().is_none() {
            return;
        }
        let request = self.with_headers(self.0.client.delete(self.0.url.clone()), era);
        let _ = request.timeout(NOTE_TIMEOUT).send().await;
        self.0.session.lock().unwrap().take();
    }

    /// One request and its answer. The caller bounds the time; dropping this closes the
    /// response stream.
    pub async fn request(
        &self,
        connection: &Arc<Connection>,
        era: &Era,
        method: &str,
        id: u64,
        body: &Value,
        params: Vec<(String, String)>,
    ) -> Answer {
        let mut request = self.post(era, body);
        if *era == Era::Modern {
            let mut headers = HeaderMap::new();
            let mut add = |name: &str, value: &str| {
                if let (Ok(name), Ok(value)) = (
                    HeaderName::from_bytes(name.as_bytes()),
                    HeaderValue::from_str(&header_text(value)),
                ) {
                    headers.insert(name, value);
                }
            };
            add("Mcp-Method", method);
            if let Some(name) = body["params"]["name"].as_str() {
                add("Mcp-Name", name);
            }
            for (name, value) in &params {
                add(name, value);
            }
            request = request.headers(headers);
        }
        let response = request.send().await.map_err(network)?;
        let status = response.status();
        if !status.is_success() {
            return Err(self.refused(era, response).await);
        }
        if method == "initialize" {
            *self.0.session.lock().unwrap() = response.headers().get(SESSION).cloned();
        }
        if !is_stream(&response) {
            let bytes = read_body(response, MAX_MESSAGE).await?;
            let value: Value = serde_json::from_slice(&bytes)
                .map_err(|_| Failure::Protocol("the answer is not JSON".into()))?;
            let messages = match value {
                Value::Array(messages) => messages,
                one => vec![one],
            };
            for message in messages {
                if let Some(answer) = self.take(connection, era, message, Some(id)) {
                    return answer;
                }
            }
            return Err(Failure::Protocol("the answer is to another request".into()));
        }
        let mut cursor = Cursor::default();
        let mut response = response;
        loop {
            if let Some(answer) = self
                .read_stream(connection, era, response, Some(id), &mut cursor)
                .await?
            {
                return answer;
            }
            // The stream ended without the answer. Until 2025-11-25 it could be picked
            // up again; since then the request is lost.
            if !matches!(era, Era::Legacy(_)) || cursor.last_id.is_none() {
                return Err(Failure::Closed(
                    "the server closed the stream before it answered".into(),
                ));
            }
            tokio::time::sleep(cursor.retry.unwrap_or(Duration::from_secs(1))).await;
            response = self.get(era, &cursor).send().await.map_err(network)?;
            if !response.status().is_success() || !is_stream(&response) {
                return Err(Failure::Closed(
                    "the server closed the stream before it answered".into(),
                ));
            }
        }
    }

    /// What an error status means. A JSON-RPC error in the body says more than the
    /// status does.
    async fn refused(&self, era: &Era, response: Response) -> Failure {
        let status = response.status();
        let in_session = matches!(era, Era::Legacy(_)) && self.0.session.lock().unwrap().is_some();
        if status == StatusCode::NOT_FOUND && in_session {
            return Failure::SessionExpired;
        }
        let body = read_body(response, MAX_ERROR_BYTES).await.ok();
        let message = body.and_then(|body| serde_json::from_slice::<Value>(&body).ok());
        match message {
            Some(mut message)
                if message["error"]["code"].is_i64() && !matches!(status.as_u16(), 401 | 403) =>
            {
                answer_of(&mut message)
                    .err()
                    .unwrap_or(Failure::Http(status.as_u16()))
            }
            _ => Failure::Http(status.as_u16()),
        }
    }

    /// Handles one message; returns the answer when it is the one to `want`.
    fn take(
        &self,
        connection: &Arc<Connection>,
        era: &Era,
        message: Value,
        want: Option<u64>,
    ) -> Option<Answer> {
        match connection.incoming(message) {
            Incoming::Response(id, answer) if Some(id) == want => Some(answer),
            Incoming::Reply(reply) => {
                let (http, era) = (self.clone(), era.clone());
                tokio::spawn(async move { http.post_note(&era, &reply).await });
                None
            }
            _ => None,
        }
    }

    /// Reads events until the answer to `want`, or the end of the stream (`None`).
    async fn read_stream(
        &self,
        connection: &Arc<Connection>,
        era: &Era,
        mut response: Response,
        want: Option<u64>,
        cursor: &mut Cursor,
    ) -> Result<Option<Answer>, Failure> {
        let mut events = Events::default();
        loop {
            let chunk = match response.chunk().await {
                Ok(Some(chunk)) => chunk,
                // Cut off or ended: the same to the reader.
                Ok(None) | Err(_) => return Ok(None),
            };
            for event in events.feed(&chunk)? {
                if let Some(id) = event.id {
                    cursor.last_id = Some(id);
                }
                if let Some(retry) = event.retry {
                    cursor.retry = Some(retry.min(MAX_RETRY));
                }
                let Ok(message) = serde_json::from_str::<Value>(&event.data) else {
                    continue;
                };
                if let Some(answer) = self.take(connection, era, message, want) {
                    return Ok(Some(answer));
                }
            }
        }
    }

    /// Holds a stream open for "the tools changed": `subscriptions/listen` today, a GET
    /// before 2026. Gives up when the server does not offer one.
    pub async fn listen(&self, connection: &Arc<Connection>, era: &Era, subscribe: &Value) {
        let mut cursor = Cursor::default();
        let mut failures = 0;
        while failures < LISTEN_FAILURES {
            let request = if *era == Era::Modern {
                self.post(era, subscribe)
                    .header("Mcp-Method", "subscriptions/listen")
            } else {
                self.get(era, &cursor)
            };
            match request.send().await {
                Ok(response) if response.status().is_success() && is_stream(&response) => {
                    let started = tokio::time::Instant::now();
                    let _ = self
                        .read_stream(connection, era, response, None, &mut cursor)
                        .await;
                    if started.elapsed() > Duration::from_secs(30) {
                        failures = 0;
                    }
                    // Something may have changed while nobody listened.
                    connection.tools_changed.notify_one();
                }
                Ok(response) if response.status().is_client_error() => return,
                _ => {}
            }
            failures += 1;
            let pause = cursor.retry.unwrap_or_default();
            tokio::time::sleep(pause.max(Duration::from_secs(1 << failures))).await;
        }
    }
}

fn is_stream(response: &Response) -> bool {
    response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(';')
                .next()
                .is_some_and(|kind| kind.trim().eq_ignore_ascii_case(EVENT_STREAM))
        })
}

/// The address may hold a key: it stays out of the text.
fn network(error: reqwest::Error) -> Failure {
    let what = if error.is_timeout() {
        "it took too long"
    } else if error.is_connect() {
        "the connection failed"
    } else {
        "the connection broke"
    };
    Failure::Network(what.into())
}

async fn read_body(mut response: Response, max: usize) -> Result<Vec<u8>, Failure> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(network)? {
        if body.len() + chunk.len() > max {
            return Err(Failure::Protocol("the answer is too large".into()));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// A header value as the specification encodes it: plain when it is safe as it is,
/// `=?base64?…?=` otherwise.
fn header_text(value: &str) -> String {
    let plain = value
        .bytes()
        .all(|b| (0x20..=0x7e).contains(&b) || b == b'\t')
        && value.trim() == value
        && !(value.starts_with("=?base64?") && value.ends_with("?="));
    if plain {
        value.to_string()
    } else {
        format!("=?base64?{}?=", base64(value.as_bytes()))
    }
}

fn base64(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let group = chunk
            .iter()
            .chain([0, 0].iter())
            .take(3)
            .fold(0u32, |group, byte| group << 8 | u32::from(*byte));
        for place in 0..4 {
            if place <= chunk.len() {
                out.push(DIGITS[(group >> (18 - 6 * place)) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[derive(Debug, Default, PartialEq)]
struct SseEvent {
    data: String,
    id: Option<String>,
    retry: Option<Duration>,
}

/// Cuts a byte stream into server-sent events.
#[derive(Default)]
struct Events {
    line: Vec<u8>,
    event: SseEvent,
    after_cr: bool,
}

impl Events {
    fn feed(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>, Failure> {
        let mut out = Vec::new();
        let mut rest = chunk;
        while !rest.is_empty() {
            if std::mem::take(&mut self.after_cr) && rest[0] == b'\n' {
                rest = &rest[1..];
                continue;
            }
            let Some(end) = rest.iter().position(|b| matches!(b, b'\n' | b'\r')) else {
                self.line.extend_from_slice(rest);
                break;
            };
            self.line.extend_from_slice(&rest[..end]);
            self.after_cr = rest[end] == b'\r';
            rest = &rest[end + 1..];
            let line = std::mem::take(&mut self.line);
            self.line_done(&String::from_utf8_lossy(&line), &mut out);
        }
        if self.line.len() + self.event.data.len() > MAX_MESSAGE {
            return Err(Failure::Protocol("a message is too large".into()));
        }
        Ok(out)
    }

    fn line_done(&mut self, line: &str, out: &mut Vec<SseEvent>) {
        if line.is_empty() {
            let mut event = std::mem::take(&mut self.event);
            // Every data line added a line break; the last one is not part of it.
            event.data.pop();
            if event != SseEvent::default() {
                out.push(event);
            }
            return;
        }
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "data" => {
                self.event.data.push_str(value);
                self.event.data.push('\n');
            }
            "id" if !value.is_empty() => self.event.id = Some(value.to_string()),
            "retry" => self.event.retry = value.parse().ok().map(Duration::from_millis),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_are_cut_wherever_the_chunks_break() {
        let text =
            ": hi\r\nid: 7\r\nretry: 20\r\ndata: {\"a\":\r\ndata: 1}\r\n\r\ndata:x\n\nevent: y\n\n";
        let whole = Events::default().feed(text.as_bytes()).unwrap();
        assert_eq!(whole.len(), 2);
        assert_eq!(whole[0].data, "{\"a\":\n1}");
        assert_eq!(whole[0].id.as_deref(), Some("7"));
        assert_eq!(whole[0].retry, Some(Duration::from_millis(20)));
        assert_eq!(whole[1].data, "x");
        let mut events = Events::default();
        let bytewise: Vec<SseEvent> = text
            .as_bytes()
            .chunks(1)
            .flat_map(|chunk| events.feed(chunk).unwrap())
            .collect();
        assert_eq!(whole, bytewise);
    }

    #[test]
    fn header_values_are_encoded_as_the_specification_shows() {
        for (value, header) in [
            ("us-west1", "us-west1"),
            ("Hello, 世界", "=?base64?SGVsbG8sIOS4lueVjA==?="),
            (" padded ", "=?base64?IHBhZGRlZCA=?="),
            ("line1\nline2", "=?base64?bGluZTEKbGluZTI=?="),
            ("=?base64?literal?=", "=?base64?PT9iYXNlNjQ/bGl0ZXJhbD89?="),
        ] {
            assert_eq!(header_text(value), header);
        }
    }

    #[test]
    fn only_http_addresses_and_real_headers_are_taken() {
        let header = |name: &str, value: &str| vec![(name.to_string(), value.to_string())];
        assert!(Http::new("https://x.test/mcp", &header("Authorization", "Bearer x")).is_ok());
        assert!(Http::new("file:///etc/passwd", &[]).is_err());
        assert!(Http::new("nonsense", &[]).is_err());
        assert!(Http::new("https://x.test", &header("a b", "x")).is_err());
        assert!(Http::new("https://x.test", &header("X", "secret\nY: z")).is_err());
    }
}

//! [`LlmClient`] for OpenAI-compatible Chat Completions endpoints, streamed over SSE.
//!
//! Delta assembly, finish-reason mapping and error classification follow
//! `docs/local-daemon/agent-loop-spec.md` sections 5.5 and 6. The client sends exactly
//! one request per call; retries belong to the turn loop.

use std::{collections::BTreeMap, sync::LazyLock, time::Duration};

use async_trait::async_trait;
use d1v_core::{
    CancellationToken, ChatMessage, ChatRequest, ChatResponse, FinishReason, LlmClient, LlmError,
    ToolCallRequest,
};
use d1v_proto::{StreamChannel, Usage};
use futures_util::StreamExt;
use regex::{Regex, RegexSet};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;

/// DSH `DEFAULT_STREAM_IDLE_TIMEOUT_MS`.
pub const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
/// Longest error body kept in an [`LlmError`].
const ERROR_BODY_MAX: usize = 4_000;
/// Longest non-SSE body kept for parsing as plain JSON.
const RAW_BODY_MAX: usize = 1 << 20;

/// Which request field carries the output cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MaxTokensField {
    /// `max_completion_tokens` for api.openai.com, `max_tokens` elsewhere.
    #[default]
    Auto,
    MaxTokens,
    MaxCompletionTokens,
}

#[derive(Debug, Clone)]
pub struct OpenAiOptions {
    /// Send `reasoning_content` (empty when there is none) on every replayed assistant
    /// message. DeepSeek-style thinking models require it on tool-call turns; plain
    /// OpenAI endpoints and some gateways reject the unknown field, so it is off by default.
    pub replay_reasoning: bool,
    /// Ask for a final usage chunk (`stream_options.include_usage`).
    pub include_usage: bool,
    pub max_tokens_field: MaxTokensField,
    /// The stream fails when no bytes arrive for this long.
    pub idle_timeout: Duration,
    /// Sent only when the request carries tools (OpenAI rejects it otherwise).
    pub parallel_tool_calls: bool,
    /// Extra request headers, for gateways that need them.
    pub headers: Vec<(String, String)>,
}

impl Default for OpenAiOptions {
    fn default() -> Self {
        Self {
            replay_reasoning: false,
            include_usage: true,
            max_tokens_field: MaxTokensField::Auto,
            idle_timeout: STREAM_IDLE_TIMEOUT,
            parallel_tool_calls: true,
            headers: Vec::new(),
        }
    }
}

pub struct OpenAiClient {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
    options: OpenAiOptions,
}

impl std::fmt::Debug for OpenAiClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the key.
        f.debug_struct("OpenAiClient")
            .field("base_url", &self.base_url)
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl OpenAiClient {
    /// `base_url` is the API root, e.g. `https://api.openai.com/v1`; requests go to
    /// `{base_url}/chat/completions`.
    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        options: OpenAiOptions,
    ) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .build()
            .unwrap_or_default();
        Self::with_http(http, base_url, api_key, options)
    }

    /// Same as [`OpenAiClient::new`] with a caller-built HTTP client.
    pub fn with_http(
        http: reqwest::Client,
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        options: OpenAiOptions,
    ) -> Self {
        Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_string(),
            api_key: api_key.into(),
            options,
        }
    }

    fn uses_completion_tokens(&self) -> bool {
        match self.options.max_tokens_field {
            MaxTokensField::MaxTokens => false,
            MaxTokensField::MaxCompletionTokens => true,
            MaxTokensField::Auto => self.base_url.contains("api.openai.com"),
        }
    }
}

#[async_trait]
impl LlmClient for OpenAiClient {
    async fn chat(
        &self,
        request: ChatRequest,
        deltas: UnboundedSender<(StreamChannel, String)>,
        cancel: CancellationToken,
    ) -> Result<ChatResponse, LlmError> {
        let body = build_body(&request, &self.options, self.uses_completion_tokens());
        let mut builder = self
            .http
            .post(format!("{}/chat/completions", self.base_url))
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .json(&body);
        if !self.api_key.is_empty() {
            builder = builder.bearer_auth(&self.api_key);
        }
        for (name, value) in &self.options.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }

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
            return Err(classify_http(status, retry_after, &text));
        }

        let mut stream = response.bytes_stream();
        let mut parser = StreamParser::default();
        loop {
            let next = tokio::select! {
                _ = cancel.cancelled() => return Err(LlmError::Cancelled),
                next = tokio::time::timeout(self.options.idle_timeout, stream.next()) => next,
            };
            match next {
                Err(_) => {
                    return Err(LlmError::Transport(format!(
                        "no data from the provider for {} s",
                        self.options.idle_timeout.as_secs()
                    )));
                }
                Ok(None) => break,
                Ok(Some(Err(error))) => return Err(LlmError::Transport(error_chain(&error))),
                Ok(Some(Ok(bytes))) => {
                    for delta in parser.feed(&bytes)? {
                        let _ = deltas.send(delta);
                    }
                    if parser.is_done() {
                        break;
                    }
                }
            }
        }
        let (tail, response) = parser.finish();
        for delta in tail {
            let _ = deltas.send(delta);
        }
        response
    }
}

fn error_chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(inner) = source {
        text.push_str(": ");
        text.push_str(&inner.to_string());
        source = inner.source();
    }
    text
}

// ---------------------------------------------------------------------------------------
// Request

pub(crate) fn build_body(
    request: &ChatRequest,
    options: &OpenAiOptions,
    completion_tokens_field: bool,
) -> Value {
    let messages: Vec<Value> = request
        .messages
        .iter()
        .map(|message| message_json(message, options.replay_reasoning))
        .collect();
    let mut body = json!({
        "model": request.model,
        "messages": messages,
        "stream": true,
    });
    if options.include_usage {
        body["stream_options"] = json!({ "include_usage": true });
    }
    if request.max_output_tokens > 0 {
        let field = if completion_tokens_field {
            "max_completion_tokens"
        } else {
            "max_tokens"
        };
        body[field] = json!(request.max_output_tokens);
    }
    if !request.tools.is_empty() {
        let tools: Vec<Value> = request
            .tools
            .iter()
            .map(|tool| {
                let parameters = if tool.parameters.is_object() {
                    tool.parameters.clone()
                } else {
                    json!({ "type": "object", "properties": {} })
                };
                json!({
                    "type": "function",
                    "function": {
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": parameters,
                    }
                })
            })
            .collect();
        body["tools"] = Value::Array(tools);
        if options.parallel_tool_calls {
            body["parallel_tool_calls"] = json!(true);
        }
    }
    body
}

fn message_json(message: &ChatMessage, replay_reasoning: bool) -> Value {
    match message {
        ChatMessage::System { text } => json!({ "role": "system", "content": text }),
        ChatMessage::User { text } => json!({ "role": "user", "content": text }),
        ChatMessage::Assistant {
            text,
            reasoning,
            tool_calls,
        } => {
            let mut value = json!({ "role": "assistant" });
            value["content"] = if text.is_empty() && !tool_calls.is_empty() {
                Value::Null
            } else {
                json!(text)
            };
            if !tool_calls.is_empty() {
                let calls: Vec<Value> = tool_calls
                    .iter()
                    .map(|call| {
                        let arguments = if call.arguments.trim().is_empty() {
                            "{}"
                        } else {
                            call.arguments.as_str()
                        };
                        json!({
                            "id": call.id,
                            "type": "function",
                            "function": { "name": call.name, "arguments": arguments },
                        })
                    })
                    .collect();
                value["tool_calls"] = Value::Array(calls);
            }
            if replay_reasoning {
                value["reasoning_content"] = json!(reasoning.clone().unwrap_or_default());
            }
            value
        }
        ChatMessage::Tool { call_id, content } => json!({
            "role": "tool",
            "tool_call_id": call_id,
            "content": content,
        }),
    }
}

// ---------------------------------------------------------------------------------------
// Stream parsing

/// SSE framing plus delta assembly. Bytes may be split anywhere, including inside a
/// UTF-8 sequence: lines are decoded only once complete.
#[derive(Default)]
pub(crate) struct StreamParser {
    buffer: Vec<u8>,
    data: Option<String>,
    done: bool,
    /// Every `data:` payload seen, to tell a plain JSON reply from an SSE stream.
    events: usize,
    /// The body as received while it does not look like SSE (bounded).
    raw: Vec<u8>,
    assembler: Assembler,
}

impl StreamParser {
    pub(crate) fn feed(&mut self, bytes: &[u8]) -> Result<Vec<(StreamChannel, String)>, LlmError> {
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
            self.line(&line, &mut out)?;
            if self.done {
                break;
            }
        }
        Ok(out)
    }

    pub(crate) fn is_done(&self) -> bool {
        self.done
    }

    fn line(&mut self, line: &str, out: &mut Vec<(StreamChannel, String)>) -> Result<(), LlmError> {
        if line.is_empty() {
            return self.dispatch(out);
        }
        if line.starts_with(':') {
            return Ok(());
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        if field == "data" {
            match &mut self.data {
                Some(data) => {
                    data.push('\n');
                    data.push_str(value);
                }
                None => self.data = Some(value.to_string()),
            }
        }
        Ok(())
    }

    fn dispatch(&mut self, out: &mut Vec<(StreamChannel, String)>) -> Result<(), LlmError> {
        let Some(data) = self.data.take() else {
            return Ok(());
        };
        self.events += 1;
        let data = data.trim();
        if data == "[DONE]" {
            self.done = true;
            return Ok(());
        }
        match serde_json::from_str::<Value>(data) {
            Ok(chunk) => self.assembler.chunk(&chunk, out),
            // Keep-alive noise some gateways send; nothing to assemble.
            Err(_) => {
                tracing::debug!("ignoring a stream chunk that is not JSON");
                Ok(())
            }
        }
    }

    /// Ends the stream. Returns deltas from a trailing unterminated event and the reply.
    pub(crate) fn finish(
        mut self,
    ) -> (Vec<(StreamChannel, String)>, Result<ChatResponse, LlmError>) {
        let mut out = Vec::new();
        if !self.done {
            let rest = std::mem::take(&mut self.buffer);
            let rest = String::from_utf8_lossy(&rest).into_owned();
            let raw = String::from_utf8_lossy(&self.raw).into_owned();
            if self.events == 0 && self.data.is_none() && raw.trim_start().starts_with('{') {
                // A plain JSON body: an error object, or a non-streamed completion.
                return match serde_json::from_str::<Value>(raw.trim()) {
                    Ok(value) => {
                        let result = self.assembler.chunk(&value, &mut out);
                        self.done = true;
                        match result {
                            Ok(()) => (out, self.assembler.finish(true)),
                            Err(error) => (out, Err(error)),
                        }
                    }
                    Err(_) => (
                        out,
                        Err(LlmError::Transport(
                            "the provider sent a reply that is neither SSE nor JSON".into(),
                        )),
                    ),
                };
            }
            if !rest.is_empty()
                && let Err(error) = self.line(&rest, &mut out)
            {
                return (out, Err(error));
            }
            if let Err(error) = self.dispatch(&mut out) {
                return (out, Err(error));
            }
        }
        let done = self.done;
        (out, self.assembler.finish(done))
    }
}

const REASONING_FIELDS: [&str; 3] = ["reasoning_content", "reasoning", "reasoning_text"];

#[derive(Default)]
struct PartialCall {
    id: Option<String>,
    name: String,
    arguments: String,
}

#[derive(Default)]
struct Assembler {
    text: String,
    reasoning: String,
    reasoning_field: Option<&'static str>,
    calls: BTreeMap<usize, PartialCall>,
    latest: Option<usize>,
    finish: Option<String>,
    usage: Usage,
}

impl Assembler {
    fn chunk(
        &mut self,
        chunk: &Value,
        out: &mut Vec<(StreamChannel, String)>,
    ) -> Result<(), LlmError> {
        if let Some(error) = chunk.get("error").filter(|error| !error.is_null()) {
            return Err(classify_stream_error(error));
        }
        if let Some(usage) = chunk.get("usage").filter(|usage| usage.is_object()) {
            self.usage = parse_usage(usage);
        }
        let Some(choices) = chunk.get("choices").and_then(Value::as_array) else {
            return Ok(());
        };
        for choice in choices {
            if let Some(delta) = choice.get("delta").or_else(|| choice.get("message")) {
                self.delta(delta, out);
            }
            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                self.finish = Some(reason.to_string());
            }
        }
        Ok(())
    }

    fn delta(&mut self, delta: &Value, out: &mut Vec<(StreamChannel, String)>) {
        for field in ["content", "refusal"] {
            if let Some(text) = delta.get(field).and_then(Value::as_str)
                && !text.is_empty()
            {
                self.text.push_str(text);
                out.push((StreamChannel::Text, text.to_string()));
            }
        }
        let reasoning = match self.reasoning_field {
            Some(field) => delta.get(field).and_then(Value::as_str),
            None => REASONING_FIELDS.iter().find_map(|field| {
                let text = delta
                    .get(*field)
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())?;
                self.reasoning_field = Some(field);
                Some(text)
            }),
        };
        if let Some(text) = reasoning
            && !text.is_empty()
        {
            self.reasoning.push_str(text);
            out.push((StreamChannel::Reasoning, text.to_string()));
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            self.tool_deltas(calls);
        }
    }

    /// Index resolution per spec 6.1: explicit index, then a known id, then position.
    fn tool_deltas(&mut self, deltas: &[Value]) {
        let count = deltas.len();
        for (position, delta) in deltas.iter().enumerate() {
            let id = delta
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty());
            let index = if let Some(index) = delta.get("index").and_then(Value::as_u64) {
                index as usize
            } else if let Some(found) = id.and_then(|id| {
                self.calls
                    .iter()
                    .find(|(_, call)| call.id.as_deref() == Some(id))
                    .map(|(index, _)| *index)
            }) {
                found
            } else {
                let fallback = if count > 1 {
                    position
                } else {
                    self.latest.unwrap_or(0)
                };
                let existing = self
                    .calls
                    .get(&fallback)
                    .and_then(|call| call.id.as_deref());
                match (id, existing) {
                    (Some(id), Some(existing)) if id != existing => {
                        self.calls.keys().max().map_or(0, |max| max + 1)
                    }
                    _ => fallback,
                }
            };
            let call = self.calls.entry(index).or_default();
            if let Some(id) = id
                && call.id.is_none()
            {
                call.id = Some(id.to_string());
            }
            if let Some(function) = delta.get("function") {
                if let Some(name) = function.get("name").and_then(Value::as_str)
                    && !name.is_empty()
                    && call.name.is_empty()
                {
                    call.name = name.to_string();
                }
                match function.get("arguments") {
                    Some(Value::String(fragment)) => call.arguments.push_str(fragment),
                    Some(value @ Value::Object(_)) => call.arguments.push_str(&value.to_string()),
                    _ => {}
                }
            }
            self.latest = Some(index);
        }
    }

    fn finish(self, done: bool) -> Result<ChatResponse, LlmError> {
        let mut seen = std::collections::HashSet::new();
        let tool_calls: Vec<ToolCallRequest> = self
            .calls
            .into_iter()
            .map(|(index, call)| {
                let mut id = call.id.unwrap_or_else(|| format!("call_{index}"));
                if !seen.insert(id.clone()) {
                    // Duplicate ids would break the tool-message pairing.
                    id = format!("{id}_{index}");
                    seen.insert(id.clone());
                }
                ToolCallRequest {
                    id,
                    name: call.name,
                    arguments: call.arguments,
                }
            })
            .collect();
        let finish = match self.finish.as_deref() {
            None if !done => {
                return Err(LlmError::Transport(
                    "the stream ended without a finish reason".into(),
                ));
            }
            None => FinishReason::Stop,
            Some("stop" | "end") => FinishReason::Stop,
            Some("length" | "model_context_window_exceeded") => FinishReason::Length,
            Some("content_filter" | "sensitive") => FinishReason::ContentFilter,
            Some("tool_calls" | "function_call") => FinishReason::ToolCalls,
            Some("error") => {
                return Err(LlmError::Http {
                    status: 502,
                    body: "Provider reported an error (finish_reason: error)".into(),
                });
            }
            Some("network_error") => {
                return Err(LlmError::Transport(
                    "Provider reported a network error (finish_reason: network_error)".into(),
                ));
            }
            Some(_) => FinishReason::Other,
        };
        let finish = match finish {
            FinishReason::Stop | FinishReason::Other if !tool_calls.is_empty() => {
                FinishReason::ToolCalls
            }
            FinishReason::ToolCalls if tool_calls.is_empty() => FinishReason::Stop,
            other => other,
        };
        Ok(ChatResponse {
            text: self.text,
            reasoning: (!self.reasoning.is_empty()).then_some(self.reasoning),
            tool_calls,
            finish,
            usage: self.usage,
        })
    }
}

fn parse_usage(usage: &Value) -> Usage {
    let number = |value: Option<&Value>| value.and_then(Value::as_u64);
    let cached = number(usage.pointer("/prompt_tokens_details/cached_tokens"))
        .or_else(|| number(usage.get("prompt_cache_hit_tokens")))
        .or_else(|| number(usage.get("cached_tokens")))
        .or_else(|| number(usage.get("cache_read_input_tokens")))
        .unwrap_or(0);
    Usage {
        input_tokens: number(usage.get("prompt_tokens")).unwrap_or(0),
        output_tokens: number(usage.get("completion_tokens")).unwrap_or(0),
        cached_tokens: cached,
    }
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
static PAYLOAD_TOO_LARGE: LazyLock<RegexSet> = LazyLock::new(|| {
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

static QUOTA: LazyLock<Regex> = LazyLock::new(|| {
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

fn excerpt(text: &str) -> String {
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
        _ => LlmError::Http {
            status,
            body: excerpt(body),
        },
    }
}

/// An `{"error": ...}` object inside an otherwise successful stream.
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

fn retry_after_ms(headers: &reqwest::header::HeaderMap) -> Option<u64> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use d1v_proto::ToolDescriptor;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn sse(chunks: &[Value]) -> String {
        let mut text = String::new();
        for chunk in chunks {
            text.push_str(&format!("data: {chunk}\n\n"));
        }
        text.push_str("data: [DONE]\n\n");
        text
    }

    /// Feeds `bytes` in pieces of `step` bytes.
    fn parse_split(bytes: &[u8], step: usize) -> (String, Result<ChatResponse, LlmError>) {
        let mut parser = StreamParser::default();
        let mut streamed = String::new();
        for piece in bytes.chunks(step.max(1)) {
            match parser.feed(piece) {
                Ok(deltas) => {
                    for (channel, text) in deltas {
                        if channel == StreamChannel::Text {
                            streamed.push_str(&text);
                        }
                    }
                }
                Err(error) => return (streamed, Err(error)),
            }
            if parser.is_done() {
                break;
            }
        }
        let (tail, result) = parser.finish();
        for (channel, text) in tail {
            if channel == StreamChannel::Text {
                streamed.push_str(&text);
            }
        }
        (streamed, result)
    }

    fn recorded_stream() -> String {
        sse(&[
            json!({"choices":[{"index":0,"delta":{"role":"assistant","reasoning_content":"Think "}}]}),
            json!({"choices":[{"index":0,"delta":{"reasoning_content":"hard."}}]}),
            json!({"choices":[{"index":0,"delta":{"content":"Héllo "}}]}),
            json!({"choices":[{"index":0,"delta":{"content":"wörld ✓"}}]}),
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"read","arguments":""}}]}}]}),
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"call_b","type":"function","function":{"name":"grep","arguments":"{\"pat"}}]}}]}),
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"path\":"}}]}}]}),
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"a.rs\"}"}}]}}]}),
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"function":{"arguments":"tern\":\"x\"}"}}]}}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":120,"completion_tokens":30,"prompt_tokens_details":{"cached_tokens":100}}}),
        ])
    }

    #[test]
    fn assembles_text_reasoning_tool_calls_and_usage_at_any_split() {
        let stream = recorded_stream();
        for step in [1, 2, 3, 5, 7, 13, 64, 4096] {
            let (streamed, result) = parse_split(stream.as_bytes(), step);
            let response = result.unwrap_or_else(|error| panic!("step {step}: {error}"));
            assert_eq!(response.text, "Héllo wörld ✓", "step {step}");
            assert_eq!(streamed, "Héllo wörld ✓");
            assert_eq!(response.reasoning.as_deref(), Some("Think hard."));
            assert_eq!(response.finish, FinishReason::ToolCalls);
            assert_eq!(
                response.tool_calls,
                vec![
                    ToolCallRequest {
                        id: "call_a".into(),
                        name: "read".into(),
                        arguments: "{\"path\":\"a.rs\"}".into()
                    },
                    ToolCallRequest {
                        id: "call_b".into(),
                        name: "grep".into(),
                        arguments: "{\"pattern\":\"x\"}".into()
                    },
                ]
            );
            assert_eq!(
                response.usage,
                Usage {
                    input_tokens: 120,
                    output_tokens: 30,
                    cached_tokens: 100
                }
            );
        }
    }

    #[test]
    fn crlf_comments_and_missing_indexes() {
        let stream = "data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\r\n\r\n: keep-alive\r\n\r\n\
            data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"x\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"p\\\":\"}}]}}]}\r\n\r\n\
            data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"function\":{\"arguments\":\"1}\"}}]}}]}\r\n\r\n\
            data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"y\",\"function\":{\"name\":\"grep\",\"arguments\":\"{}\"}}]}}]}\r\n\r\n\
            data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\r\n\r\n\
            data: [DONE]\r\n\r\n";
        for step in [1, 4, 1000] {
            let (_, result) = parse_split(stream.as_bytes(), step);
            let response = result.unwrap();
            assert_eq!(response.text, "a");
            // `stop` together with tool calls is rewritten to tool-calls.
            assert_eq!(response.finish, FinishReason::ToolCalls);
            assert_eq!(response.tool_calls.len(), 2);
            assert_eq!(response.tool_calls[0].arguments, "{\"p\":1}");
            assert_eq!(response.tool_calls[1].id, "y");
            assert_eq!(response.tool_calls[1].name, "grep");
        }
    }

    #[test]
    fn reasoning_field_alternative_and_finish_mapping() {
        let stream = sse(&[
            json!({"choices":[{"delta":{"reasoning":"r1"}}]}),
            json!({"choices":[{"delta":{"content":"partial"},"finish_reason":"length"}]}),
        ]);
        let (_, result) = parse_split(stream.as_bytes(), 9);
        let response = result.unwrap();
        assert_eq!(response.reasoning.as_deref(), Some("r1"));
        assert_eq!(response.finish, FinishReason::Length);

        let stream =
            sse(&[json!({"choices":[{"delta":{"content":"x"},"finish_reason":"content_filter"}]})]);
        assert_eq!(
            parse_split(stream.as_bytes(), 3).1.unwrap().finish,
            FinishReason::ContentFilter
        );
    }

    #[test]
    fn stream_without_finish_or_done_is_a_transport_error() {
        let stream = "data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\n";
        let (_, result) = parse_split(stream.as_bytes(), 5);
        assert!(matches!(result, Err(LlmError::Transport(_))));
    }

    #[test]
    fn in_stream_error_events_are_classified() {
        let stream = "data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\n\
            data: {\"error\":{\"message\":\"This model's maximum context length is 8192 tokens\",\"code\":\"context_length_exceeded\"}}\n\n";
        let (_, result) = parse_split(stream.as_bytes(), 11);
        assert!(matches!(result, Err(LlmError::ContextOverflow(_))));

        let error = classify_stream_error(&json!({"message":"Rate limit reached","code":429}));
        assert!(matches!(error, LlmError::RateLimited { .. }));
        let error = classify_stream_error(&json!({"message":"boom"}));
        assert!(matches!(error, LlmError::Http { status: 500, .. }));
    }

    #[test]
    fn plain_json_reply_is_accepted() {
        let body = r#"{"choices":[{"message":{"content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":1}}"#;
        let (_, result) = parse_split(body.as_bytes(), 8);
        let response = result.unwrap();
        assert_eq!(response.text, "hi");
        assert_eq!(response.usage.input_tokens, 3);
        let body = r#"{"error":{"message":"Incorrect API key","code":401}}"#;
        assert!(matches!(
            parse_split(body.as_bytes(), 8).1,
            Err(LlmError::Auth(_))
        ));
    }

    #[test]
    fn http_errors_are_classified() {
        assert!(matches!(
            classify_http(401, None, r#"{"error":{"message":"bad key"}}"#),
            LlmError::Auth(message) if message == "bad key"
        ));
        assert!(matches!(classify_http(403, None, ""), LlmError::Auth(_)));
        assert!(matches!(
            classify_http(429, Some(1500), "slow down"),
            LlmError::RateLimited {
                retry_after_ms: Some(1500)
            }
        ));
        // Quota exhaustion as 429 is not a rate limit and is not retried.
        let quota = classify_http(429, None, r#"{"error":{"code":"insufficient_quota"}}"#);
        assert!(matches!(quota, LlmError::Http { status: 429, .. }));
        assert!(!quota.is_retryable());
        assert!(matches!(
            classify_http(
                400,
                None,
                r#"{"error":{"message":"This model's maximum context length is 128000 tokens. However, your messages resulted in 130000 tokens.","code":"context_length_exceeded"}}"#
            ),
            LlmError::ContextOverflow(_)
        ));
        assert!(matches!(
            classify_http(
                400,
                None,
                "prompt is too long: 210000 tokens > 200000 maximum"
            ),
            LlmError::ContextOverflow(_)
        ));
        assert!(matches!(
            classify_http(400, None, ""),
            LlmError::ContextOverflow(_)
        ));
        // Exclusions and payload caps are not overflows.
        assert!(matches!(
            classify_http(
                400,
                None,
                "Too many tokens, please wait before trying again."
            ),
            LlmError::Http { status: 400, .. }
        ));
        assert!(matches!(
            classify_http(413, None, "Request Entity Too Large"),
            LlmError::Http { status: 413, .. }
        ));
        assert!(matches!(
            classify_http(400, None, "invalid model"),
            LlmError::Http { status: 400, .. }
        ));
        let server = classify_http(503, None, "overloaded");
        assert!(matches!(server, LlmError::Http { status: 503, .. }));
        assert!(server.is_retryable());
    }

    #[test]
    fn request_body_shape() {
        let request = ChatRequest {
            model: "m".into(),
            messages: vec![
                ChatMessage::System { text: "s".into() },
                ChatMessage::User { text: "u".into() },
                ChatMessage::Assistant {
                    text: String::new(),
                    reasoning: Some("why".into()),
                    tool_calls: vec![ToolCallRequest {
                        id: "c1".into(),
                        name: "read".into(),
                        arguments: String::new(),
                    }],
                },
                ChatMessage::Tool {
                    call_id: "c1".into(),
                    content: "out".into(),
                },
            ],
            tools: vec![ToolDescriptor {
                name: "read".into(),
                description: "Read".into(),
                parameters: json!({"type":"object"}),
                read_only: true,
            }],
            max_output_tokens: 1000,
        };
        let body = build_body(&request, &OpenAiOptions::default(), false);
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["stream_options"]["include_usage"], json!(true));
        assert_eq!(body["max_tokens"], json!(1000));
        assert_eq!(body["parallel_tool_calls"], json!(true));
        assert_eq!(body["tools"][0]["function"]["name"], json!("read"));
        let assistant = &body["messages"][2];
        assert_eq!(assistant["content"], Value::Null);
        assert_eq!(
            assistant["tool_calls"][0]["function"]["arguments"],
            json!("{}")
        );
        assert!(assistant.get("reasoning_content").is_none());
        assert_eq!(body["messages"][3]["tool_call_id"], json!("c1"));

        let options = OpenAiOptions {
            replay_reasoning: true,
            ..OpenAiOptions::default()
        };
        let body = build_body(
            &ChatRequest {
                tools: vec![],
                ..request
            },
            &options,
            true,
        );
        assert_eq!(body["messages"][2]["reasoning_content"], json!("why"));
        assert_eq!(body["max_completion_tokens"], json!(1000));
        assert!(body.get("parallel_tool_calls").is_none());
        assert!(body.get("tools").is_none());
    }

    /// Reads one HTTP request (headers and a Content-Length body).
    async fn read_request(socket: &mut tokio::net::TcpStream) -> (String, Value) {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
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
                let body = serde_json::from_slice(&buffer[end + 4..end + 4 + length]).unwrap();
                return (head, body);
            }
        }
    }

    #[tokio::test]
    async fn streams_from_a_local_http_server() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let (head, body) = read_request(&mut socket).await;
            let stream = recorded_stream();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{stream}"
            );
            // Write in small pieces to exercise the streaming path.
            for piece in response.as_bytes().chunks(17) {
                socket.write_all(piece).await.unwrap();
                socket.flush().await.unwrap();
            }
            socket.shutdown().await.unwrap();
            (head, body)
        });

        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let client = OpenAiClient::with_http(
            http,
            format!("http://{address}/v1/"),
            "sk-test",
            OpenAiOptions::default(),
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let request = ChatRequest {
            model: "test-model".into(),
            messages: vec![ChatMessage::User { text: "hi".into() }],
            tools: vec![],
            max_output_tokens: 64,
        };
        let response = client
            .chat(request, tx, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(response.text, "Héllo wörld ✓");
        assert_eq!(response.tool_calls.len(), 2);
        let mut streamed = String::new();
        while let Ok((channel, text)) = rx.try_recv() {
            if channel == StreamChannel::Text {
                streamed.push_str(&text);
            }
        }
        assert_eq!(streamed, "Héllo wörld ✓");

        let (head, body) = server.await.unwrap();
        assert!(
            head.starts_with("POST /v1/chat/completions HTTP/1.1"),
            "{head}"
        );
        assert!(
            head.to_lowercase()
                .contains("authorization: bearer sk-test"),
            "{head}"
        );
        assert_eq!(body["model"], json!("test-model"));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["messages"][0], json!({"role":"user","content":"hi"}));
        assert_eq!(body["max_tokens"], json!(64));
    }

    #[tokio::test]
    async fn http_error_from_local_server() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_request(&mut socket).await;
            let body = "{\"error\":{\"message\":\"slow down\"}}";
            let response = format!(
                "HTTP/1.1 429 Too Many Requests\r\nretry-after: 7\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let client = OpenAiClient::with_http(
            http,
            format!("http://{address}/v1"),
            "",
            OpenAiOptions::default(),
        );
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let error = client
            .chat(
                ChatRequest {
                    model: "m".into(),
                    messages: vec![],
                    tools: vec![],
                    max_output_tokens: 0,
                },
                tx,
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            LlmError::RateLimited {
                retry_after_ms: Some(7000)
            }
        ));
    }
}

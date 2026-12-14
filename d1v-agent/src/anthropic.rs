//! [`LlmClient`] for the Anthropic Messages API (`POST {base}/v1/messages`, SSE).
//!
//! System prompt as top-level `system` blocks, tool calls as `tool_use` / `tool_result`
//! blocks, thinking blocks (with their signatures) and redacted thinking replayed
//! unmodified (see [`crate::transport::ReplayMemo`]), and prompt-cache breakpoints on the
//! last system block, the last tool and the last block of the newest message.

use std::{collections::BTreeMap, time::Duration};

use async_trait::async_trait;
use d1v_core::{
    CancellationToken, ChatMessage, ChatRequest, ChatResponse, FinishReason, LlmClient, LlmError,
    ReasoningMeta, ToolCallRequest, ToolChoice,
};
use d1v_proto::{StreamChannel, Usage};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;

use crate::{
    openai::tool_parameters,
    transport::{
        Delta, ReplayMemo, STREAM_IDLE_TIMEOUT, SseEvent, SseFramer, StreamDecoder, classify_http,
        excerpt, stream_request,
    },
};

/// `anthropic-version` sent by default: the version every Anthropic-compatible endpoint
/// accepts.
pub const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";
/// `max_tokens` is required by the API; used when the request names no cap.
const DEFAULT_MAX_TOKENS: u32 = 8_192;

/// How the key is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AnthropicAuth {
    /// `x-api-key: <key>` (Anthropic API keys).
    #[default]
    ApiKey,
    /// `Authorization: Bearer <key>` (gateways and auth tokens).
    Bearer,
}

#[derive(Debug, Clone)]
pub struct AnthropicOptions {
    pub auth: AnthropicAuth,
    /// The `anthropic-version` header.
    pub version: String,
    /// Mark cache breakpoints (`cache_control`).
    pub prompt_caching: bool,
    /// The stream fails when no bytes arrive for this long.
    pub idle_timeout: Duration,
    /// Extra request headers (`anthropic-beta`, gateway headers).
    pub headers: Vec<(String, String)>,
}

impl Default for AnthropicOptions {
    fn default() -> Self {
        Self {
            auth: AnthropicAuth::ApiKey,
            version: DEFAULT_ANTHROPIC_VERSION.into(),
            prompt_caching: true,
            idle_timeout: STREAM_IDLE_TIMEOUT,
            headers: Vec::new(),
        }
    }
}

pub struct AnthropicClient {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
    options: AnthropicOptions,
    memo: ReplayMemo,
}

impl std::fmt::Debug for AnthropicClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the key.
        f.debug_struct("AnthropicClient")
            .field("base_url", &self.base_url)
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl AnthropicClient {
    /// `base_url` is the API root, e.g. `https://api.anthropic.com`; requests go to
    /// `{base_url}/v1/messages` (`{base_url}/messages` when it already ends in `/v1`).
    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        options: AnthropicOptions,
    ) -> Self {
        let base_url = base_url.into();
        let http = crate::address::http_client_for(&base_url);
        Self::with_http(http, base_url, api_key, options)
    }

    /// Same as [`AnthropicClient::new`] with a caller-built HTTP client.
    pub fn with_http(
        http: reqwest::Client,
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        options: AnthropicOptions,
    ) -> Self {
        Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_string(),
            api_key: api_key.into(),
            options,
            memo: ReplayMemo::default(),
        }
    }

    fn url(&self) -> String {
        if self.base_url.ends_with("/v1") {
            format!("{}/messages", self.base_url)
        } else {
            format!("{}/v1/messages", self.base_url)
        }
    }
}

#[async_trait]
impl LlmClient for AnthropicClient {
    async fn chat(
        &self,
        request: ChatRequest,
        deltas: UnboundedSender<(StreamChannel, String)>,
        cancel: CancellationToken,
    ) -> Result<ChatResponse, LlmError> {
        let body = build_body(&request, &self.options, &self.memo);
        let mut builder = self
            .http
            .post(self.url())
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .header("anthropic-version", self.options.version.as_str())
            .json(&body);
        if !self.api_key.is_empty() {
            builder = match self.options.auth {
                AnthropicAuth::ApiKey => builder.header("x-api-key", self.api_key.as_str()),
                AnthropicAuth::Bearer => builder.bearer_auth(&self.api_key),
            };
        }
        for (name, value) in &self.options.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        let parsed = stream_request(
            builder,
            MessagesParser::default(),
            &deltas,
            &cancel,
            self.options.idle_timeout,
            classify_anthropic_http,
        )
        .await?;
        if let Some(blocks) = parsed.replay
            && let Some(key) = ReplayMemo::key(&parsed.response.text, &parsed.response.tool_calls)
        {
            self.memo.insert(key, blocks);
        }
        Ok(parsed.response)
    }
}

// ---------------------------------------------------------------------------------------
// Request

pub(crate) fn build_body(
    request: &ChatRequest,
    options: &AnthropicOptions,
    memo: &ReplayMemo,
) -> Value {
    let mut system: Vec<Value> = Vec::new();
    let mut turns: Vec<(&'static str, Vec<Value>)> = Vec::new();
    // Consecutive messages of one role become one turn: the API wants alternating roles
    // and every tool result of an assistant turn in the single user message after it.
    let mut push = |role: &'static str, blocks: Vec<Value>| {
        if blocks.is_empty() {
            return;
        }
        match turns.last_mut() {
            Some((last, existing)) if *last == role => existing.extend(blocks),
            _ => turns.push((role, blocks)),
        }
    };
    let leading = request
        .messages
        .iter()
        .take_while(|message| matches!(message, ChatMessage::System { .. }))
        .count();
    for (index, message) in request.messages.iter().enumerate() {
        match message {
            ChatMessage::System { text } if index < leading => {
                system.push(json!({ "type": "text", "text": text }));
            }
            ChatMessage::System { text } => push("user", text_block(text)),
            ChatMessage::User { text, images } => {
                let mut blocks = text_block(text);
                for image in images {
                    blocks.push(json!({
                        "type": if image.is_pdf() { "document" } else { "image" },
                        "source": {
                            "type": "base64",
                            "media_type": image.media_type,
                            "data": image.data,
                        },
                    }));
                }
                push("user", blocks);
            }
            ChatMessage::Assistant {
                text,
                tool_calls,
                reasoning_meta,
                ..
            } => {
                // The blocks stored with the message, else those remembered in memory.
                let replay = reasoning_meta
                    .replay
                    .clone()
                    .or_else(|| ReplayMemo::key(text, tool_calls).and_then(|key| memo.get(&key)));
                let blocks = match replay {
                    Some(blocks) => blocks,
                    None => {
                        // Reasoning without its signature cannot be sent back; it is dropped.
                        let mut blocks = text_block(text);
                        for call in tool_calls {
                            blocks.push(json!({
                                "type": "tool_use",
                                "id": call.id,
                                "name": call.name,
                                "input": arguments_object(&call.arguments),
                            }));
                        }
                        blocks
                    }
                };
                push("assistant", blocks);
            }
            ChatMessage::Tool {
                call_id,
                content,
                image,
            } => {
                let content = match image {
                    Some(image) => json!([
                        { "type": "text", "text": content },
                        { "type": if image.is_pdf() { "document" } else { "image" }, "source": {
                            "type": "base64",
                            "media_type": image.media_type,
                            "data": image.data,
                        }},
                    ]),
                    None => json!(content),
                };
                push(
                    "user",
                    vec![json!({
                        "type": "tool_result",
                        "tool_use_id": call_id,
                        "content": content,
                    })],
                );
            }
        }
    }

    let mut tools: Vec<Value> = request
        .tools
        .iter()
        .map(|tool| {
            json!({
                "name": tool.name,
                "description": tool.description,
                "input_schema": tool_parameters(&tool.parameters),
            })
        })
        .collect();

    // Breakpoints (at most 4 are allowed; 3 are used). Tools render before system, so
    // the system marker covers both; the tools marker still pays off when system
    // changes. The newest message's marker lets the next request read the whole
    // conversation so far from the cache.
    if options.prompt_caching {
        let marker = json!({ "type": "ephemeral" });
        if let Some(last) = tools.last_mut() {
            last["cache_control"] = marker.clone();
        }
        if let Some(last) = system.last_mut() {
            last["cache_control"] = marker.clone();
        }
        if let Some((_, blocks)) = turns.last_mut()
            && let Some(block) = blocks.iter_mut().rev().find(|block| {
                !matches!(
                    block.get("type").and_then(Value::as_str),
                    Some("thinking" | "redacted_thinking")
                )
            })
        {
            block["cache_control"] = marker;
        }
    }

    let messages: Vec<Value> = turns
        .into_iter()
        .map(|(role, content)| json!({ "role": role, "content": content }))
        .collect();
    let max_tokens = if request.max_output_tokens > 0 {
        request.max_output_tokens
    } else {
        DEFAULT_MAX_TOKENS
    };
    let mut body = json!({
        "model": request.model,
        "max_tokens": max_tokens,
        "messages": messages,
        "stream": true,
    });
    if !system.is_empty() {
        body["system"] = Value::Array(system);
    }
    apply_effort(&mut body, request, max_tokens);
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools);
        match &request.tool_choice {
            ToolChoice::Auto => {}
            ToolChoice::None => body["tool_choice"] = json!({ "type": "none" }),
            ToolChoice::Required => body["tool_choice"] = json!({ "type": "any" }),
            ToolChoice::Tool(name) => {
                body["tool_choice"] = json!({ "type": "tool", "name": name });
            }
        }
    }
    body
}

/// Maps the effort to extended thinking. Claude 4.6 and later: adaptive thinking with
/// `output_config.effort`. Claude 3.7 and 4.0–4.5: `thinking.budget_tokens` per level,
/// below `max_tokens` and at least 1,024, else no thinking. Forcing a tool is not
/// allowed together with thinking, so such requests carry only the effort (adaptive
/// models) or nothing (budget models). Other models get nothing.
fn apply_effort(body: &mut Value, request: &ChatRequest, max_tokens: u32) {
    use crate::effort::{ClaudeThinking, MIN_THINKING_BUDGET, claude_thinking, thinking_budget};
    let Some(effort) = crate::effort::effort_for(&request.model, request.effort) else {
        return;
    };
    let forced = !request.tools.is_empty()
        && matches!(
            request.tool_choice,
            ToolChoice::Required | ToolChoice::Tool(_)
        );
    match claude_thinking(&request.model) {
        Some(ClaudeThinking::Adaptive) => {
            if !forced {
                body["thinking"] = json!({ "type": "adaptive" });
            }
            body["output_config"] = json!({ "effort": effort.as_str() });
        }
        Some(ClaudeThinking::Budget) if !forced => {
            let budget = thinking_budget(effort).min(max_tokens.saturating_sub(1));
            if budget >= MIN_THINKING_BUDGET {
                body["thinking"] = json!({ "type": "enabled", "budget_tokens": budget });
            }
        }
        _ => {}
    }
}

/// The API rejects empty text blocks.
fn text_block(text: &str) -> Vec<Value> {
    if text.is_empty() {
        Vec::new()
    } else {
        vec![json!({ "type": "text", "text": text })]
    }
}

/// `tool_use.input` must be an object; malformed arguments are replayed as `{}` (the
/// call's error result already quotes what the model wrote).
fn arguments_object(arguments: &str) -> Value {
    match serde_json::from_str::<Value>(arguments) {
        Ok(value @ Value::Object(_)) => value,
        _ => json!({}),
    }
}

// ---------------------------------------------------------------------------------------
// Stream parsing

pub(crate) struct Parsed {
    pub response: ChatResponse,
    /// The content blocks to replay verbatim, when the reply carried thinking.
    pub replay: Option<Vec<Value>>,
}

#[derive(Default)]
struct Block {
    value: Value,
    /// `input_json_delta` fragments of a `tool_use` block.
    partial_json: String,
}

#[derive(Default)]
struct UsageParts {
    input: u64,
    cache_write: u64,
    cache_read: u64,
    output: u64,
}

#[derive(Default)]
pub(crate) struct MessagesParser {
    framer: SseFramer,
    done: bool,
    blocks: BTreeMap<u64, Block>,
    text: String,
    reasoning: String,
    stop_reason: Option<String>,
    usage: UsageParts,
}

impl MessagesParser {
    fn dispatch(&mut self, event: SseEvent, out: &mut Vec<Delta>) -> Result<(), LlmError> {
        let Ok(data) = serde_json::from_str::<Value>(event.data.trim()) else {
            return Ok(());
        };
        let kind = data
            .get("type")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or(event.event)
            .unwrap_or_default();
        let index = data.get("index").and_then(Value::as_u64).unwrap_or(0);
        match kind.as_str() {
            "message_start" => {
                if let Some(usage) = data.pointer("/message/usage") {
                    self.usage(usage);
                }
            }
            "content_block_start" => {
                if let Some(block) = data.get("content_block") {
                    if let Some(text) = block.get("text").and_then(Value::as_str)
                        && !text.is_empty()
                    {
                        self.text.push_str(text);
                        out.push((StreamChannel::Text, text.to_string()));
                    }
                    if let Some(thinking) = block.get("thinking").and_then(Value::as_str)
                        && !thinking.is_empty()
                    {
                        self.reasoning.push_str(thinking);
                        out.push((StreamChannel::Reasoning, thinking.to_string()));
                    }
                    self.blocks.insert(
                        index,
                        Block {
                            value: block.clone(),
                            partial_json: String::new(),
                        },
                    );
                }
            }
            "content_block_delta" => {
                let Some(delta) = data.get("delta") else {
                    return Ok(());
                };
                let block = self.blocks.entry(index).or_default();
                let field = |name: &str| delta.get(name).and_then(Value::as_str).unwrap_or("");
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        let text = field("text");
                        append(&mut block.value, "text", text);
                        self.text.push_str(text);
                        if !text.is_empty() {
                            out.push((StreamChannel::Text, text.to_string()));
                        }
                    }
                    Some("thinking_delta") => {
                        let thinking = field("thinking");
                        append(&mut block.value, "thinking", thinking);
                        self.reasoning.push_str(thinking);
                        if !thinking.is_empty() {
                            out.push((StreamChannel::Reasoning, thinking.to_string()));
                        }
                    }
                    Some("signature_delta") => {
                        append(&mut block.value, "signature", field("signature"));
                    }
                    Some("input_json_delta") => block.partial_json.push_str(field("partial_json")),
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(reason) = data.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.stop_reason = Some(reason.to_string());
                }
                if let Some(usage) = data.get("usage") {
                    self.usage(usage);
                }
            }
            "message_stop" => self.done = true,
            "error" => {
                let error = data.get("error").unwrap_or(&data);
                return Err(classify_stream_error(error));
            }
            // `ping`, `content_block_stop` and unknown events carry nothing to keep.
            _ => {}
        }
        Ok(())
    }

    /// Usage fields present in `usage` (later events repeat cumulative values).
    fn usage(&mut self, usage: &Value) {
        let field = |name: &str| usage.get(name).and_then(Value::as_u64);
        if let Some(value) = field("input_tokens") {
            self.usage.input = value;
        }
        if let Some(value) = field("cache_creation_input_tokens") {
            self.usage.cache_write = value;
        }
        if let Some(value) = field("cache_read_input_tokens") {
            self.usage.cache_read = value;
        }
        if let Some(value) = field("output_tokens") {
            self.usage.output = value;
        }
    }

    /// A non-streamed `message` object.
    fn whole(&mut self, message: &Value, out: &mut Vec<Delta>) {
        if let Some(content) = message.get("content").and_then(Value::as_array) {
            for (index, block) in content.iter().enumerate() {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    self.text.push_str(text);
                    out.push((StreamChannel::Text, text.to_string()));
                }
                if let Some(thinking) = block.get("thinking").and_then(Value::as_str) {
                    self.reasoning.push_str(thinking);
                }
                let partial_json = match block.get("input") {
                    Some(input)
                        if block.get("type").and_then(Value::as_str) == Some("tool_use") =>
                    {
                        input.to_string()
                    }
                    _ => String::new(),
                };
                self.blocks.insert(
                    index as u64,
                    Block {
                        value: block.clone(),
                        partial_json,
                    },
                );
            }
        }
        self.stop_reason = message
            .get("stop_reason")
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(usage) = message.get("usage") {
            self.usage(usage);
        }
        self.done = true;
    }

    fn assemble(self) -> Result<Parsed, LlmError> {
        if !self.done {
            return Err(LlmError::Transport(
                "the stream ended before message_stop".into(),
            ));
        }
        let mut tool_calls = Vec::new();
        let mut blocks = Vec::with_capacity(self.blocks.len());
        let mut thinking = false;
        for (_, mut block) in self.blocks {
            match block.value.get("type").and_then(Value::as_str) {
                Some("tool_use") => {
                    let arguments = if block.partial_json.is_empty() {
                        block
                            .value
                            .get("input")
                            .map(Value::to_string)
                            .unwrap_or_else(|| "{}".into())
                    } else {
                        block.partial_json
                    };
                    block.value["input"] = arguments_object(&arguments);
                    tool_calls.push(ToolCallRequest {
                        id: block
                            .value
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        name: block
                            .value
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        arguments,
                    });
                }
                Some("thinking" | "redacted_thinking") => thinking = true,
                _ => {}
            }
            blocks.push(block.value);
        }
        let finish = match self.stop_reason.as_deref() {
            None | Some("end_turn" | "stop_sequence") => FinishReason::Stop,
            Some("tool_use") => FinishReason::ToolCalls,
            Some("max_tokens" | "model_context_window_exceeded") => FinishReason::Length,
            Some("refusal") => FinishReason::ContentFilter,
            Some(_) => FinishReason::Other,
        };
        let finish = match finish {
            FinishReason::Stop | FinishReason::Other if !tool_calls.is_empty() => {
                FinishReason::ToolCalls
            }
            FinishReason::ToolCalls if tool_calls.is_empty() => FinishReason::Stop,
            other => other,
        };
        let usage = &self.usage;
        let replay = thinking.then_some(blocks);
        Ok(Parsed {
            response: ChatResponse {
                text: self.text,
                reasoning: (!self.reasoning.is_empty()).then_some(self.reasoning),
                // Persisted by the loop, so thinking survives a daemon restart.
                reasoning_meta: ReasoningMeta {
                    field: None,
                    replay: replay.clone(),
                },
                tool_calls,
                finish,
                // `input_tokens` excludes cached input here; Usage counts it in, like
                // the OpenAI protocols. Cache writes count as input.
                usage: Usage {
                    input_tokens: usage.input + usage.cache_write + usage.cache_read,
                    output_tokens: usage.output,
                    cached_tokens: usage.cache_read,
                },
            },
            replay,
        })
    }
}

fn append(value: &mut Value, field: &str, text: &str) {
    if text.is_empty() {
        return;
    }
    if !value.is_object() {
        *value = json!({});
    }
    let mut current = value
        .get(field)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    current.push_str(text);
    value[field] = Value::String(current);
}

impl StreamDecoder for MessagesParser {
    type Output = Parsed;

    fn feed(&mut self, bytes: &[u8]) -> Result<Vec<Delta>, LlmError> {
        let mut out = Vec::new();
        for event in self.framer.feed(bytes) {
            if self.done {
                break;
            }
            self.dispatch(event, &mut out)?;
        }
        Ok(out)
    }

    fn is_done(&self) -> bool {
        self.done
    }

    fn finish(mut self) -> (Vec<Delta>, Result<Parsed, LlmError>) {
        let mut out = Vec::new();
        if !self.done {
            if let Some(raw) = self.framer.plain_body() {
                let result = match serde_json::from_str::<Value>(&raw) {
                    Ok(value) if value.get("type").and_then(Value::as_str) == Some("error") => {
                        Err(classify_stream_error(value.get("error").unwrap_or(&value)))
                    }
                    Ok(value) => {
                        self.whole(&value, &mut out);
                        self.assemble()
                    }
                    Err(_) => Err(LlmError::Transport(
                        "the provider sent a reply that is neither SSE nor JSON".into(),
                    )),
                };
                return (out, result);
            }
            for event in self.framer.finish() {
                if self.done {
                    break;
                }
                if let Err(error) = self.dispatch(event, &mut out) {
                    return (out, Err(error));
                }
            }
        }
        (out, self.assemble())
    }
}

// ---------------------------------------------------------------------------------------
// Error classification

/// Like the OpenAI mapping, except that a monthly spend cap delivered as a 429 is not a
/// rate limit.
fn classify_anthropic_http(status: u16, retry_after_ms: Option<u64>, body: &str) -> LlmError {
    if status == 429 && body.contains("spend_limit") {
        return LlmError::Http {
            status,
            body: excerpt(body),
        };
    }
    classify_http(status, retry_after_ms, body)
}

/// An `error` event (`{"type": "overloaded_error", "message": ...}`), mapped through the
/// HTTP status its type stands for.
fn classify_stream_error(error: &Value) -> LlmError {
    let status = match error.get("type").and_then(Value::as_str) {
        Some("invalid_request_error") => 400,
        Some("authentication_error") => 401,
        Some("billing_error") => 402,
        Some("permission_error") => 403,
        Some("not_found_error") => 404,
        Some("request_too_large") => 413,
        Some("rate_limit_error") => 429,
        Some("timeout_error") => 504,
        Some("overloaded_error") => 529,
        _ => 500,
    };
    classify_anthropic_http(status, None, &json!({ "error": error }).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::fake_server::{self, sse};
    use d1v_core::ImagePart;
    use d1v_proto::ToolDescriptor;

    fn events(events: &[Value]) -> String {
        events
            .iter()
            .map(|event| {
                format!(
                    "event: {}\ndata: {event}\n\n",
                    event["type"].as_str().unwrap()
                )
            })
            .collect()
    }

    fn start(usage: Value) -> Value {
        json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant",
               "content":[],"stop_reason":null,"usage":usage}})
    }

    fn stop(reason: &str, output: u64) -> [Value; 2] {
        [
            json!({"type":"message_delta","delta":{"stop_reason":reason,"stop_sequence":null},
                   "usage":{"output_tokens":output}}),
            json!({"type":"message_stop"}),
        ]
    }

    fn thinking_block() -> Value {
        json!({"type":"thinking","thinking":"Need both files.","signature":"EqQBsig=="})
    }

    /// Thinking, text, then two tool calls whose input arrives in pieces.
    fn tool_stream() -> String {
        let mut all = vec![
            start(json!({"input_tokens":20,"cache_creation_input_tokens":30,
                         "cache_read_input_tokens":100,"output_tokens":1})),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Need both "}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"files."}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"EqQBsig=="}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Reading."}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_a","name":"read","input":{}}}),
            json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":""}}),
            json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}),
            json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"\"a.rs\"}"}}),
            json!({"type":"content_block_stop","index":2}),
            json!({"type":"ping"}),
            json!({"type":"content_block_start","index":3,"content_block":{"type":"tool_use","id":"toolu_b","name":"grep","input":{}}}),
            json!({"type":"content_block_delta","index":3,"delta":{"type":"input_json_delta","partial_json":"{\"pattern\""}}),
            json!({"type":"content_block_delta","index":3,"delta":{"type":"input_json_delta","partial_json":":\"x\"}"}}),
            json!({"type":"content_block_stop","index":3}),
        ];
        all.extend(stop("tool_use", 42));
        events(&all)
    }

    fn parse_split(bytes: &[u8], step: usize) -> (String, String, Result<Parsed, LlmError>) {
        let mut parser = MessagesParser::default();
        let (mut text, mut reasoning) = (String::new(), String::new());
        let mut collect = |deltas: Vec<Delta>| {
            for (channel, delta) in deltas {
                match channel {
                    StreamChannel::Text => text.push_str(&delta),
                    _ => reasoning.push_str(&delta),
                }
            }
        };
        for piece in bytes.chunks(step.max(1)) {
            match parser.feed(piece) {
                Ok(deltas) => collect(deltas),
                Err(error) => return (text, reasoning, Err(error)),
            }
            if parser.is_done() {
                break;
            }
        }
        let (tail, result) = parser.finish();
        collect(tail);
        (text, reasoning, result)
    }

    #[test]
    fn thinking_text_and_parallel_tool_calls_at_any_split() {
        let stream = tool_stream();
        for step in [1, 2, 5, 17, 4096] {
            let (text, reasoning, result) = parse_split(stream.as_bytes(), step);
            let parsed = result.unwrap_or_else(|error| panic!("step {step}: {error}"));
            assert_eq!(text, "Reading.");
            assert_eq!(reasoning, "Need both files.");
            let response = parsed.response;
            assert_eq!(response.text, "Reading.");
            assert_eq!(response.reasoning.as_deref(), Some("Need both files."));
            assert_eq!(response.finish, FinishReason::ToolCalls);
            assert_eq!(
                response.tool_calls,
                vec![
                    ToolCallRequest {
                        id: "toolu_a".into(),
                        name: "read".into(),
                        arguments: "{\"path\":\"a.rs\"}".into()
                    },
                    ToolCallRequest {
                        id: "toolu_b".into(),
                        name: "grep".into(),
                        arguments: "{\"pattern\":\"x\"}".into()
                    },
                ]
            );
            // 20 uncached + 30 written + 100 read.
            assert_eq!(
                response.usage,
                Usage {
                    input_tokens: 150,
                    output_tokens: 42,
                    cached_tokens: 100
                }
            );
            let replay = parsed.replay.unwrap();
            assert_eq!(replay[0], thinking_block());
            assert_eq!(
                replay[2],
                json!({"type":"tool_use","id":"toolu_a","name":"read","input":{"path":"a.rs"}})
            );
        }
    }

    #[test]
    fn stop_reasons_errors_and_cut_streams() {
        let text_only = |reason: &str| {
            let mut all = vec![
                start(json!({"input_tokens":1,"output_tokens":1})),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}),
                json!({"type":"content_block_stop","index":0}),
            ];
            all.extend(stop(reason, 1));
            events(&all)
        };
        for (reason, finish) in [
            ("end_turn", FinishReason::Stop),
            ("stop_sequence", FinishReason::Stop),
            ("max_tokens", FinishReason::Length),
            ("model_context_window_exceeded", FinishReason::Length),
            ("refusal", FinishReason::ContentFilter),
            ("pause_turn", FinishReason::Other),
        ] {
            let parsed = parse_split(text_only(reason).as_bytes(), 7).2.unwrap();
            assert_eq!(parsed.response.finish, finish, "{reason}");
            assert!(parsed.replay.is_none());
        }

        let error = |kind: &str, message: &str| {
            events(&[
                start(json!({"input_tokens":1})),
                json!({"type":"error","error":{"type":kind,"message":message}}),
            ])
        };
        let overloaded = parse_split(error("overloaded_error", "Overloaded").as_bytes(), 9)
            .2
            .err()
            .unwrap();
        assert!(matches!(overloaded, LlmError::Http { status: 529, .. }));
        assert!(overloaded.is_retryable());
        assert!(matches!(
            parse_split(error("rate_limit_error", "slow").as_bytes(), 9).2,
            Err(LlmError::RateLimited { .. })
        ));
        assert!(matches!(
            parse_split(
                error(
                    "invalid_request_error",
                    "prompt is too long: 210000 tokens > 200000 maximum"
                )
                .as_bytes(),
                9
            )
            .2,
            Err(LlmError::ContextOverflow(_))
        ));
        assert!(matches!(
            parse_split(error("api_error", "boom").as_bytes(), 9).2,
            Err(LlmError::Http { status: 500, .. })
        ));

        let cut = &text_only("end_turn")[..200];
        assert!(matches!(
            parse_split(cut.as_bytes(), 3).2,
            Err(LlmError::Transport(_))
        ));

        // A non-streamed reply is accepted.
        let whole = r#"{"type":"message","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":1}}"#;
        let parsed = parse_split(whole.as_bytes(), 8).2.unwrap();
        assert_eq!(parsed.response.text, "ok");
        assert_eq!(parsed.response.usage.input_tokens, 3);
    }

    fn tools() -> Vec<ToolDescriptor> {
        ["read", "shell"]
            .map(|name| ToolDescriptor {
                name: name.into(),
                description: name.to_uppercase(),
                parameters: json!({"type":"object"}),
                read_only: true,
            })
            .to_vec()
    }

    #[test]
    fn request_body_shape_with_cache_markers_images_and_tool_choice() {
        let request = ChatRequest {
            model: "claude-x".into(),
            messages: vec![
                ChatMessage::System { text: "s1".into() },
                ChatMessage::System { text: "s2".into() },
                ChatMessage::User {
                    text: "u".into(),
                    images: Vec::new(),
                },
                ChatMessage::Assistant {
                    text: String::new(),
                    reasoning: Some("lost without a signature".into()),
                    reasoning_meta: Default::default(),
                    tool_calls: vec![
                        ToolCallRequest {
                            id: "t1".into(),
                            name: "read".into(),
                            arguments: "{\"path\":\"a\"}".into(),
                        },
                        ToolCallRequest {
                            id: "t2".into(),
                            name: "shell".into(),
                            arguments: "not json".into(),
                        },
                    ],
                },
                ChatMessage::Tool {
                    call_id: "t1".into(),
                    content: "screen".into(),
                    image: Some(ImagePart {
                        media_type: "image/png".into(),
                        data: "iVBO".into(),
                    }),
                },
                ChatMessage::Tool {
                    call_id: "t2".into(),
                    content: "err".into(),
                    image: None,
                },
                ChatMessage::User {
                    text: "note".into(),
                    images: Vec::new(),
                },
            ],
            tools: tools(),
            max_output_tokens: 0,
            tool_choice: ToolChoice::Required,
            effort: None,
        };
        let body = build_body(
            &request,
            &AnthropicOptions::default(),
            &ReplayMemo::default(),
        );
        let cache = json!({"type":"ephemeral"});
        assert_eq!(
            body,
            json!({
                "model": "claude-x",
                "max_tokens": DEFAULT_MAX_TOKENS,
                "stream": true,
                "system": [
                    {"type":"text","text":"s1"},
                    {"type":"text","text":"s2","cache_control":cache},
                ],
                "tools": [
                    {"name":"read","description":"READ","input_schema":{"type":"object"}},
                    {"name":"shell","description":"SHELL","input_schema":{"type":"object"},"cache_control":cache},
                ],
                "tool_choice": {"type":"any"},
                "messages": [
                    {"role":"user","content":[{"type":"text","text":"u"}]},
                    {"role":"assistant","content":[
                        {"type":"tool_use","id":"t1","name":"read","input":{"path":"a"}},
                        {"type":"tool_use","id":"t2","name":"shell","input":{}},
                    ]},
                    {"role":"user","content":[
                        {"type":"tool_result","tool_use_id":"t1","content":[
                            {"type":"text","text":"screen"},
                            {"type":"image","source":{"type":"base64","media_type":"image/png","data":"iVBO"}},
                        ]},
                        {"type":"tool_result","tool_use_id":"t2","content":"err"},
                        {"type":"text","text":"note","cache_control":cache},
                    ]},
                ],
            })
        );
        let options = AnthropicOptions {
            prompt_caching: false,
            ..AnthropicOptions::default()
        };
        let body = build_body(
            &ChatRequest {
                tool_choice: ToolChoice::Tool("read".into()),
                ..request.clone()
            },
            &options,
            &ReplayMemo::default(),
        );
        assert!(!body.to_string().contains("cache_control"));
        assert_eq!(body["tool_choice"], json!({"type":"tool","name":"read"}));
        let body = build_body(
            &ChatRequest {
                tool_choice: ToolChoice::None,
                ..request
            },
            &options,
            &ReplayMemo::default(),
        );
        assert_eq!(body["tool_choice"], json!({"type":"none"}));
    }

    fn client(base: &str, auth: AnthropicAuth) -> AnthropicClient {
        AnthropicClient::with_http(
            fake_server::http(),
            base,
            "sk-ant-test",
            AnthropicOptions {
                auth,
                ..AnthropicOptions::default()
            },
        )
    }

    async fn send(
        client: &AnthropicClient,
        request: ChatRequest,
    ) -> (Result<ChatResponse, LlmError>, String) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let result = client.chat(request, tx, CancellationToken::new()).await;
        let mut text = String::new();
        while let Ok((channel, delta)) = rx.try_recv() {
            if channel == StreamChannel::Text {
                text.push_str(&delta);
            }
        }
        (result, text)
    }

    #[tokio::test]
    async fn streams_text_with_api_key_auth() {
        let mut all = vec![
            start(json!({"input_tokens":5,"output_tokens":1})),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Héllo "}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"wörld ✓"}}),
            json!({"type":"content_block_stop","index":0}),
        ];
        all.extend(stop("end_turn", 4));
        let (base, server) = fake_server::serve(vec![sse(&events(&all))]).await;
        let (result, streamed) = send(
            &client(&base, AnthropicAuth::ApiKey),
            ChatRequest {
                model: "claude-x".into(),
                messages: vec![
                    ChatMessage::System { text: "sys".into() },
                    ChatMessage::User {
                        text: "hi".into(),
                        images: Vec::new(),
                    },
                ],
                max_output_tokens: 64,
                ..ChatRequest::default()
            },
        )
        .await;
        let response = result.unwrap();
        assert_eq!(response.text, "Héllo wörld ✓");
        assert_eq!(streamed, "Héllo wörld ✓");
        assert_eq!(response.finish, FinishReason::Stop);
        assert_eq!(response.usage.output_tokens, 4);
        let seen = server.await.unwrap();
        assert!(
            seen[0].head.starts_with("POST /v1/messages HTTP/1.1"),
            "{}",
            seen[0].head
        );
        assert_eq!(seen[0].header("x-api-key").as_deref(), Some("sk-ant-test"));
        assert_eq!(seen[0].header("authorization"), None);
        assert_eq!(
            seen[0].header("anthropic-version").as_deref(),
            Some(DEFAULT_ANTHROPIC_VERSION)
        );
        assert_eq!(seen[0].body["max_tokens"], json!(64));
        assert_eq!(
            seen[0].body["messages"],
            json!([{"role":"user","content":[{"type":"text","text":"hi","cache_control":{"type":"ephemeral"}}]}])
        );
    }

    #[tokio::test]
    async fn thinking_with_signature_is_replayed_verbatim_on_the_next_request() {
        let mut done = vec![start(json!({"input_tokens":1}))];
        done.extend(stop("end_turn", 1));
        let (base, server) =
            fake_server::serve(vec![sse(&tool_stream()), sse(&events(&done))]).await;
        // A gateway path that already ends in /v1, with a bearer token.
        let client = client(&format!("{base}/gw/v1"), AnthropicAuth::Bearer);
        let user = ChatMessage::User {
            text: "go".into(),
            images: Vec::new(),
        };
        let (first, _) = send(
            &client,
            ChatRequest {
                model: "claude-x".into(),
                messages: vec![user.clone()],
                tools: tools(),
                ..ChatRequest::default()
            },
        )
        .await;
        let first = first.unwrap();
        let mut messages = vec![
            user,
            ChatMessage::Assistant {
                text: first.text.clone(),
                reasoning: first.reasoning.clone(),
                reasoning_meta: Default::default(),
                tool_calls: first.tool_calls.clone(),
            },
        ];
        for call in &first.tool_calls {
            messages.push(ChatMessage::Tool {
                call_id: call.id.clone(),
                content: format!("out {}", call.id),
                image: None,
            });
        }
        send(
            &client,
            ChatRequest {
                model: "claude-x".into(),
                messages,
                tools: tools(),
                ..ChatRequest::default()
            },
        )
        .await
        .0
        .unwrap();
        let seen = server.await.unwrap();
        assert!(seen[1].head.starts_with("POST /gw/v1/messages HTTP/1.1"));
        assert_eq!(
            seen[1].header("authorization").as_deref(),
            Some("Bearer sk-ant-test")
        );
        assert_eq!(seen[1].header("x-api-key"), None);
        assert_eq!(
            seen[1].body["messages"],
            json!([
                {"role":"user","content":[{"type":"text","text":"go"}]},
                {"role":"assistant","content":[
                    thinking_block(),
                    {"type":"text","text":"Reading."},
                    {"type":"tool_use","id":"toolu_a","name":"read","input":{"path":"a.rs"}},
                    {"type":"tool_use","id":"toolu_b","name":"grep","input":{"pattern":"x"}},
                ]},
                {"role":"user","content":[
                    {"type":"tool_result","tool_use_id":"toolu_a","content":"out toolu_a"},
                    {"type":"tool_result","tool_use_id":"toolu_b","content":"out toolu_b",
                     "cache_control":{"type":"ephemeral"}},
                ]},
            ])
        );
    }

    #[tokio::test]
    async fn http_errors_and_a_mid_stream_disconnect() {
        let error_body = |kind: &str, message: &str| {
            json!({"type":"error","error":{"type":kind,"message":message}}).to_string()
        };
        let cut = format!(
            "{}event: content_block_delta\ndata: {{\"type\":\"content_bl",
            events(&[start(json!({"input_tokens":1}))])
        );
        let (base, server) = fake_server::serve(vec![
            fake_server::error(529, "", &error_body("overloaded_error", "Overloaded")),
            fake_server::error(
                429,
                "retry-after: 12\r\n",
                &error_body(
                    "rate_limit_error",
                    "Number of request tokens has exceeded your per-minute rate limit",
                ),
            ),
            fake_server::error(
                400,
                "",
                &error_body(
                    "invalid_request_error",
                    "prompt is too long: 210000 tokens > 200000 maximum",
                ),
            ),
            fake_server::error(
                401,
                "",
                &error_body("authentication_error", "invalid x-api-key"),
            ),
            fake_server::error(
                413,
                "",
                &error_body(
                    "request_too_large",
                    "Request exceeds the maximum allowed number of bytes",
                ),
            ),
            sse(&cut),
        ])
        .await;
        let client = client(&base, AnthropicAuth::ApiKey);
        let request = || ChatRequest {
            model: "claude-x".into(),
            messages: vec![ChatMessage::User {
                text: "x".into(),
                images: Vec::new(),
            }],
            ..ChatRequest::default()
        };
        let mut errors = Vec::new();
        for _ in 0..6 {
            errors.push(send(&client, request()).await.0.unwrap_err());
        }
        assert!(
            matches!(errors[0], LlmError::Http { status: 529, .. }) && errors[0].is_retryable()
        );
        assert!(matches!(
            errors[1],
            LlmError::RateLimited {
                retry_after_ms: Some(12_000)
            }
        ));
        assert!(
            matches!(errors[2], LlmError::ContextOverflow(_)),
            "{:?}",
            errors[2]
        );
        assert!(matches!(&errors[3], LlmError::Auth(message) if message == "invalid x-api-key"));
        assert!(
            matches!(errors[4], LlmError::Http { status: 413, .. }) && !errors[4].is_retryable()
        );
        assert!(
            matches!(errors[5], LlmError::Transport(_)),
            "{:?}",
            errors[5]
        );
        server.await.unwrap();

        let spend = classify_anthropic_http(
            429,
            None,
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"cap","details":{"error_code":"enforced_spend_limit_reached"}}}"#,
        );
        assert!(matches!(spend, LlmError::Http { status: 429, .. }) && !spend.is_retryable());
    }

    #[test]
    fn effort_maps_to_thinking_per_model() {
        use d1v_proto::Effort;
        let options = AnthropicOptions::default();
        let memo = ReplayMemo::default();
        let request = |model: &str, effort, max_output_tokens| ChatRequest {
            model: model.into(),
            messages: vec![ChatMessage::User {
                text: "u".into(),
                images: Vec::new(),
            }],
            max_output_tokens,
            effort,
            ..ChatRequest::default()
        };

        // Claude 4.6 and later: adaptive thinking with output_config.effort.
        let body = build_body(
            &request("claude-opus-4-6", Some(Effort::High), 32_000),
            &options,
            &memo,
        );
        assert_eq!(body["thinking"], json!({"type": "adaptive"}));
        assert_eq!(body["output_config"], json!({"effort": "high"}));

        // Claude 4.5 and older: a budget per level, below max_tokens.
        let body = build_body(
            &request("claude-sonnet-4-5", Some(Effort::Medium), 32_000),
            &options,
            &memo,
        );
        assert_eq!(
            body["thinking"],
            json!({"type": "enabled", "budget_tokens": 8192})
        );
        assert!(body.get("output_config").is_none());
        let body = build_body(
            &request("claude-sonnet-4-5", Some(Effort::High), 10_000),
            &options,
            &memo,
        );
        assert_eq!(body["thinking"]["budget_tokens"], json!(9_999));
        // No room for the minimum budget: no thinking.
        let body = build_body(
            &request("claude-sonnet-4-5", Some(Effort::Low), 1_000),
            &options,
            &memo,
        );
        assert!(body.get("thinking").is_none());

        // Forcing a tool: no thinking; adaptive models keep the effort.
        let forced = |model: &str| ChatRequest {
            tools: vec![ToolDescriptor {
                name: "read".into(),
                description: "R".into(),
                parameters: json!({"type": "object"}),
                read_only: true,
            }],
            tool_choice: ToolChoice::Required,
            ..request(model, Some(Effort::Low), 32_000)
        };
        let body = build_body(&forced("claude-sonnet-4-6"), &options, &memo);
        assert!(body.get("thinking").is_none());
        assert_eq!(body["output_config"], json!({"effort": "low"}));
        let body = build_body(&forced("claude-haiku-4-5"), &options, &memo);
        assert!(body.get("thinking").is_none());
        assert!(body.get("output_config").is_none());

        // Models without extended thinking, or no effort: nothing.
        for request in [
            request("deepseek-chat", Some(Effort::High), 32_000),
            request("claude-3-5-haiku", Some(Effort::High), 32_000),
            request("claude-opus-4-6", None, 32_000),
        ] {
            let body = build_body(&request, &options, &memo);
            assert!(body.get("thinking").is_none(), "{body}");
            assert!(body.get("output_config").is_none(), "{body}");
        }
    }

    #[test]
    fn user_attachments_are_native_content_blocks() {
        let user = ChatMessage::User {
            text: "what is in these?".into(),
            images: vec![
                d1v_core::ImagePart {
                    media_type: "image/png".into(),
                    data: "iVBO".into(),
                },
                d1v_core::ImagePart {
                    media_type: "application/pdf".into(),
                    data: "JVBE".into(),
                },
            ],
        };
        let request = ChatRequest {
            model: "m".into(),
            messages: vec![user, ChatMessage::user("plain")],
            ..ChatRequest::default()
        };
        let body = build_body(
            &request,
            &AnthropicOptions::default(),
            &ReplayMemo::default(),
        );
        let blocks = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[0]["text"], "what is in these?");
        assert_eq!(
            blocks[1]["source"],
            json!({"type": "base64", "media_type": "image/png", "data": "iVBO"})
        );
        assert_eq!(blocks[1]["type"], "image");
        assert_eq!(blocks[2]["type"], "document");
        assert_eq!(
            blocks[2]["source"],
            json!({"type": "base64", "media_type": "application/pdf", "data": "JVBE"})
        );
        // The plain message joins the same user turn.
        assert_eq!(blocks[3]["text"], "plain");
    }
}

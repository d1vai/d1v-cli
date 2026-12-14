//! [`LlmClient`] for the OpenAI Responses API (`POST {base}/responses`, SSE).
//!
//! Stateless: every request sends the whole history with `store: false`. Reasoning items
//! come back with `encrypted_content` (`include: ["reasoning.encrypted_content"]`) and are
//! replayed unchanged, in their original order, on later requests (see
//! [`crate::transport::ReplayMemo`]). Usage and error mapping match the Chat Completions
//! client.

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
    openai::{replay_arguments, tool_parameters},
    transport::{
        Delta, QUOTA, ReplayMemo, STREAM_IDLE_TIMEOUT, SseEvent, SseFramer, StreamDecoder,
        classify_http, classify_stream_error, excerpt, stream_request,
    },
};

#[derive(Debug, Clone)]
pub struct ResponsesOptions {
    /// Ask for reasoning summaries and encrypted reasoning (`reasoning.summary: "auto"`,
    /// `include: ["reasoning.encrypted_content"]`). Turn off for models without
    /// reasoning, which may reject both.
    pub reasoning: bool,
    /// The stream fails when no bytes arrive for this long.
    pub idle_timeout: Duration,
    /// Sent only when the request carries tools.
    pub parallel_tool_calls: bool,
    /// Extra request headers, for gateways that need them.
    pub headers: Vec<(String, String)>,
}

impl Default for ResponsesOptions {
    fn default() -> Self {
        Self {
            reasoning: true,
            idle_timeout: STREAM_IDLE_TIMEOUT,
            parallel_tool_calls: true,
            headers: Vec::new(),
        }
    }
}

pub struct ResponsesClient {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
    options: ResponsesOptions,
    memo: ReplayMemo,
}

impl std::fmt::Debug for ResponsesClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the key.
        f.debug_struct("ResponsesClient")
            .field("base_url", &self.base_url)
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl ResponsesClient {
    /// `base_url` is the API root, e.g. `https://api.openai.com/v1`; requests go to
    /// `{base_url}/responses`.
    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        options: ResponsesOptions,
    ) -> Self {
        let base_url = base_url.into();
        let http = crate::address::http_client_for(&base_url);
        Self::with_http(http, base_url, api_key, options)
    }

    /// Same as [`ResponsesClient::new`] with a caller-built HTTP client.
    pub fn with_http(
        http: reqwest::Client,
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        options: ResponsesOptions,
    ) -> Self {
        Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_string(),
            api_key: api_key.into(),
            options,
            memo: ReplayMemo::default(),
        }
    }
}

#[async_trait]
impl LlmClient for ResponsesClient {
    async fn chat(
        &self,
        request: ChatRequest,
        deltas: UnboundedSender<(StreamChannel, String)>,
        cancel: CancellationToken,
    ) -> Result<ChatResponse, LlmError> {
        let body = build_body(&request, &self.options, &self.memo);
        let mut builder = self
            .http
            .post(format!("{}/responses", self.base_url))
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .json(&body);
        if !self.api_key.is_empty() {
            builder = builder.bearer_auth(&self.api_key);
        }
        for (name, value) in &self.options.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        let parsed = stream_request(
            builder,
            ResponsesParser::default(),
            &deltas,
            &cancel,
            self.options.idle_timeout,
            classify_http,
        )
        .await?;
        if let Some(items) = parsed.replay
            && let Some(key) = ReplayMemo::key(&parsed.response.text, &parsed.response.tool_calls)
        {
            self.memo.insert(key, items);
        }
        Ok(parsed.response)
    }
}

// ---------------------------------------------------------------------------------------
// Request

pub(crate) fn build_body(
    request: &ChatRequest,
    options: &ResponsesOptions,
    memo: &ReplayMemo,
) -> Value {
    let mut instructions: Vec<&str> = Vec::new();
    let mut input: Vec<Value> = Vec::new();
    for message in &request.messages {
        match message {
            ChatMessage::System { text } if input.is_empty() => instructions.push(text),
            ChatMessage::System { text } => {
                input.push(json!({ "role": "developer", "content": text }));
            }
            ChatMessage::User { text, images } if images.is_empty() => {
                input.push(json!({ "role": "user", "content": text }));
            }
            ChatMessage::User { text, images } => {
                let mut content = Vec::with_capacity(images.len() + 1);
                if !text.is_empty() {
                    content.push(json!({ "type": "input_text", "text": text }));
                }
                for image in images {
                    content.push(if image.is_pdf() {
                        json!({ "type": "input_file", "filename": "document.pdf", "file_data": image.data_url() })
                    } else {
                        json!({ "type": "input_image", "image_url": image.data_url() })
                    });
                }
                input.push(json!({ "role": "user", "content": content }));
            }
            ChatMessage::Assistant {
                text,
                tool_calls,
                reasoning_meta,
                ..
            } => {
                // The items stored with the message, else those remembered in memory.
                let replay = reasoning_meta
                    .replay
                    .clone()
                    .or_else(|| ReplayMemo::key(text, tool_calls).and_then(|key| memo.get(&key)));
                if let Some(items) = replay {
                    input.extend(items);
                    continue;
                }
                if !text.is_empty() {
                    input.push(json!({ "role": "assistant", "content": text }));
                }
                for call in tool_calls {
                    input.push(json!({
                        "type": "function_call",
                        "call_id": call.id,
                        "name": call.name,
                        "arguments": replay_arguments(&call.arguments),
                    }));
                }
            }
            ChatMessage::Tool {
                call_id,
                content,
                image,
            } => {
                let output = match image {
                    Some(image) if image.is_pdf() => json!([
                        { "type": "input_text", "text": content },
                        { "type": "input_file", "filename": "document.pdf", "file_data": image.data_url() },
                    ]),
                    Some(image) => json!([
                        { "type": "input_text", "text": content },
                        { "type": "input_image", "image_url": image.data_url() },
                    ]),
                    None => json!(content),
                };
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": output,
                }));
            }
        }
    }
    let mut body = json!({
        "model": request.model,
        "input": input,
        "stream": true,
        "store": false,
    });
    if !instructions.is_empty() {
        body["instructions"] = json!(instructions.join("\n\n"));
    }
    if options.reasoning {
        body["include"] = json!(["reasoning.encrypted_content"]);
        body["reasoning"] = json!({ "summary": "auto" });
    }
    if let Some(effort) = crate::effort::effort_for(&request.model, request.effort) {
        body["reasoning"]["effort"] = json!(effort.as_str());
    }
    if request.max_output_tokens > 0 {
        body["max_output_tokens"] = json!(request.max_output_tokens);
    }
    if !request.tools.is_empty() {
        let tools: Vec<Value> = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool_parameters(&tool.parameters),
                    // Our schemas are not written for strict mode.
                    "strict": false,
                })
            })
            .collect();
        body["tools"] = Value::Array(tools);
        if options.parallel_tool_calls {
            body["parallel_tool_calls"] = json!(true);
        }
        match &request.tool_choice {
            ToolChoice::Auto => {}
            ToolChoice::None => body["tool_choice"] = json!("none"),
            ToolChoice::Required => body["tool_choice"] = json!("required"),
            ToolChoice::Tool(name) => {
                body["tool_choice"] = json!({ "type": "function", "name": name });
            }
        }
    }
    body
}

// ---------------------------------------------------------------------------------------
// Stream parsing

pub(crate) struct Parsed {
    pub response: ChatResponse,
    /// The output items to replay verbatim, when the reply carried reasoning items.
    pub replay: Option<Vec<Value>>,
}

#[derive(Default)]
struct Item {
    kind: String,
    item_id: Option<String>,
    call_id: Option<String>,
    name: String,
    arguments: String,
    /// The finished item as the provider sent it.
    done: Option<Value>,
}

#[derive(Default)]
pub(crate) struct ResponsesParser {
    framer: SseFramer,
    done: bool,
    items: BTreeMap<u64, Item>,
    text: String,
    reasoning: String,
    /// `response.reasoning_summary_text.delta` or `response.reasoning_text.delta`,
    /// whichever arrived first; the other is ignored so text is not doubled.
    reasoning_source: Option<String>,
    reasoning_part: Option<(u64, u64)>,
    finish: Option<FinishReason>,
    usage: Usage,
}

impl ResponsesParser {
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
        self.event(&kind, &data, out)
    }

    fn event(&mut self, kind: &str, data: &Value, out: &mut Vec<Delta>) -> Result<(), LlmError> {
        let index = data.get("output_index").and_then(Value::as_u64);
        let delta = data.get("delta").and_then(Value::as_str).unwrap_or("");
        match kind {
            "response.output_item.added" => {
                if let (Some(index), Some(item)) = (index, data.get("item")) {
                    let entry = self.items.entry(index).or_default();
                    absorb(entry, item);
                }
            }
            "response.output_item.done" => {
                if let (Some(index), Some(item)) = (index, data.get("item")) {
                    let entry = self.items.entry(index).or_default();
                    absorb(entry, item);
                    if let Some(arguments) = item.get("arguments").and_then(Value::as_str) {
                        entry.arguments = arguments.to_string();
                    }
                    entry.done = Some(item.clone());
                }
            }
            "response.output_text.delta" | "response.refusal.delta" if !delta.is_empty() => {
                self.text.push_str(delta);
                out.push((StreamChannel::Text, delta.to_string()));
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta"
                if !delta.is_empty() =>
            {
                let source = self
                    .reasoning_source
                    .get_or_insert_with(|| kind.to_string());
                if source != kind {
                    return Ok(());
                }
                let part = (
                    index.unwrap_or(0),
                    data.get("summary_index")
                        .or_else(|| data.get("content_index"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                );
                let mut text = String::new();
                if self.reasoning_part.is_some_and(|last| last != part)
                    && !self.reasoning.is_empty()
                {
                    text.push_str("\n\n");
                }
                self.reasoning_part = Some(part);
                text.push_str(delta);
                self.reasoning.push_str(&text);
                out.push((StreamChannel::Reasoning, text));
            }
            "response.function_call_arguments.delta" => {
                if let Some(item) = self.item_for(index, data) {
                    item.arguments.push_str(delta);
                }
            }
            "response.function_call_arguments.done" => {
                let arguments = data.get("arguments").and_then(Value::as_str);
                if let (Some(item), Some(arguments)) = (self.item_for(index, data), arguments) {
                    item.arguments = arguments.to_string();
                }
            }
            "response.completed" | "response.incomplete" | "response" => {
                let response = data.get("response").unwrap_or(data);
                self.complete(response, out);
            }
            "response.failed" => {
                let error = data
                    .pointer("/response/error")
                    .filter(|error| !error.is_null())
                    .cloned()
                    .unwrap_or_else(|| json!({ "message": "the response failed" }));
                return Err(classify_error(&error));
            }
            "error" => {
                let error = data.get("error").filter(|e| e.is_object()).unwrap_or(data);
                return Err(classify_error(error));
            }
            _ => {}
        }
        Ok(())
    }

    /// The item an argument delta belongs to: by output index, else by item id.
    fn item_for(&mut self, index: Option<u64>, data: &Value) -> Option<&mut Item> {
        if let Some(index) = index {
            return Some(self.items.entry(index).or_default());
        }
        let id = data.get("item_id").and_then(Value::as_str)?;
        self.items
            .values_mut()
            .find(|item| item.item_id.as_deref() == Some(id))
    }

    /// A final response object (`response.completed`, `response.incomplete`, or a
    /// non-streamed body).
    fn complete(&mut self, response: &Value, out: &mut Vec<Delta>) {
        self.done = true;
        if let Some(usage) = response.get("usage").filter(|usage| usage.is_object()) {
            self.usage = parse_usage(usage);
        }
        self.finish = Some(match response.get("status").and_then(Value::as_str) {
            Some("incomplete") => match response
                .pointer("/incomplete_details/reason")
                .and_then(Value::as_str)
            {
                Some("max_output_tokens") => FinishReason::Length,
                Some("content_filter") => FinishReason::ContentFilter,
                _ => FinishReason::Other,
            },
            _ => FinishReason::Stop,
        });
        // Items the stream did not announce (a non-streamed body, or a gateway that only
        // sends the final event).
        if self.items.is_empty()
            && let Some(output) = response.get("output").and_then(Value::as_array)
        {
            for (index, item) in output.iter().enumerate() {
                let entry = self.items.entry(index as u64).or_default();
                absorb(entry, item);
                if let Some(arguments) = item.get("arguments").and_then(Value::as_str) {
                    entry.arguments = arguments.to_string();
                }
                entry.done = Some(item.clone());
                if self.text.is_empty()
                    && item.get("type").and_then(Value::as_str) == Some("message")
                {
                    let text = message_text(item);
                    if !text.is_empty() {
                        out.push((StreamChannel::Text, text.clone()));
                        self.text = text;
                    }
                }
            }
        }
    }

    fn assemble(self) -> Result<Parsed, LlmError> {
        if !self.done {
            return Err(LlmError::Transport(
                "the stream ended before the response completed".into(),
            ));
        }
        let mut tool_calls = Vec::new();
        let mut replay = Vec::new();
        let mut complete = true;
        let mut reasoning_items = false;
        for (index, item) in self.items {
            match item.kind.as_str() {
                "function_call" => {
                    tool_calls.push(ToolCallRequest {
                        id: item
                            .call_id
                            .clone()
                            .or_else(|| item.item_id.clone())
                            .unwrap_or_else(|| format!("call_{index}")),
                        name: item.name.clone(),
                        arguments: item.arguments.clone(),
                    });
                }
                "reasoning" => reasoning_items = true,
                "message" => {}
                _ => continue,
            }
            match item.done {
                Some(done) => replay.push(done),
                None => complete = false,
            }
        }
        let finish = match self.finish.unwrap_or(FinishReason::Stop) {
            FinishReason::Stop | FinishReason::Other if !tool_calls.is_empty() => {
                FinishReason::ToolCalls
            }
            other => other,
        };
        let replay = (reasoning_items && complete).then_some(replay);
        Ok(Parsed {
            response: ChatResponse {
                text: self.text,
                reasoning: (!self.reasoning.is_empty()).then_some(self.reasoning),
                // Persisted by the loop, so encrypted reasoning survives a restart.
                reasoning_meta: ReasoningMeta {
                    field: None,
                    replay: replay.clone(),
                },
                tool_calls,
                finish,
                usage: self.usage,
            },
            replay,
        })
    }
}

impl StreamDecoder for ResponsesParser {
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
                    Ok(value) if value.get("error").is_some_and(|e| !e.is_null()) => {
                        Err(classify_error(&value["error"]))
                    }
                    Ok(value) => {
                        self.complete(&value, &mut out);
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

/// Copies the identifying fields of an output item.
fn absorb(entry: &mut Item, item: &Value) {
    let text = |field: &str| {
        item.get(field)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    if let Some(kind) = text("type") {
        entry.kind = kind;
    }
    if let Some(id) = text("id") {
        entry.item_id = Some(id);
    }
    if let Some(call_id) = text("call_id") {
        entry.call_id = Some(call_id);
    }
    if let Some(name) = text("name") {
        entry.name = name;
    }
}

fn message_text(item: &Value) -> String {
    item.get("content")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter_map(|part| {
                    part.get("text")
                        .or_else(|| part.get("refusal"))
                        .and_then(Value::as_str)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `input_tokens` includes cached input and `output_tokens` includes reasoning, the same
/// inclusive totals as Chat Completions.
fn parse_usage(usage: &Value) -> Usage {
    let number = |pointer: &str| usage.pointer(pointer).and_then(Value::as_u64).unwrap_or(0);
    Usage {
        input_tokens: number("/input_tokens"),
        output_tokens: number("/output_tokens"),
        cached_tokens: number("/input_tokens_details/cached_tokens"),
    }
}

/// A Responses error object (`{code, message, param}`), in a `response.failed` or
/// `error` event, or a plain JSON body.
fn classify_error(error: &Value) -> LlmError {
    let text = error.to_string();
    let code = error.get("code").and_then(Value::as_str).unwrap_or("");
    if QUOTA.is_match(&text) {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or(&text);
        return LlmError::Http {
            status: 429,
            body: excerpt(message),
        };
    }
    match classify_stream_error(error) {
        // Named codes other than server errors describe the request (an invalid prompt,
        // a policy refusal, a bad image): sending it again will not help.
        LlmError::Http { status: 500, body }
            if !code.is_empty() && code != "server_error" && !code.contains("timeout") =>
        {
            LlmError::Http { status: 400, body }
        }
        other => other,
    }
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

    fn completed(usage: Value) -> Value {
        json!({"type":"response.completed","response":{"id":"resp_1","status":"completed","usage":usage}})
    }

    /// Feeds `bytes` in pieces of `step` bytes.
    fn parse_split(bytes: &[u8], step: usize) -> (String, String, Result<Parsed, LlmError>) {
        let mut parser = ResponsesParser::default();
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

    fn reasoning_item() -> Value {
        json!({"id":"rs_1","type":"reasoning","summary":[{"type":"summary_text","text":"Plan."}],
               "encrypted_content":"gAAAA-opaque"})
    }

    /// Reasoning, then two function calls whose arguments arrive interleaved.
    fn tool_stream() -> String {
        events(&[
            json!({"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}),
            json!({"type":"response.output_item.added","output_index":0,
                   "item":{"id":"rs_1","type":"reasoning","summary":[]}}),
            json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_1","output_index":0,"summary_index":0,"delta":"Pl"}),
            json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_1","output_index":0,"summary_index":0,"delta":"an."}),
            json!({"type":"response.output_item.done","output_index":0,"item":reasoning_item()}),
            json!({"type":"response.output_item.added","output_index":1,
                   "item":{"id":"fc_1","type":"function_call","call_id":"call_a","name":"read","arguments":""}}),
            json!({"type":"response.output_item.added","output_index":2,
                   "item":{"id":"fc_2","type":"function_call","call_id":"call_b","name":"grep","arguments":""}}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","output_index":1,"delta":"{\"path\":"}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_2","output_index":2,"delta":"{\"pat"}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","output_index":1,"delta":"\"a.rs\"}"}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_2","output_index":2,"delta":"tern\":\"x\"}"}),
            json!({"type":"response.function_call_arguments.done","item_id":"fc_1","output_index":1,"arguments":"{\"path\":\"a.rs\"}"}),
            json!({"type":"response.output_item.done","output_index":1,
                   "item":{"id":"fc_1","type":"function_call","status":"completed","call_id":"call_a","name":"read","arguments":"{\"path\":\"a.rs\"}"}}),
            json!({"type":"response.output_item.done","output_index":2,
                   "item":{"id":"fc_2","type":"function_call","status":"completed","call_id":"call_b","name":"grep","arguments":"{\"pattern\":\"x\"}"}}),
            completed(
                json!({"input_tokens":120,"input_tokens_details":{"cached_tokens":100},
                             "output_tokens":30,"output_tokens_details":{"reasoning_tokens":12},"total_tokens":150}),
            ),
        ])
    }

    #[test]
    fn parallel_tool_calls_with_split_arguments_at_any_split() {
        let stream = tool_stream();
        for step in [1, 2, 3, 7, 64, 4096] {
            let (_, reasoning, result) = parse_split(stream.as_bytes(), step);
            let parsed = result.unwrap_or_else(|error| panic!("step {step}: {error}"));
            let response = parsed.response;
            assert_eq!(reasoning, "Plan.");
            assert_eq!(response.reasoning.as_deref(), Some("Plan."));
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
            let replay = parsed.replay.unwrap();
            assert_eq!(replay.len(), 3);
            assert_eq!(replay[0], reasoning_item());
        }
    }

    #[test]
    fn finish_reasons_and_stream_errors() {
        let incomplete = events(&[
            json!({"type":"response.output_text.delta","output_index":0,"delta":"partial"}),
            json!({"type":"response.incomplete","response":{"status":"incomplete",
                   "incomplete_details":{"reason":"max_output_tokens"}}}),
        ]);
        let (text, _, result) = parse_split(incomplete.as_bytes(), 5);
        assert_eq!(text, "partial");
        assert_eq!(result.unwrap().response.finish, FinishReason::Length);

        let filtered = events(&[
            json!({"type":"response.incomplete","response":{"status":"incomplete",
                   "incomplete_details":{"reason":"content_filter"}}}),
        ]);
        assert_eq!(
            parse_split(filtered.as_bytes(), 9)
                .2
                .unwrap()
                .response
                .finish,
            FinishReason::ContentFilter
        );

        let failed = |error: Value| {
            events(&[
                json!({"type":"response.failed","response":{"status":"failed","error":error}}),
            ])
        };
        let cases = [
            (
                failed(json!({"code":"rate_limit_exceeded","message":"Rate limit reached"})),
                "rate",
            ),
            (
                failed(
                    json!({"code":"context_length_exceeded","message":"Your input exceeds the context window of this model."}),
                ),
                "overflow",
            ),
            (
                failed(json!({"code":"server_error","message":"boom"})),
                "server",
            ),
            (
                failed(json!({"code":"invalid_prompt","message":"bad"})),
                "request",
            ),
            (
                events(&[
                    json!({"type":"error","code":"insufficient_quota","message":"You exceeded your current quota"}),
                ]),
                "quota",
            ),
            (
                events(&[
                    json!({"type":"error","code":"server_error","message":"The server had an error"}),
                ]),
                "server",
            ),
        ];
        for (stream, expected) in cases {
            let error = parse_split(stream.as_bytes(), 11).2.err().unwrap();
            match expected {
                "rate" => assert!(matches!(error, LlmError::RateLimited { .. }), "{error:?}"),
                "overflow" => assert!(matches!(error, LlmError::ContextOverflow(_)), "{error:?}"),
                "server" => {
                    assert!(
                        matches!(error, LlmError::Http { status: 500, .. }),
                        "{error:?}"
                    );
                    assert!(error.is_retryable());
                }
                "request" => assert!(matches!(error, LlmError::Http { status: 400, .. })),
                "quota" => {
                    assert!(
                        matches!(error, LlmError::Http { status: 429, .. }),
                        "{error:?}"
                    );
                    assert!(!error.is_retryable());
                }
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn a_stream_cut_before_completion_is_a_transport_error() {
        let stream =
            events(&[json!({"type":"response.output_text.delta","output_index":0,"delta":"a"})]);
        assert!(matches!(
            parse_split(stream.as_bytes(), 4).2,
            Err(LlmError::Transport(_))
        ));
    }

    fn tools() -> Vec<ToolDescriptor> {
        vec![ToolDescriptor {
            name: "read".into(),
            description: "Read".into(),
            parameters: json!({"type":"object"}),
            read_only: true,
        }]
    }

    #[test]
    fn request_body_shape_with_image_output_and_tool_choice() {
        let request = ChatRequest {
            model: "gpt-5".into(),
            messages: vec![
                ChatMessage::System { text: "s1".into() },
                ChatMessage::System { text: "s2".into() },
                ChatMessage::User {
                    text: "u".into(),
                    images: Vec::new(),
                },
                ChatMessage::Assistant {
                    text: "looking".into(),
                    reasoning: Some("why".into()),
                    reasoning_meta: Default::default(),
                    tool_calls: vec![ToolCallRequest {
                        id: "c1".into(),
                        name: "read".into(),
                        arguments: String::new(),
                    }],
                },
                ChatMessage::Tool {
                    call_id: "c1".into(),
                    content: "shot".into(),
                    image: Some(ImagePart {
                        media_type: "image/png".into(),
                        data: "iVBO".into(),
                    }),
                },
            ],
            tools: tools(),
            max_output_tokens: 500,
            tool_choice: ToolChoice::Tool("read".into()),
            effort: None,
        };
        let body = build_body(
            &request,
            &ResponsesOptions::default(),
            &ReplayMemo::default(),
        );
        assert_eq!(
            body,
            json!({
                "model": "gpt-5",
                "instructions": "s1\n\ns2",
                "input": [
                    {"role":"user","content":"u"},
                    {"role":"assistant","content":"looking"},
                    {"type":"function_call","call_id":"c1","name":"read","arguments":"{}"},
                    {"type":"function_call_output","call_id":"c1","output":[
                        {"type":"input_text","text":"shot"},
                        {"type":"input_image","image_url":"data:image/png;base64,iVBO"}
                    ]},
                ],
                "stream": true,
                "store": false,
                "include": ["reasoning.encrypted_content"],
                "reasoning": {"summary":"auto"},
                "max_output_tokens": 500,
                "tools": [{"type":"function","name":"read","description":"Read",
                           "parameters":{"type":"object"},"strict":false}],
                "parallel_tool_calls": true,
                "tool_choice": {"type":"function","name":"read"},
            })
        );
        let options = ResponsesOptions {
            reasoning: false,
            ..ResponsesOptions::default()
        };
        let body = build_body(
            &ChatRequest {
                tool_choice: ToolChoice::Required,
                ..request
            },
            &options,
            &ReplayMemo::default(),
        );
        assert!(body.get("include").is_none() && body.get("reasoning").is_none());
        assert_eq!(body["tool_choice"], json!("required"));
    }

    fn client(base: &str) -> ResponsesClient {
        ResponsesClient::with_http(
            fake_server::http(),
            format!("{base}/v1/"),
            "sk-test",
            ResponsesOptions::default(),
        )
    }

    async fn send(
        client: &ResponsesClient,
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
    async fn streams_text_from_a_local_server() {
        let stream = events(&[
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg_1","type":"message","role":"assistant","content":[]}}),
            json!({"type":"response.output_text.delta","item_id":"msg_1","output_index":0,"content_index":0,"delta":"Héllo "}),
            json!({"type":"response.output_text.delta","item_id":"msg_1","output_index":0,"content_index":0,"delta":"wörld ✓"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"id":"msg_1","type":"message","role":"assistant",
                   "content":[{"type":"output_text","text":"Héllo wörld ✓","annotations":[]}]}}),
            completed(
                json!({"input_tokens":9,"output_tokens":3,"input_tokens_details":{"cached_tokens":0}}),
            ),
        ]);
        let (base, server) = fake_server::serve(vec![sse(&stream)]).await;
        let (result, streamed) = send(
            &client(&base),
            ChatRequest {
                model: "gpt-5-mini".into(),
                messages: vec![ChatMessage::User {
                    text: "hi".into(),
                    images: Vec::new(),
                }],
                max_output_tokens: 64,
                ..ChatRequest::default()
            },
        )
        .await;
        let response = result.unwrap();
        assert_eq!(response.text, "Héllo wörld ✓");
        assert_eq!(streamed, "Héllo wörld ✓");
        assert_eq!(response.finish, FinishReason::Stop);
        assert_eq!(response.usage.input_tokens, 9);
        let seen = server.await.unwrap();
        assert!(seen[0].head.starts_with("POST /v1/responses HTTP/1.1"));
        assert_eq!(
            seen[0].header("authorization").as_deref(),
            Some("Bearer sk-test")
        );
        assert_eq!(
            seen[0].body["input"],
            json!([{"role":"user","content":"hi"}])
        );
        assert_eq!(seen[0].body["store"], json!(false));
        assert_eq!(seen[0].body["max_output_tokens"], json!(64));
    }

    #[tokio::test]
    async fn encrypted_reasoning_is_replayed_verbatim_on_the_next_request() {
        let (base, server) = fake_server::serve(vec![
            sse(&tool_stream()),
            sse(&events(&[completed(
                json!({"input_tokens":1,"output_tokens":1}),
            )])),
        ])
        .await;
        let client = client(&base);
        let user = ChatMessage::User {
            text: "go".into(),
            images: Vec::new(),
        };
        let (first, _) = send(
            &client,
            ChatRequest {
                model: "gpt-5".into(),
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
        let (second, _) = send(
            &client,
            ChatRequest {
                model: "gpt-5".into(),
                messages,
                tools: tools(),
                ..ChatRequest::default()
            },
        )
        .await;
        second.unwrap();
        let seen = server.await.unwrap();
        assert_eq!(
            seen[1].body["input"],
            json!([
                {"role":"user","content":"go"},
                reasoning_item(),
                {"id":"fc_1","type":"function_call","status":"completed","call_id":"call_a","name":"read","arguments":"{\"path\":\"a.rs\"}"},
                {"id":"fc_2","type":"function_call","status":"completed","call_id":"call_b","name":"grep","arguments":"{\"pattern\":\"x\"}"},
                {"type":"function_call_output","call_id":"call_a","output":"out call_a"},
                {"type":"function_call_output","call_id":"call_b","output":"out call_b"},
            ])
        );
    }

    #[tokio::test]
    async fn http_errors_and_a_mid_stream_disconnect() {
        let cut = format!(
            "{}event: response.output_text.delta\ndata: {{\"type\":\"response.output_te",
            events(&[json!({"type":"response.output_text.delta","output_index":0,"delta":"a"})])
        );
        let (base, server) = fake_server::serve(vec![
            fake_server::error(429, "retry-after: 3\r\n", r#"{"error":{"message":"slow down","code":"rate_limit_exceeded"}}"#),
            fake_server::error(400, "", r#"{"error":{"message":"Your input exceeds the context window of this model.","code":"context_length_exceeded"}}"#),
            fake_server::error(401, "", r#"{"error":{"message":"Incorrect API key provided"}}"#),
            fake_server::error(502, "", "bad gateway"),
            sse(&cut),
        ])
        .await;
        let client = client(&base);
        let request = || ChatRequest {
            model: "gpt-5".into(),
            messages: vec![ChatMessage::User {
                text: "x".into(),
                images: Vec::new(),
            }],
            ..ChatRequest::default()
        };
        let mut errors = Vec::new();
        for _ in 0..5 {
            errors.push(send(&client, request()).await.0.unwrap_err());
        }
        assert!(matches!(
            errors[0],
            LlmError::RateLimited {
                retry_after_ms: Some(3000)
            }
        ));
        assert!(matches!(errors[1], LlmError::ContextOverflow(_)));
        assert!(
            matches!(&errors[2], LlmError::Auth(message) if message == "Incorrect API key provided")
        );
        assert!(
            matches!(errors[3], LlmError::Http { status: 502, .. }) && errors[3].is_retryable()
        );
        assert!(
            matches!(errors[4], LlmError::Transport(_)),
            "{:?}",
            errors[4]
        );
        server.await.unwrap();
    }

    #[test]
    fn effort_maps_to_reasoning_effort() {
        let request = |model: &str, effort| ChatRequest {
            model: model.into(),
            messages: vec![ChatMessage::User {
                text: "u".into(),
                images: Vec::new(),
            }],
            effort,
            ..ChatRequest::default()
        };
        let body = build_body(
            &request("gpt-5", Some(d1v_proto::Effort::Medium)),
            &ResponsesOptions::default(),
            &ReplayMemo::default(),
        );
        assert_eq!(
            body["reasoning"],
            json!({"summary": "auto", "effort": "medium"})
        );
        // Without summaries the effort still goes in `reasoning`.
        let options = ResponsesOptions {
            reasoning: false,
            ..ResponsesOptions::default()
        };
        let body = build_body(
            &request("o3", Some(d1v_proto::Effort::Low)),
            &options,
            &ReplayMemo::default(),
        );
        assert_eq!(body["reasoning"], json!({"effort": "low"}));
        let body = build_body(
            &request("gpt-4.1", Some(d1v_proto::Effort::High)),
            &options,
            &ReplayMemo::default(),
        );
        assert!(body.get("reasoning").is_none(), "{body}");
        let body = build_body(
            &request("gpt-5", None),
            &ResponsesOptions::default(),
            &ReplayMemo::default(),
        );
        assert_eq!(body["reasoning"], json!({"summary": "auto"}));
    }

    #[test]
    fn user_attachments_are_native_input_parts() {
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
            &ResponsesOptions::default(),
            &ReplayMemo::default(),
        );
        assert_eq!(
            body["input"][0],
            json!({"role": "user", "content": [
                {"type": "input_text", "text": "what is in these?"},
                {"type": "input_image", "image_url": "data:image/png;base64,iVBO"},
                {"type": "input_file", "filename": "document.pdf", "file_data": "data:application/pdf;base64,JVBE"},
            ]})
        );
        assert_eq!(
            body["input"][1],
            json!({"role": "user", "content": "plain"})
        );
    }
}

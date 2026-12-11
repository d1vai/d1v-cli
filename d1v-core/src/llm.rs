use async_trait::async_trait;
use d1v_proto::{Effort, StreamChannel, ToolDescriptor, Usage};
use tokio::sync::mpsc::UnboundedSender;

use crate::CancellationToken;

#[derive(Debug, Clone, PartialEq)]
pub enum ChatMessage {
    System {
        text: String,
    },
    User {
        text: String,
    },
    Assistant {
        text: String,
        reasoning: Option<String>,
        tool_calls: Vec<ToolCallRequest>,
    },
    Tool {
        call_id: String,
        content: String,
        /// A picture the tool returned (a screenshot), sent in each protocol's native
        /// shape. `None` for text-only results.
        image: Option<ImagePart>,
    },
}

/// Base64-encoded image bytes and their MIME type (`image/png`, `image/jpeg`, ...).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImagePart {
    pub media_type: String,
    /// Standard base64 without line breaks.
    pub data: String,
}

impl ImagePart {
    /// `data:<media_type>;base64,<data>`.
    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.media_type, self.data)
    }
}

/// Whether and which tool the model must call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ToolChoice {
    /// The model decides. Nothing is sent, so the provider default applies.
    #[default]
    Auto,
    /// No tool calls, even though tools are listed.
    None,
    /// At least one tool call.
    Required,
    /// This tool.
    Tool(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolCallRequest {
    pub id: String,
    pub name: String,
    /// Raw JSON text as the model wrote it; may be malformed.
    pub arguments: String,
}

#[derive(Debug, Clone, Default)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolDescriptor>,
    pub max_output_tokens: u32,
    /// Only sent when tools are listed and the choice is not [`ToolChoice::Auto`].
    pub tool_choice: ToolChoice,
    /// Reasoning effort. Each client maps it to its protocol's field and sends nothing
    /// when the model does not support it.
    pub effort: Option<Effort>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChatResponse {
    pub text: String,
    pub reasoning: Option<String>,
    pub tool_calls: Vec<ToolCallRequest>,
    pub finish: FinishReason,
    pub usage: Usage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinishReason {
    Stop,
    ToolCalls,
    /// The output limit cut the reply short.
    Length,
    ContentFilter,
    Other,
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum LlmError {
    /// The request did not fit the model's context window.
    #[error("context window exceeded: {0}")]
    ContextOverflow(String),
    #[error("rate limited")]
    RateLimited { retry_after_ms: Option<u64> },
    #[error("authentication failed: {0}")]
    Auth(String),
    #[error("provider returned {status}: {body}")]
    Http { status: u16, body: String },
    #[error("connection failed: {0}")]
    Transport(String),
    #[error("cancelled")]
    Cancelled,
}

impl LlmError {
    /// Worth sending the same request again after a pause.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::RateLimited { .. } | Self::Transport(_) => true,
            // OC also retries 409 (a conflicting request in flight).
            Self::Http { status, .. } => *status >= 500 || *status == 409,
            _ => false,
        }
    }
}

/// One model endpoint. Retries are the caller's job; this sends a single request.
#[async_trait]
pub trait LlmClient: Send + Sync {
    /// Streams one reply. Text and reasoning fragments go to `deltas` as they arrive;
    /// the assembled reply is returned at the end.
    async fn chat(
        &self,
        request: ChatRequest,
        deltas: UnboundedSender<(StreamChannel, String)>,
        cancel: CancellationToken,
    ) -> Result<ChatResponse, LlmError>;
}

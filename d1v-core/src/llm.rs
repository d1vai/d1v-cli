use async_trait::async_trait;
use d1v_proto::{StreamChannel, ToolDescriptor, Usage};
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
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolCallRequest {
    pub id: String,
    pub name: String,
    /// Raw JSON text as the model wrote it; may be malformed.
    pub arguments: String,
}

#[derive(Debug, Clone)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolDescriptor>,
    pub max_output_tokens: u32,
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
            Self::Http { status, .. } => *status >= 500,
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

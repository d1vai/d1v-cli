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
        /// Pictures and PDFs the user attached, sent in each protocol's native shape
        /// after the text.
        images: Vec<ImagePart>,
    },
    Assistant {
        text: String,
        reasoning: Option<String>,
        /// Where the reasoning came from and what goes back with it.
        reasoning_meta: ReasoningMeta,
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

impl ChatMessage {
    /// A text-only user message.
    pub fn user(text: impl Into<String>) -> Self {
        Self::User {
            text: text.into(),
            images: Vec::new(),
        }
    }
}

/// What a reply's reasoning needs to be replayed faithfully (spec 6.4).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReasoningMeta {
    /// The wire field the reasoning text arrived in (`reasoning_content`, `reasoning`,
    /// `reasoning_text`). The text goes back in the same field; `None` when the protocol
    /// has no such field or the reasoning is from an earlier turn.
    pub field: Option<String>,
    /// Provider blocks to send back verbatim: Anthropic thinking blocks with their
    /// signatures, Responses reasoning items with their encrypted content.
    pub replay: Option<Vec<serde_json::Value>>,
}

/// Base64-encoded image bytes and their MIME type (`image/png`, `image/jpeg`, ...,
/// or `application/pdf` for a document).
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

    /// A PDF document rather than a picture.
    pub fn is_pdf(&self) -> bool {
        self.media_type == "application/pdf"
    }
}

/// Standard base64 with padding and no line breaks (RFC 4648).
pub fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn base64_matches_rfc_4648() {
        for (input, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(super::base64(input.as_bytes()), expected);
        }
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
    pub reasoning_meta: ReasoningMeta,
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
    /// A server error (5xx) whose reply said when to try again (`retry-after`).
    #[error("provider returned {status}: {body}")]
    ServerBusy {
        status: u16,
        body: String,
        retry_after_ms: u64,
    },
    #[error("connection failed: {0}")]
    Transport(String),
    /// The endpoint cannot be reached and waiting will not help soon (a cloud endpoint
    /// while this machine is offline). Not retried; the message is for the user as is.
    #[error("{0}")]
    Unreachable(String),
    #[error("cancelled")]
    Cancelled,
}

impl LlmError {
    /// Worth sending the same request again after a pause.
    /// The delay the provider asked for, if any.
    pub fn retry_after_ms(&self) -> Option<u64> {
        match self {
            Self::RateLimited { retry_after_ms } => *retry_after_ms,
            Self::ServerBusy { retry_after_ms, .. } => Some(*retry_after_ms),
            _ => None,
        }
    }

    pub fn is_retryable(&self) -> bool {
        match self {
            Self::RateLimited { .. } | Self::Transport(_) | Self::ServerBusy { .. } => true,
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

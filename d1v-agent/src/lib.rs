//! The coding agent of the d1v local daemon: an [`LlmClient`](d1v_core::LlmClient) for
//! OpenAI-compatible endpoints ([`OpenAiClient`]), the turn loop ([`Agent`]), history
//! reconstruction, compaction and subagents.
//!
//! See docs/local-daemon/ARCHITECTURE.md and docs/local-daemon/agent-loop-spec.md.

pub mod address;
pub mod agent;
pub mod anthropic;
pub mod bus;
pub mod catalog;
pub mod compaction;
pub mod connect_browser;
pub mod deferred;
pub mod effort;
pub mod fork;
pub mod history;
pub mod lend;
pub mod openai;
pub mod prompt;
pub mod repair;
pub mod responses;
pub mod rewind;
pub mod subagent;
pub mod title;
mod transport;
pub mod wrap_up;

pub use address::is_local_address;
pub use agent::{Agent, AgentConfig};
pub use anthropic::{AnthropicAuth, AnthropicClient, AnthropicOptions};
pub use effort::{ClaudeThinking, claude_thinking, supports_effort};
pub use openai::{MaxTokensField, OpenAiClient, OpenAiOptions};
pub use responses::{ResponsesClient, ResponsesOptions};
pub use transport::cannot_connect;

#[cfg(test)]
mod testing;
#[cfg(test)]
mod tests;

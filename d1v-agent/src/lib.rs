//! The coding agent of the d1v local daemon: an [`LlmClient`](d1v_core::LlmClient) for
//! OpenAI-compatible endpoints ([`OpenAiClient`]), the turn loop ([`Agent`]), history
//! reconstruction, compaction and subagents.
//!
//! See docs/local-daemon/ARCHITECTURE.md and docs/local-daemon/agent-loop-spec.md.

pub mod agent;
pub mod compaction;
pub mod history;
pub mod openai;
pub mod prompt;
pub mod subagent;
pub mod title;
pub mod wrap_up;

pub use agent::{Agent, AgentConfig};
pub use openai::{MaxTokensField, OpenAiClient, OpenAiOptions};

#[cfg(test)]
mod testing;
#[cfg(test)]
mod tests;

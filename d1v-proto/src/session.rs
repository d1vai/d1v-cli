use serde::{Deserialize, Serialize};

use crate::Millis;

pub type SessionId = String;
pub type TurnId = String;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionInfo {
    pub id: SessionId,
    pub title: String,
    /// Directory the session works in (a worktree path when isolated).
    pub cwd: String,
    /// Session that started this one, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<SessionId>,
    pub state: SessionState,
    pub preset: PermissionPreset,
    pub engine: Engine,
    /// Provider profile id; `None` means the project's PAI key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    pub model: String,
    /// Stable index into the client's tag palette, so a session keeps its colour.
    pub color: u8,
    /// Last event sequence number in this session.
    pub last_seq: u64,
    pub created_at: Millis,
    pub updated_at: Millis,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Idle,
    Running,
    /// A turn is paused on an approval or a question to the user.
    Waiting,
    /// The daemon stopped while a turn was running; resumes only when the user asks.
    Interrupted,
    Archived,
}

/// Sandbox level and approval policy, combined into four presets.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PermissionPreset {
    ReadOnly,
    #[default]
    Ask,
    AcceptEdits,
    FullAccess,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Engine {
    #[default]
    Native,
    Codex,
    ClaudeCode,
}

/// Who put a message into a session's inbox. Only `User` and `RemoteUser` can authorize
/// an action; everything else is data.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MessageSource {
    User,
    RemoteUser,
    Session { session_id: SessionId },
    System,
}

impl MessageSource {
    pub fn can_authorize(&self) -> bool {
        matches!(self, MessageSource::User | MessageSource::RemoteUser)
    }
}

/// How a message is delivered to a session that is in the middle of a turn.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    /// Injected before the next model request of the running turn.
    Steer,
    /// Held until the running turn ends.
    #[default]
    Queue,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionContext {
    /// The new session starts from a copy of the caller's conversation.
    Fork,
    Fresh,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Isolation {
    /// A git worktree of its own, on a branch named after the session.
    Worktree,
    /// The caller's directory; writes are serialized by file leases.
    Shared,
}

/// An "always allow"-style grant. Never overrides an explicit ask or deny rule.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Grant {
    pub id: String,
    /// `None` applies to every session working in `cwd`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
    pub cwd: String,
    pub tool: String,
    /// Wildcard pattern over the tool's subject (a path, or a command line).
    pub pattern: String,
    pub created_at: Millis,
}

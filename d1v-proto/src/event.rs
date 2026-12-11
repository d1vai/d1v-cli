use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{MessageSource, Millis, SessionId, TaskId, TurnId};

/// A durable, replayable entry in a session's append-only log. `seq` starts at 1 and
/// has no gaps within a session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Event {
    pub session_id: SessionId,
    pub seq: u64,
    pub at: Millis,
    /// Which agent in the session produced it: `["main"]` or `["main", "explore#2"]`.
    pub agent_path: Vec<String>,
    #[serde(flatten)]
    pub body: EventBody,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventBody {
    /// A message taken from the inbox and shown to the model.
    Message {
        source: MessageSource,
        text: String,
    },
    TurnStarted {
        turn_id: TurnId,
    },
    /// Complete assistant text of one step. Live deltas are not events.
    AssistantText {
        turn_id: TurnId,
        text: String,
    },
    Reasoning {
        turn_id: TurnId,
        text: String,
    },
    /// Written before the tool runs.
    ToolCall {
        turn_id: TurnId,
        call_id: String,
        name: String,
        arguments: Value,
    },
    ToolResult {
        turn_id: TurnId,
        call_id: String,
        status: ToolStatus,
        /// What the model sees.
        output: String,
        /// Structured extras for clients (a diff, a task id, ...). Not shown to the model.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<Value>,
    },
    ApprovalRequested {
        turn_id: TurnId,
        approval: Approval,
    },
    ApprovalResolved {
        approval_id: String,
        decision: Decision,
        by: Option<MessageSource>,
    },
    /// The pinned task list of the running turn; each update replaces the previous one.
    Todo {
        turn_id: TurnId,
        items: Vec<TodoItem>,
    },
    /// History before `through_seq` was replaced, for the model, by `summary`. The
    /// events themselves stay in the log.
    Compacted {
        through_seq: u64,
        summary: String,
    },
    /// A background task started by this session changed state.
    TaskNote {
        task_id: TaskId,
        text: String,
    },
    TurnFinished {
        turn_id: TurnId,
        outcome: TurnOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wrap_up: Option<WrapUp>,
        usage: Usage,
    },
    Error {
        message: String,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Ok,
    Error,
    /// The user or policy refused it.
    Denied,
    /// The daemon stopped before the tool reported back.
    Interrupted,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Approval {
    pub id: String,
    pub call_id: String,
    pub tool: String,
    /// One line: what will happen.
    pub summary: String,
    /// The path or command line the decision is about.
    pub subject: String,
    /// Unified diff for file edits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
    /// Pattern an "always allow" answer would grant, when one may be offered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_pattern: Option<String>,
    /// True when a remote user may not answer and it must be confirmed on this Mac.
    #[serde(default)]
    pub local_only: bool,
}

/// Anything other than `Allow*` means the tool does not run.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    AllowOnce,
    AllowAlways,
    Reject,
    Cancelled,
    /// No client could be asked, or the request timed out.
    Unavailable,
}

impl Decision {
    pub fn allows(self) -> bool {
        matches!(self, Self::AllowOnce | Self::AllowAlways)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TodoItem {
    pub content: String,
    pub status: TodoStatus,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TurnOutcome {
    Completed,
    Interrupted,
    Failed,
    /// Stopped at the step limit.
    StepLimit,
}

/// Two or three sentences on where things stand, and at most one question.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WrapUp {
    pub recap: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<String>,
    #[serde(default)]
    pub actions: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
}

/// Live text of the step in progress. Not replayable: after a reconnect the client
/// reads `sessions.get`, which carries the text so far.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StreamDelta {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub agent_path: Vec<String>,
    pub channel: StreamChannel,
    pub text: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StreamChannel {
    Text,
    Reasoning,
}

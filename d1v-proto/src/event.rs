use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    Attachment, FileRestoreReport, Mention, MessageSource, Millis, SessionId, TaskId, TurnId,
};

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
        /// Files sent with the message; omitted when none.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<Attachment>,
        /// `@` mentions, as sent plus what the daemon resolved; omitted when none.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        mentions: Vec<Mention>,
    },
    TurnStarted {
        turn_id: TurnId,
        /// The session was planning (`SessionInfo::plan`): the turn only reads, and the plan
        /// it proposes stands in its text between `<proposed_plan>` and `</proposed_plan>`,
        /// each on a line of its own. Sent only when true.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        plan: bool,
    },
    /// Complete assistant text of one step. Live deltas are not events.
    AssistantText {
        turn_id: TurnId,
        text: String,
    },
    Reasoning {
        turn_id: TurnId,
        text: String,
        /// The provider's field the reasoning arrived in (`reasoning_content`,
        /// `reasoning`, `reasoning_text`), so it is replayed in the same one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        field: Option<String>,
        /// Opaque provider blocks that must go back verbatim with this reply (Anthropic
        /// thinking blocks with their signatures, Responses reasoning items). Clients
        /// should ignore it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay: Option<Value>,
    },
    /// Written before the tool runs.
    ToolCall {
        turn_id: TurnId,
        call_id: String,
        name: String,
        arguments: Value,
    },
    /// The call is about to run (after its approval, if one was needed). A `ToolCall`
    /// without this marker and without a result never started; one with it and no result
    /// has an unknown outcome.
    ToolStarted {
        turn_id: TurnId,
        call_id: String,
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
        /// What the user wrote when rejecting; the model receives it as the tool result.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        feedback: Option<String>,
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
    /// The conversation went back to the state right after event `through_seq`
    /// (`sessions.rewind`). Every event of the session (any agent path) with a sequence
    /// number between `through_seq` and this event's own is no longer in effect: the
    /// model's history, forks and everything else derived from the log leave it out.
    /// The events stay in the log. Rewinds compose: an event is in effect unless some
    /// later `Rewound` event has a `through_seq` below it, so a client drops its rows
    /// after `through_seq` and keeps going. Clients that do not know the kind ignore it.
    Rewound {
        through_seq: u64,
    },
    /// Files this session changed went back to how they were right after event
    /// `through_seq` (`sessions.rewind` with `restore`). The conversation is not affected
    /// by this event; when it was rewound too, a `Rewound` event comes just before. It is
    /// written after the files, so `report` says what really happened.
    FilesRestored {
        /// Also the turn id of the restore's entries in the file journal.
        restore_id: String,
        through_seq: u64,
        /// The conversation was rewound in the same step.
        #[serde(default)]
        conversation: bool,
        report: FileRestoreReport,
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
    /// A shell command that will run without a sandbox (Windows, which has none).
    /// No "always allow" is offered for it (`grant_pattern` is absent), and the app
    /// should say so. Sent only when true; older daemons and the macOS and Linux
    /// daemons never send it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unsandboxed: bool,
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_rewind_on_the_wire() {
        let event = Event {
            session_id: "ses_1".into(),
            seq: 12,
            at: 5,
            agent_path: vec!["main".into()],
            body: EventBody::Rewound { through_seq: 4 },
        };
        let wire = json!({"session_id": "ses_1", "seq": 12, "at": 5, "agent_path": ["main"],
                          "type": "rewound", "through_seq": 4});
        assert_eq!(serde_json::to_value(&event).unwrap(), wire);
        assert_eq!(serde_json::from_value::<Event>(wire).unwrap(), event);
    }
    /// `unsandboxed` is additive: absent when false (every approval on macOS and
    /// Linux, so their wire bytes are unchanged), and an approval without it decodes.
    #[test]
    fn unsandboxed_is_sent_only_when_true() {
        let mut approval = Approval {
            id: "apr_1".into(),
            call_id: String::new(),
            tool: "shell".into(),
            summary: "Run: ls".into(),
            subject: "ls".into(),
            diff: None,
            grant_pattern: Some("ls *".into()),
            local_only: false,
            unsandboxed: false,
        };
        let old = json!({"id": "apr_1", "call_id": "", "tool": "shell", "summary": "Run: ls",
                         "subject": "ls", "grant_pattern": "ls *", "local_only": false});
        assert_eq!(serde_json::to_value(&approval).unwrap(), old);
        assert_eq!(serde_json::from_value::<Approval>(old).unwrap(), approval);
        approval.unsandboxed = true;
        approval.grant_pattern = None;
        assert_eq!(
            serde_json::to_value(&approval).unwrap(),
            json!({"id": "apr_1", "call_id": "", "tool": "shell", "summary": "Run: ls",
                   "subject": "ls", "local_only": false, "unsandboxed": true})
        );
    }
}

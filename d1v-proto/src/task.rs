use serde::{Deserialize, Serialize};

use crate::{Millis, SessionId, TurnId};

pub type TaskId = String;

/// Anything that keeps running: every one is started by the task supervisor and shows
/// up on the global background-tasks page.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TaskInfo {
    pub id: TaskId,
    pub kind: TaskKind,
    /// One line for people, written by whoever started the task.
    pub title: String,
    pub origin: Origin,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub state: TaskState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<i32>,
    /// TCP ports the task's process group is listening on.
    #[serde(default)]
    pub ports: Vec<u16>,
    /// Percent of one core, summed over the process group.
    #[serde(default)]
    pub cpu: f32,
    /// Resident memory in bytes, summed over the process group.
    #[serde(default)]
    pub rss: u64,
    pub wake: Wake,
    pub lifetime: Lifetime,
    pub created_at: Millis,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<Millis>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<Millis>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    Shell,
    DevServer,
    Subagent,
    Session,
    Monitor,
    Schedule,
    Build,
    Simulator,
    Mcp,
    Cloud,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Queued,
    Running,
    /// Alive but blocked on something outside it (an approval, a remote job).
    Waiting,
    Succeeded,
    Failed,
    Stopped,
    /// Recorded as running, but its process could not be found after a daemon restart.
    Lost,
}

impl TaskState {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Stopped | Self::Lost
        )
    }
}

/// Where a task came from. Rendered as the session tag and the agent tag.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Origin {
    pub session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    /// `["main"]`, or `["main", "explore#2"]` for a task started by a subagent.
    pub agent_path: Vec<String>,
}

/// Who is told when the task ends. The note is a `system` inbox message.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Wake {
    Origin,
    Session { session_id: SessionId },
    None,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Lifetime {
    /// Stopped when the turn that started it ends.
    Turn,
    /// Stopped when its session is archived or deleted.
    Session,
    /// Kept until the user stops it.
    Pinned,
}

/// What the supervisor needs to start a process task.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TaskSpec {
    pub kind: TaskKind,
    pub title: String,
    pub origin: Origin,
    pub command: String,
    pub cwd: String,
    /// Extra environment, on top of the daemon's own.
    #[serde(default)]
    pub env: Vec<(String, String)>,
    pub wake: Wake,
    pub lifetime: Lifetime,
    /// Also keep stdout and stderr apart (`stdout.log`, `stderr.log` next to the
    /// combined `output.log`), for callers that render them separately.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub split_stderr: bool,
}

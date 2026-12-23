//! Services that exist once per daemon and are shared by every session.

use std::{pin::Pin, sync::Arc};

use async_trait::async_trait;
use d1v_proto::{
    Approval, Decision, Event, Lifetime, Origin, ProviderCall, ProviderResult, SessionInfo,
    StreamDelta, TaskInfo, TaskKind, TaskSpec, TaskState, TasksTailResult, ToolDescriptor, Wake,
};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::{LlmClient, Result, Store, TaskFilter};

/// Everything a turn needs from the rest of the daemon.
#[derive(Clone)]
pub struct Services {
    pub store: Arc<dyn Store>,
    pub sink: Arc<dyn EventSink>,
    pub approver: Arc<dyn Approver>,
    pub tasks: Arc<dyn TaskSupervisor>,
    pub models: Arc<dyn ModelResolver>,
    pub external: Arc<dyn ExternalTools>,
    pub waker: Arc<dyn SessionWaker>,
}

/// Fan-out to connected clients. Never blocks: a slow client is dropped, not waited for.
pub trait EventSink: Send + Sync {
    fn event(&self, event: &Event);
    fn delta(&self, delta: &StreamDelta);
    fn session_changed(&self, session: &SessionInfo);
    fn task_changed(&self, task: &TaskInfo);
    /// The session's pending inbox changed: an item was added, taken, cancelled or
    /// promoted. Implementations that tell clients read the list themselves.
    fn inbox_changed(&self, _session_id: &str) {}
}

/// Asks the user. Implementations write the request and the answer to the session log,
/// and answer [`Decision::Unavailable`] when no client can be asked: failing closed.
#[async_trait]
pub trait Approver: Send + Sync {
    async fn request(
        &self,
        session_id: &str,
        turn_id: &str,
        agent_path: &[String],
        approval: Approval,
    ) -> Decision;

    /// Like [`Approver::request`], with what the user wrote when rejecting. Tools call
    /// this one; implementations that collect feedback override it.
    async fn request_with_feedback(
        &self,
        session_id: &str,
        turn_id: &str,
        agent_path: &[String],
        approval: Approval,
    ) -> ApprovalAnswer {
        ApprovalAnswer {
            decision: self
                .request(session_id, turn_id, agent_path, approval)
                .await,
            feedback: None,
        }
    }
}

/// A decision and, for a rejection, the user's feedback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalAnswer {
    pub decision: Decision,
    /// Non-empty text the user wrote with a rejection.
    pub feedback: Option<String>,
}

/// One output stream of a process task started with `split_stderr`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

impl OutputStream {
    /// The file name in the task directory.
    pub fn file_name(self) -> &'static str {
        match self {
            Self::Stdout => "stdout.log",
            Self::Stderr => "stderr.log",
        }
    }
}

/// A task with no process of its own (a subagent, a child session, a cloud job).
#[derive(Debug, Clone)]
pub struct VirtualTask {
    pub kind: TaskKind,
    pub title: String,
    pub origin: Origin,
    pub wake: Wake,
    pub lifetime: Lifetime,
}

/// A process the daemon talks to over its stdin and stdout (an MCP server).
pub struct PipedSpec {
    /// What people see and what is stored. `task.command` is a label: it is never run
    /// and must hold no secret; `task.env` is ignored.
    pub task: TaskSpec,
    /// Started with exactly these arguments; no shell reads them.
    pub program: String,
    pub args: Vec<String>,
    /// Added to a small base environment (`PATH`, `HOME` and the like), not to the
    /// daemon's own. Never stored.
    pub env: Vec<(String, String)>,
    /// Values replaced with `***` in what the process writes to stderr, which goes to
    /// the task's log.
    pub secrets: Vec<String>,
}

/// A running [`PipedSpec`]. Dropping `stdin` tells the process to finish.
pub struct PipedTask {
    pub info: TaskInfo,
    pub stdin: Pin<Box<dyn AsyncWrite + Send>>,
    pub stdout: Pin<Box<dyn AsyncRead + Send>>,
}

/// The only place in the daemon that starts long-running work. Tools never spawn a
/// process themselves.
#[async_trait]
pub trait TaskSupervisor: Send + Sync {
    /// Starts a process in its own process group, output going to a file.
    async fn spawn(&self, spec: TaskSpec) -> Result<TaskInfo>;
    /// Starts a process whose stdin and stdout belong to the caller. It cannot outlive
    /// the daemon: nobody could talk to it again.
    async fn spawn_piped(&self, spec: PipedSpec) -> Result<PipedTask> {
        Err(crate::CoreError::Unavailable(format!(
            "cannot start {} here",
            spec.task.title
        )))
    }
    /// Registers work that runs inside the daemon. The caller reports its end with
    /// [`TaskSupervisor::finish_virtual`]; `cancel` fires when someone stops the task.
    async fn register_virtual(
        &self,
        task: VirtualTask,
        cancel: crate::CancellationToken,
    ) -> Result<TaskInfo>;
    /// Ends a virtual task. The note is delivered after a "Background task … finished"
    /// line, or verbatim when it is a `<background-result …>` envelope.
    async fn finish_virtual(&self, task_id: &str, state: TaskState, note: &str) -> Result<()>;
    /// SIGTERM to the process group, SIGKILL after a grace period.
    async fn stop(&self, task_id: &str) -> Result<TaskInfo>;
    /// Stops every task of a session whose lifetime is not `Pinned`.
    async fn stop_session(&self, session_id: &str) -> Result<Vec<TaskInfo>>;
    /// Stops the tasks of a turn whose lifetime is `Turn`.
    async fn stop_turn(&self, session_id: &str, turn_id: &str) -> Result<Vec<TaskInfo>>;
    async fn restart(&self, task_id: &str) -> Result<TaskInfo>;
    async fn set_pinned(&self, task_id: &str, pinned: bool) -> Result<TaskInfo>;
    fn get(&self, task_id: &str) -> Result<TaskInfo>;
    fn list(&self, filter: &TaskFilter) -> Result<Vec<TaskInfo>>;
    fn tail(&self, task_id: &str, offset: Option<u64>, max_bytes: u32) -> Result<TasksTailResult>;
    /// Resolves when the task reaches a terminal state or the timeout passes; returns
    /// the task as it is then.
    async fn wait(&self, task_id: &str, timeout: std::time::Duration) -> Result<TaskInfo>;
    /// Moves a running task out of its turn: it is kept until its session ends
    /// (`Lifetime::Session`) and its end wakes the session that started it
    /// (`Wake::Origin`). Returns the task as it is now; one that already ended is
    /// returned unchanged.
    async fn to_background(&self, task_id: &str) -> Result<TaskInfo> {
        Err(crate::CoreError::Unavailable(format!(
            "cannot move {task_id} to the background"
        )))
    }
    /// The last `max_bytes` of one stream of a task started with `split_stderr`;
    /// `None` when the task keeps no such file.
    fn tail_stream(
        &self,
        _task_id: &str,
        _stream: OutputStream,
        _max_bytes: u32,
    ) -> Result<Option<TasksTailResult>> {
        Ok(None)
    }
}

/// Tells the session runner that a session has something in its inbox.
pub trait SessionWaker: Send + Sync {
    fn wake(&self, session_id: &str);
}

/// Where to send model requests for a session, resolved at every request so a changed
/// profile or key applies to the next step.
#[derive(Clone)]
pub struct ResolvedModel {
    pub client: Arc<dyn LlmClient>,
    pub model: String,
    /// Total context window in tokens.
    pub context_window: u32,
    pub max_output_tokens: u32,
    /// Label for clients: the profile name, or `PAI`.
    pub profile: String,
}

#[async_trait]
pub trait ModelResolver: Send + Sync {
    async fn resolve(&self, session: &SessionInfo) -> Result<ResolvedModel>;
}

/// Tools offered by connected clients (Chrome, simulator, desktop control). Calls go
/// back over the client's connection.
#[async_trait]
pub trait ExternalTools: Send + Sync {
    fn descriptors(&self) -> Vec<ToolDescriptor>;
    async fn call(&self, call: ProviderCall) -> Result<ProviderResult>;

    /// Whether a browser of the user's is connected. Only an implementation that can
    /// connect one says no; the model is then offered `connect_browser`.
    fn browser_connected(&self) -> bool {
        true
    }
}

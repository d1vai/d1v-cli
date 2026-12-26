//! In-crate fakes for the turn-loop tests. No network, no real model.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use d1v_core::{
    Approver, CancellationToken, ChatRequest, ChatResponse, CoreError, EventLog, EventSink,
    ExternalTools, FinishReason, GrantStore, Inbox, InboxItem, Journal, JournalEntry, Leases,
    LlmClient, LlmError, ModelResolver, NewSession, ResolvedModel, Result, Services, SessionPatch,
    SessionStore, SessionWaker, TaskFilter, TaskRecord, TaskStore, TaskSupervisor, Tool,
    ToolCallRequest, ToolContext, ToolOutput, VirtualTask, new_id, now_ms,
};
use d1v_proto::{
    Approval, Decision, Delivery, Engine, Event, EventBody, Grant, MessageSource, Millis,
    PermissionPreset, ProviderCall, ProviderResult, SessionId, SessionInfo, SessionState,
    StreamChannel, StreamDelta, TaskId, TaskInfo, TaskSpec, TaskState, TasksTailResult,
    ToolDescriptor, Usage,
};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;

// ---------------------------------------------------------------------------------------
// Store

#[derive(Default)]
struct MemInner {
    sessions: HashMap<String, SessionInfo>,
    events: HashMap<String, Vec<Event>>,
    inbox: Vec<InboxItem>,
}

#[derive(Default)]
pub struct MemStore {
    inner: Mutex<MemInner>,
}

impl SessionStore for MemStore {
    fn create_session(&self, new: NewSession) -> Result<SessionInfo> {
        let now = now_ms();
        let info = SessionInfo {
            id: new.id.unwrap_or_else(|| new_id("ses")),
            title: new.title,
            cwd: new.cwd,
            parent_id: new.parent_id,
            state: SessionState::Idle,
            preset: new.preset,
            engine: new.engine,
            provider: new.provider,
            model: new.model,
            effort: new.effort,
            worktree: new.worktree,
            color: 0,
            last_seq: 0,
            created_at: now,
            updated_at: now,
            emoji: new.emoji,
            title_source: new.title_source,
            project_root: new.project_root,
            branch: new.branch,
            forked_from: new.forked_from,
            side_of: new.side_of,
            report_to: new.report_to,
            seeded_through: new.seeded_through,
            bare: new.bare,
            plan: false,
        };
        self.inner
            .lock()
            .unwrap()
            .sessions
            .insert(info.id.clone(), info.clone());
        Ok(info)
    }

    fn session(&self, id: &str) -> Result<SessionInfo> {
        self.inner
            .lock()
            .unwrap()
            .sessions
            .get(id)
            .cloned()
            .ok_or_else(|| CoreError::NotFound(id.into()))
    }

    fn sessions(&self, _include_archived: bool) -> Result<Vec<SessionInfo>> {
        Ok(self
            .inner
            .lock()
            .unwrap()
            .sessions
            .values()
            .cloned()
            .collect())
    }

    fn update_session(&self, id: &str, patch: SessionPatch) -> Result<SessionInfo> {
        let mut inner = self.inner.lock().unwrap();
        let session = inner
            .sessions
            .get_mut(id)
            .ok_or_else(|| CoreError::NotFound(id.into()))?;
        if let Some(state) = patch.state {
            session.state = state;
        }
        if let Some(title) = patch.title {
            session.title = title;
        }
        if let Some(model) = patch.model {
            session.model = model;
        }
        if let Some(effort) = patch.effort {
            session.effort = effort;
        }
        if let Some(preset) = patch.preset {
            session.preset = preset;
        }
        if let Some(plan) = patch.plan {
            session.plan = plan;
        }
        session.updated_at = now_ms();
        Ok(session.clone())
    }

    fn child_sessions(&self, _id: &str) -> Result<Vec<SessionInfo>> {
        Ok(Vec::new())
    }
}

impl EventLog for MemStore {
    fn append_event(
        &self,
        session_id: &str,
        agent_path: &[String],
        body: EventBody,
    ) -> Result<Event> {
        let mut inner = self.inner.lock().unwrap();
        if !inner.sessions.contains_key(session_id) {
            return Err(CoreError::NotFound(session_id.into()));
        }
        let log = inner.events.entry(session_id.to_string()).or_default();
        let event = Event {
            session_id: session_id.to_string(),
            seq: log.len() as u64 + 1,
            at: now_ms(),
            agent_path: agent_path.to_vec(),
            body,
        };
        log.push(event.clone());
        let seq = event.seq;
        if let Some(session) = inner.sessions.get_mut(session_id) {
            session.last_seq = seq;
        }
        Ok(event)
    }

    fn events(&self, session_id: &str, after_seq: u64, limit: u32) -> Result<Vec<Event>> {
        let inner = self.inner.lock().unwrap();
        let events = inner.events.get(session_id).cloned().unwrap_or_default();
        let iter = events.into_iter().filter(|event| event.seq > after_seq);
        Ok(if limit == 0 {
            iter.collect()
        } else {
            iter.take(limit as usize).collect()
        })
    }
}

impl Inbox for MemStore {
    fn push_inbox_with(
        &self,
        session_id: &str,
        source: MessageSource,
        text: &str,
        delivery: Delivery,
        extras: d1v_core::MessageExtras,
    ) -> Result<InboxItem> {
        let item = InboxItem {
            route: None,
            id: new_id("inb"),
            session_id: session_id.to_string(),
            source,
            text: text.to_string(),
            delivery,
            created_at: now_ms(),
            attachments: extras.attachments,
            mentions: extras.mentions,
        };
        self.inner.lock().unwrap().inbox.push(item.clone());
        Ok(item)
    }

    fn take_inbox(&self, session_id: &str, steer_only: bool) -> Result<Vec<InboxItem>> {
        let mut inner = self.inner.lock().unwrap();
        let (taken, kept): (Vec<InboxItem>, Vec<InboxItem>) = std::mem::take(&mut inner.inbox)
            .into_iter()
            .partition(|item| {
                item.session_id == session_id && (!steer_only || item.delivery == Delivery::Steer)
            });
        inner.inbox = kept;
        Ok(taken)
    }

    fn sessions_with_inbox(&self) -> Result<Vec<SessionId>> {
        let inner = self.inner.lock().unwrap();
        let mut ids: Vec<SessionId> = inner
            .inbox
            .iter()
            .map(|item| item.session_id.clone())
            .collect();
        ids.dedup();
        Ok(ids)
    }
}

impl TaskStore for MemStore {
    fn put_task(&self, _record: &TaskRecord) -> Result<()> {
        Ok(())
    }
    fn task(&self, id: &str) -> Result<TaskRecord> {
        Err(CoreError::NotFound(id.into()))
    }
    fn tasks(&self, _filter: &TaskFilter) -> Result<Vec<TaskRecord>> {
        Ok(Vec::new())
    }
    fn prune_tasks(&self, _before: Millis) -> Result<Vec<TaskId>> {
        Ok(Vec::new())
    }
}

impl GrantStore for MemStore {
    fn add_grant(&self, _grant: &Grant) -> Result<()> {
        Ok(())
    }
    fn grants(&self) -> Result<Vec<Grant>> {
        Ok(Vec::new())
    }
    fn revoke_grant(&self, _id: &str) -> Result<()> {
        Ok(())
    }
}

impl Journal for MemStore {
    fn record_change(
        &self,
        _session_id: &str,
        _turn_id: &str,
        _path: &str,
        _before: Option<&[u8]>,
        _after: Option<&[u8]>,
    ) -> Result<()> {
        Ok(())
    }
    fn journal(&self, _session_id: &str, _turn_id: Option<&str>) -> Result<Vec<JournalEntry>> {
        Ok(Vec::new())
    }
    fn blob(&self, hash: &str) -> Result<Vec<u8>> {
        Err(CoreError::NotFound(hash.into()))
    }
    fn put_blob(&self, _bytes: &[u8]) -> Result<String> {
        Ok(String::new())
    }
}

impl Leases for MemStore {
    fn acquire_lease(&self, _path: &str, _session_id: &str) -> std::result::Result<(), SessionId> {
        Ok(())
    }
    fn release_leases(&self, _session_id: &str) -> Result<()> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------
// Sink, approver, waker, external tools

#[derive(Default)]
pub struct RecordingSink {
    pub events: Mutex<Vec<Event>>,
    pub deltas: Mutex<Vec<StreamDelta>>,
    pub sessions: Mutex<Vec<SessionInfo>>,
}

impl EventSink for RecordingSink {
    fn event(&self, event: &Event) {
        self.events.lock().unwrap().push(event.clone());
    }
    fn delta(&self, delta: &StreamDelta) {
        self.deltas.lock().unwrap().push(delta.clone());
    }
    fn session_changed(&self, session: &SessionInfo) {
        self.sessions.lock().unwrap().push(session.clone());
    }
    fn task_changed(&self, _task: &TaskInfo) {}
}

pub struct FixedApprover(pub Decision);

#[async_trait]
impl Approver for FixedApprover {
    async fn request(
        &self,
        _session: &str,
        _turn: &str,
        _path: &[String],
        _approval: Approval,
    ) -> Decision {
        self.0
    }
}

#[derive(Default)]
pub struct NoWaker;

impl SessionWaker for NoWaker {
    fn wake(&self, _session_id: &str) {}
}

#[derive(Default)]
pub struct FakeExternal {
    pub tools: Vec<ToolDescriptor>,
    pub calls: Mutex<Vec<ProviderCall>>,
    /// Base64 data and MIME type returned with every result, when set.
    pub image: Mutex<Option<(String, String)>>,
    /// Set for a daemon that could connect a browser and has none.
    pub no_browser: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl ExternalTools for FakeExternal {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        self.tools.clone()
    }
    fn browser_connected(&self) -> bool {
        !self.no_browser.load(std::sync::atomic::Ordering::SeqCst)
    }
    async fn call(&self, call: ProviderCall) -> Result<ProviderResult> {
        let output = format!("external {}", call.tool);
        self.calls.lock().unwrap().push(call);
        let image = self.image.lock().unwrap().clone();
        Ok(ProviderResult {
            ok: true,
            output,
            image: image.as_ref().map(|(data, _)| data.clone()),
            image_mime: image.map(|(_, mime)| mime),
        })
    }
}

// ---------------------------------------------------------------------------------------
// Tasks

#[derive(Default)]
pub struct FakeTasks {
    pub registered: Mutex<Vec<(TaskInfo, VirtualTask)>>,
    pub finished: Mutex<Vec<(String, TaskState, String)>>,
    pub stopped_turns: Mutex<Vec<(String, String)>>,
}

#[async_trait]
impl TaskSupervisor for FakeTasks {
    async fn spawn(&self, _spec: TaskSpec) -> Result<TaskInfo> {
        Err(CoreError::Unavailable("no processes in tests".into()))
    }

    async fn register_virtual(
        &self,
        task: VirtualTask,
        _cancel: CancellationToken,
    ) -> Result<TaskInfo> {
        let info = TaskInfo {
            id: new_id("task"),
            kind: task.kind,
            title: task.title.clone(),
            origin: task.origin.clone(),
            command: None,
            cwd: None,
            state: TaskState::Running,
            exit_code: None,
            pid: None,
            ports: Vec::new(),
            cpu: 0.0,
            rss: 0,
            wake: task.wake.clone(),
            lifetime: task.lifetime,
            created_at: now_ms(),
            started_at: Some(now_ms()),
            ended_at: None,
        };
        self.registered.lock().unwrap().push((info.clone(), task));
        Ok(info)
    }

    async fn finish_virtual(&self, task_id: &str, state: TaskState, note: &str) -> Result<()> {
        self.finished
            .lock()
            .unwrap()
            .push((task_id.to_string(), state, note.to_string()));
        Ok(())
    }

    async fn stop(&self, task_id: &str) -> Result<TaskInfo> {
        Err(CoreError::NotFound(task_id.into()))
    }
    async fn stop_session(&self, _session_id: &str) -> Result<Vec<TaskInfo>> {
        Ok(Vec::new())
    }
    async fn stop_turn(&self, session_id: &str, turn_id: &str) -> Result<Vec<TaskInfo>> {
        self.stopped_turns
            .lock()
            .unwrap()
            .push((session_id.to_string(), turn_id.to_string()));
        Ok(Vec::new())
    }
    async fn restart(&self, task_id: &str) -> Result<TaskInfo> {
        Err(CoreError::NotFound(task_id.into()))
    }
    async fn set_pinned(&self, task_id: &str, _pinned: bool) -> Result<TaskInfo> {
        Err(CoreError::NotFound(task_id.into()))
    }
    fn get(&self, task_id: &str) -> Result<TaskInfo> {
        Err(CoreError::NotFound(task_id.into()))
    }
    fn list(&self, _filter: &TaskFilter) -> Result<Vec<TaskInfo>> {
        Ok(Vec::new())
    }
    fn tail(
        &self,
        task_id: &str,
        _offset: Option<u64>,
        _max_bytes: u32,
    ) -> Result<TasksTailResult> {
        Err(CoreError::NotFound(task_id.into()))
    }
    async fn wait(&self, task_id: &str, _timeout: Duration) -> Result<TaskInfo> {
        Err(CoreError::NotFound(task_id.into()))
    }
}

// ---------------------------------------------------------------------------------------
// Scripted model

pub enum Reply {
    Ok {
        deltas: Vec<String>,
        response: ChatResponse,
    },
    Err(LlmError),
    /// Never answers; returns `Cancelled` when the token fires.
    Hang,
}

pub fn text(text: &str) -> Reply {
    Reply::Ok {
        deltas: vec![text.to_string()],
        response: ChatResponse {
            text: text.to_string(),
            reasoning: None,
            reasoning_meta: Default::default(),
            tool_calls: Vec::new(),
            finish: FinishReason::Stop,
            usage: Usage {
                input_tokens: 10,
                output_tokens: 5,
                cached_tokens: 0,
            },
        },
    }
}

pub fn calls(calls: &[(&str, &str, &str)]) -> Reply {
    Reply::Ok {
        deltas: Vec::new(),
        response: ChatResponse {
            text: String::new(),
            reasoning: None,
            reasoning_meta: Default::default(),
            tool_calls: calls
                .iter()
                .map(|(id, name, arguments)| ToolCallRequest {
                    id: id.to_string(),
                    name: name.to_string(),
                    arguments: arguments.to_string(),
                })
                .collect(),
            finish: FinishReason::ToolCalls,
            usage: Usage::default(),
        },
    }
}

pub fn with_finish(reply: Reply, finish: FinishReason) -> Reply {
    match reply {
        Reply::Ok {
            deltas,
            mut response,
        } => {
            response.finish = finish;
            Reply::Ok { deltas, response }
        }
        other => other,
    }
}

/// Answers from a queue and records every request. Requests whose system prompt says
/// they come from a subagent are answered from `child` instead.
#[derive(Default)]
pub struct ScriptedLlm {
    main: Mutex<VecDeque<Reply>>,
    child: Mutex<VecDeque<Reply>>,
    pub requests: Mutex<Vec<ChatRequest>>,
}

impl ScriptedLlm {
    pub fn new(main: Vec<Reply>) -> Arc<Self> {
        Arc::new(Self {
            main: Mutex::new(main.into()),
            ..Self::default()
        })
    }

    pub fn with_child(main: Vec<Reply>, child: Vec<Reply>) -> Arc<Self> {
        Arc::new(Self {
            main: Mutex::new(main.into()),
            child: Mutex::new(child.into()),
            ..Self::default()
        })
    }

    pub fn requests(&self) -> Vec<ChatRequest> {
        self.requests.lock().unwrap().clone()
    }
}

pub fn is_child_request(request: &ChatRequest) -> bool {
    matches!(request.messages.first(), Some(d1v_core::ChatMessage::System { text }) if text.starts_with("You are a subagent"))
}

#[async_trait]
impl LlmClient for ScriptedLlm {
    async fn chat(
        &self,
        request: ChatRequest,
        deltas: UnboundedSender<(StreamChannel, String)>,
        cancel: CancellationToken,
    ) -> std::result::Result<ChatResponse, LlmError> {
        let child = is_child_request(&request);
        self.requests.lock().unwrap().push(request);
        let reply = if child {
            self.child.lock().unwrap().pop_front()
        } else {
            self.main.lock().unwrap().pop_front()
        };
        match reply {
            None => Err(LlmError::Auth("script exhausted".into())),
            Some(Reply::Err(error)) => Err(error),
            Some(Reply::Hang) => {
                cancel.cancelled().await;
                Err(LlmError::Cancelled)
            }
            Some(Reply::Ok {
                deltas: parts,
                response,
            }) => {
                for part in parts {
                    let _ = deltas.send((StreamChannel::Text, part));
                }
                Ok(response)
            }
        }
    }
}

pub struct FakeModels {
    pub client: Arc<ScriptedLlm>,
    pub context_window: u32,
    pub max_output_tokens: u32,
}

#[async_trait]
impl ModelResolver for FakeModels {
    async fn resolve(&self, session: &SessionInfo) -> Result<ResolvedModel> {
        Ok(ResolvedModel {
            client: self.client.clone(),
            model: session.model.clone(),
            context_window: self.context_window,
            max_output_tokens: self.max_output_tokens,
            profile: "test".into(),
        })
    }
}

// ---------------------------------------------------------------------------------------
// Tools

/// Records `start:<name>` / `end:<name>` and returns its arguments.
pub struct ProbeTool {
    pub name: String,
    pub read_only: bool,
    pub log: Arc<Mutex<Vec<String>>>,
    pub delay: Duration,
    pub barrier: Option<Arc<tokio::sync::Barrier>>,
}

#[async_trait]
impl Tool for ProbeTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: self.name.clone(),
            description: format!("probe {}", self.name),
            parameters: json!({"type": "object"}),
            read_only: self.read_only,
        }
    }

    async fn call(&self, _ctx: &ToolContext, arguments: Value) -> ToolOutput {
        self.log
            .lock()
            .unwrap()
            .push(format!("start:{}", self.name));
        if let Some(barrier) = &self.barrier
            && tokio::time::timeout(Duration::from_secs(5), barrier.wait())
                .await
                .is_err()
        {
            self.log
                .lock()
                .unwrap()
                .push(format!("timeout:{}", self.name));
            return ToolOutput::error("barrier timeout");
        }
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        self.log.lock().unwrap().push(format!("end:{}", self.name));
        ToolOutput::ok(format!("{} {}", self.name, arguments))
    }
}

/// Waits until cancelled; signals when it started.
pub struct BlockTool {
    pub started: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl Tool for BlockTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "block".into(),
            description: "blocks".into(),
            parameters: json!({"type": "object"}),
            read_only: true,
        }
    }

    async fn call(&self, ctx: &ToolContext, _arguments: Value) -> ToolOutput {
        self.started.notify_one();
        ctx.cancel.cancelled().await;
        ToolOutput::error("cancelled")
    }
}

/// Pushes a steer and a queued message into its own session's inbox.
pub struct SteerTool;

#[async_trait]
impl Tool for SteerTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "steer".into(),
            description: "pushes messages".into(),
            parameters: json!({"type": "object"}),
            read_only: true,
        }
    }

    async fn call(&self, ctx: &ToolContext, _arguments: Value) -> ToolOutput {
        let store = &ctx.services.store;
        store
            .push_inbox(
                &ctx.session_id,
                MessageSource::User,
                "also do y",
                Delivery::Steer,
            )
            .unwrap();
        store
            .push_inbox(
                &ctx.session_id,
                MessageSource::User,
                "later",
                Delivery::Queue,
            )
            .unwrap();
        ToolOutput::ok("pushed")
    }
}

/// Returns a result whose detail carries a question.
pub struct QuestionTool;

#[async_trait]
impl Tool for QuestionTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "question".into(),
            description: "asks".into(),
            parameters: json!({"type": "object"}),
            read_only: true,
        }
    }

    async fn call(&self, _ctx: &ToolContext, _arguments: Value) -> ToolOutput {
        ToolOutput::ok("Waiting for the user.").with_detail(json!({"question": "Which one?"}))
    }
}

// ---------------------------------------------------------------------------------------
// Harness

pub struct Harness {
    pub store: Arc<MemStore>,
    pub sink: Arc<RecordingSink>,
    pub tasks: Arc<FakeTasks>,
    pub llm: Arc<ScriptedLlm>,
    pub external: Arc<FakeExternal>,
    pub session: SessionInfo,
    pub services: d1v_core::Services,
    _dir: tempfile::TempDir,
}

impl Harness {
    pub fn new(llm: Arc<ScriptedLlm>) -> Self {
        Self::with_window(llm, 200_000, 8_000, Vec::new())
    }

    pub fn with_window(
        llm: Arc<ScriptedLlm>,
        context_window: u32,
        max_output_tokens: u32,
        external: Vec<ToolDescriptor>,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(MemStore::default());
        let session = store
            .create_session(NewSession {
                title: "test".into(),
                cwd: dir.path().display().to_string(),
                parent_id: None,
                preset: PermissionPreset::Ask,
                engine: Engine::Native,
                provider: None,
                model: "test-model".into(),
                ..NewSession::default()
            })
            .unwrap();
        let sink = Arc::new(RecordingSink::default());
        let tasks = Arc::new(FakeTasks::default());
        let external = Arc::new(FakeExternal {
            tools: external,
            calls: Mutex::new(Vec::new()),
            image: Mutex::new(None),
            no_browser: Default::default(),
        });
        let services = Services {
            store: store.clone(),
            sink: sink.clone(),
            approver: Arc::new(FixedApprover(Decision::Unavailable)),
            tasks: tasks.clone(),
            models: Arc::new(FakeModels {
                client: llm.clone(),
                context_window,
                max_output_tokens,
            }),
            external: external.clone(),
            waker: Arc::new(NoWaker),
        };
        Self {
            store,
            sink,
            tasks,
            llm,
            external,
            session,
            services,
            _dir: dir,
        }
    }

    pub fn send(&self, text: &str) {
        self.store
            .push_inbox(&self.session.id, MessageSource::User, text, Delivery::Queue)
            .unwrap();
    }

    pub fn events(&self) -> Vec<Event> {
        self.store.events(&self.session.id, 0, 0).unwrap()
    }

    pub fn main_events(&self) -> Vec<Event> {
        self.events()
            .into_iter()
            .filter(|event| event.agent_path == ["main"])
            .collect()
    }
}

pub fn kind(event: &Event) -> &'static str {
    match &event.body {
        EventBody::Message { .. } => "message",
        EventBody::TurnStarted { .. } => "turn_started",
        EventBody::AssistantText { .. } => "assistant_text",
        EventBody::Reasoning { .. } => "reasoning",
        EventBody::ToolCall { .. } => "tool_call",
        EventBody::ToolStarted { .. } => "tool_started",
        EventBody::ToolResult { .. } => "tool_result",
        EventBody::ApprovalRequested { .. } => "approval_requested",
        EventBody::ApprovalResolved { .. } => "approval_resolved",
        EventBody::Todo { .. } => "todo",
        EventBody::Compacted { .. } => "compacted",
        EventBody::Rewound { .. } => "rewound",
        EventBody::FilesRestored { .. } => "files_restored",
        EventBody::TaskNote { .. } => "task_note",
        EventBody::TurnFinished { .. } => "turn_finished",
        EventBody::Error { .. } => "error",
    }
}

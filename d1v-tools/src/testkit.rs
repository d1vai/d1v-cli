//! Fakes of the daemon's services, for tool tests.

use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use d1v_core::{
    Approver, CancellationToken, CoreError, EventLog, EventSink, ExternalTools, GrantStore, Inbox,
    InboxItem, Journal, JournalEntry, Leases, ModelResolver, NewSession, OutputStream,
    ResolvedModel, Result, Services, SessionPatch, SessionStore, SessionWaker, TaskFilter,
    TaskRecord, TaskStore, TaskSupervisor, ToolContext, ToolOutput, ToolRegistry, VirtualTask,
    now_ms,
};
use d1v_proto::{
    Approval, Decision, Delivery, Event, EventBody, Grant, Lifetime, Millis, PermissionPreset,
    ProviderCall, ProviderResult, SessionId, SessionInfo, StreamDelta, TaskId, TaskInfo, TaskSpec,
    TaskState, TasksTailResult, ToolDescriptor, Wake,
};
use serde_json::Value;

use crate::{ToolsConfig, builtin_tools};

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    pub session: String,
    pub turn: String,
    pub path: String,
    pub before: Option<Vec<u8>>,
    pub after: Option<Vec<u8>>,
}

#[derive(Default)]
pub struct FakeStore {
    /// The session exists, in Full Access, and is planning.
    pub planning: std::sync::atomic::AtomicBool,
    pub events: Mutex<Vec<Event>>,
    pub grants: Mutex<Vec<Grant>>,
    pub changes: Mutex<Vec<Change>>,
    pub leases: Mutex<HashMap<String, String>>,
}

impl SessionStore for FakeStore {
    fn create_session(&self, _new: NewSession) -> Result<SessionInfo> {
        Err(CoreError::Other("not in fake".into()))
    }
    fn session(&self, id: &str) -> Result<SessionInfo> {
        if self.planning.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(serde_json::from_value(serde_json::json!({
                "id": id, "title": "", "cwd": "", "state": "running", "preset": "full_access",
                "engine": "native", "model": "", "plan": true, "color": 0, "last_seq": 0,
                "created_at": 0, "updated_at": 0,
            }))
            .unwrap());
        }
        Err(CoreError::NotFound(id.into()))
    }
    fn sessions(&self, _include_archived: bool) -> Result<Vec<SessionInfo>> {
        Ok(Vec::new())
    }
    fn update_session(&self, id: &str, _patch: SessionPatch) -> Result<SessionInfo> {
        Err(CoreError::NotFound(id.into()))
    }
    fn child_sessions(&self, _id: &str) -> Result<Vec<SessionInfo>> {
        Ok(Vec::new())
    }
}

impl EventLog for FakeStore {
    fn append_event(
        &self,
        session_id: &str,
        agent_path: &[String],
        body: EventBody,
    ) -> Result<Event> {
        let mut events = lock(&self.events);
        let event = Event {
            session_id: session_id.into(),
            seq: events.len() as u64 + 1,
            at: now_ms(),
            agent_path: agent_path.to_vec(),
            body,
        };
        events.push(event.clone());
        Ok(event)
    }
    fn events(&self, session_id: &str, after_seq: u64, _limit: u32) -> Result<Vec<Event>> {
        Ok(lock(&self.events)
            .iter()
            .filter(|event| event.session_id == session_id && event.seq > after_seq)
            .cloned()
            .collect())
    }
}

impl Inbox for FakeStore {
    fn push_inbox_with(
        &self,
        _session_id: &str,
        _source: d1v_proto::MessageSource,
        _text: &str,
        _delivery: Delivery,
        _extras: d1v_core::MessageExtras,
    ) -> Result<InboxItem> {
        Err(CoreError::Other("not in fake".into()))
    }
    fn take_inbox(&self, _session_id: &str, _steer_only: bool) -> Result<Vec<InboxItem>> {
        Ok(Vec::new())
    }
    fn sessions_with_inbox(&self) -> Result<Vec<SessionId>> {
        Ok(Vec::new())
    }
}

impl TaskStore for FakeStore {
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

impl GrantStore for FakeStore {
    fn add_grant(&self, grant: &Grant) -> Result<()> {
        lock(&self.grants).push(grant.clone());
        Ok(())
    }
    fn grants(&self) -> Result<Vec<Grant>> {
        Ok(lock(&self.grants).clone())
    }
    fn revoke_grant(&self, id: &str) -> Result<()> {
        lock(&self.grants).retain(|grant| grant.id != id);
        Ok(())
    }
}

impl Journal for FakeStore {
    fn record_change(
        &self,
        session_id: &str,
        turn_id: &str,
        path: &str,
        before: Option<&[u8]>,
        after: Option<&[u8]>,
    ) -> Result<()> {
        lock(&self.changes).push(Change {
            session: session_id.into(),
            turn: turn_id.into(),
            path: path.into(),
            before: before.map(<[u8]>::to_vec),
            after: after.map(<[u8]>::to_vec),
        });
        Ok(())
    }
    fn journal(&self, _session_id: &str, _turn_id: Option<&str>) -> Result<Vec<JournalEntry>> {
        Ok(Vec::new())
    }
    fn blob(&self, hash: &str) -> Result<Vec<u8>> {
        Err(CoreError::NotFound(hash.into()))
    }
    fn put_blob(&self, _bytes: &[u8]) -> Result<String> {
        Ok("hash".into())
    }
}

impl Leases for FakeStore {
    fn acquire_lease(&self, path: &str, session_id: &str) -> std::result::Result<(), SessionId> {
        let mut leases = lock(&self.leases);
        match leases.get(path) {
            Some(holder) if holder != session_id => Err(holder.clone()),
            _ => {
                leases.insert(path.into(), session_id.into());
                Ok(())
            }
        }
    }
    fn release_leases(&self, session_id: &str) -> Result<()> {
        lock(&self.leases).retain(|_, holder| holder != session_id);
        Ok(())
    }
}

/// Answers from a script (then `fallback`), recording every request.
pub struct FakeApprover {
    pub script: Mutex<VecDeque<Decision>>,
    pub fallback: Mutex<Decision>,
    pub requests: Mutex<Vec<Approval>>,
    /// Feedback given with the next rejection.
    pub feedback: Mutex<Option<String>>,
}

impl FakeApprover {
    fn new() -> Self {
        Self {
            script: Mutex::new(VecDeque::new()),
            fallback: Mutex::new(Decision::Unavailable),
            requests: Mutex::new(Vec::new()),
            feedback: Mutex::new(None),
        }
    }
}

#[async_trait]
impl Approver for FakeApprover {
    async fn request(
        &self,
        _session_id: &str,
        _turn_id: &str,
        _agent_path: &[String],
        approval: Approval,
    ) -> Decision {
        lock(&self.requests).push(approval);
        let next = lock(&self.script).pop_front();
        next.unwrap_or(*lock(&self.fallback))
    }

    async fn request_with_feedback(
        &self,
        session_id: &str,
        turn_id: &str,
        agent_path: &[String],
        approval: Approval,
    ) -> d1v_core::ApprovalAnswer {
        let decision = self
            .request(session_id, turn_id, agent_path, approval)
            .await;
        let feedback = if decision == Decision::Reject {
            lock(&self.feedback).take()
        } else {
            None
        };
        d1v_core::ApprovalAnswer { decision, feedback }
    }
}

#[derive(Default)]
pub struct FakeSink {
    pub events: Mutex<Vec<Event>>,
}

impl EventSink for FakeSink {
    fn event(&self, event: &Event) {
        lock(&self.events).push(event.clone());
    }
    fn delta(&self, _delta: &StreamDelta) {}
    fn session_changed(&self, _session: &SessionInfo) {}
    fn task_changed(&self, _task: &TaskInfo) {}
}

struct Proc {
    info: TaskInfo,
    child: Option<Child>,
    log: PathBuf,
}

/// Runs commands for real with `/bin/sh -c`, output merged into one log file.
pub struct FakeSupervisor {
    dir: PathBuf,
    procs: Mutex<HashMap<String, Proc>>,
    pub specs: Mutex<Vec<TaskSpec>>,
}

impl FakeSupervisor {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            procs: Mutex::new(HashMap::new()),
            specs: Mutex::new(Vec::new()),
        }
    }

    fn poll(&self, id: &str) -> Result<TaskInfo> {
        let mut procs = lock(&self.procs);
        let proc = procs
            .get_mut(id)
            .ok_or_else(|| CoreError::NotFound(id.into()))?;
        if let Some(child) = proc.child.as_mut()
            && let Ok(Some(status)) = child.try_wait()
        {
            proc.info.exit_code = status.code();
            proc.info.state = if status.success() {
                TaskState::Succeeded
            } else {
                TaskState::Failed
            };
            proc.info.ended_at = Some(now_ms());
            proc.child = None;
        }
        Ok(proc.info.clone())
    }
}

impl Drop for FakeSupervisor {
    fn drop(&mut self) {
        for proc in lock(&self.procs).values_mut() {
            if let Some(child) = proc.child.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

#[async_trait]
impl TaskSupervisor for FakeSupervisor {
    async fn spawn(&self, spec: TaskSpec) -> Result<TaskInfo> {
        lock(&self.specs).push(spec.clone());
        let id = d1v_core::new_id("task");
        let log = self.dir.join(format!("{id}.log"));
        let file = std::fs::File::create(&log)?;
        // With split streams stderr goes to its own file (`<id>.stderr`) and the log
        // holds stdout only.
        let stderr = if spec.split_stderr {
            std::fs::File::create(self.dir.join(format!("{id}.stderr")))?
        } else {
            file.try_clone()?
        };
        // Windows: the daemon's POSIX shell there, Git Bash (the tests need it).
        #[cfg(windows)]
        let child = Command::new(&d1v_core::Shell::system().program)
            .arg("-c")
            .arg(&spec.command)
            .current_dir(&spec.cwd)
            .envs(spec.env.iter().map(|(key, value)| (key, value)))
            .stdin(Stdio::null())
            .stdout(Stdio::from(file))
            .stderr(Stdio::from(stderr))
            .spawn()?;
        #[cfg(not(windows))]
        let child = Command::new("/bin/sh")
            .arg("-c")
            .arg(&spec.command)
            .current_dir(&spec.cwd)
            .envs(spec.env.iter().map(|(key, value)| (key, value)))
            .stdin(Stdio::null())
            .stdout(Stdio::from(file))
            .stderr(Stdio::from(stderr))
            .spawn()?;
        let info = TaskInfo {
            id: id.clone(),
            kind: spec.kind,
            title: spec.title,
            origin: spec.origin,
            command: Some(spec.command),
            cwd: Some(spec.cwd),
            state: TaskState::Running,
            exit_code: None,
            pid: Some(child.id() as i32),
            ports: Vec::new(),
            cpu: 0.0,
            rss: 0,
            wake: spec.wake,
            lifetime: spec.lifetime,
            created_at: now_ms(),
            started_at: Some(now_ms()),
            ended_at: None,
        };
        lock(&self.procs).insert(
            id,
            Proc {
                info: info.clone(),
                child: Some(child),
                log,
            },
        );
        Ok(info)
    }
    async fn register_virtual(
        &self,
        _task: VirtualTask,
        _cancel: CancellationToken,
    ) -> Result<TaskInfo> {
        Err(CoreError::Other("not in fake".into()))
    }
    async fn finish_virtual(&self, _task_id: &str, _state: TaskState, _note: &str) -> Result<()> {
        Ok(())
    }
    async fn stop(&self, task_id: &str) -> Result<TaskInfo> {
        let mut procs = lock(&self.procs);
        let proc = procs
            .get_mut(task_id)
            .ok_or_else(|| CoreError::NotFound(task_id.into()))?;
        if let Some(mut child) = proc.child.take() {
            let _ = child.kill();
            let _ = child.wait();
            proc.info.state = TaskState::Stopped;
            proc.info.ended_at = Some(now_ms());
        }
        Ok(proc.info.clone())
    }
    async fn stop_session(&self, _session_id: &str) -> Result<Vec<TaskInfo>> {
        Ok(Vec::new())
    }
    async fn stop_turn(&self, _session_id: &str, _turn_id: &str) -> Result<Vec<TaskInfo>> {
        Ok(Vec::new())
    }
    async fn restart(&self, task_id: &str) -> Result<TaskInfo> {
        Err(CoreError::NotFound(task_id.into()))
    }
    async fn set_pinned(&self, task_id: &str, _pinned: bool) -> Result<TaskInfo> {
        Err(CoreError::NotFound(task_id.into()))
    }
    fn get(&self, task_id: &str) -> Result<TaskInfo> {
        self.poll(task_id)
    }
    fn list(&self, _filter: &TaskFilter) -> Result<Vec<TaskInfo>> {
        Ok(lock(&self.procs)
            .values()
            .map(|proc| proc.info.clone())
            .collect())
    }
    fn tail(&self, task_id: &str, offset: Option<u64>, max_bytes: u32) -> Result<TasksTailResult> {
        let log = lock(&self.procs)
            .get(task_id)
            .map(|proc| proc.log.clone())
            .ok_or_else(|| CoreError::NotFound(task_id.into()))?;
        let bytes = std::fs::read(&log)?;
        let size = bytes.len();
        let start = match offset {
            Some(offset) => (offset as usize).min(size),
            None => size.saturating_sub(max_bytes as usize),
        };
        let end = (start + max_bytes as usize).min(size);
        Ok(TasksTailResult {
            text: String::from_utf8_lossy(&bytes[start..end]).into_owned(),
            next_offset: end as u64,
        })
    }
    async fn to_background(&self, task_id: &str) -> Result<TaskInfo> {
        let info = self.poll(task_id)?;
        if info.state.is_terminal() {
            return Ok(info);
        }
        let mut procs = lock(&self.procs);
        let proc = procs
            .get_mut(task_id)
            .ok_or_else(|| CoreError::NotFound(task_id.into()))?;
        proc.info.wake = Wake::Origin;
        proc.info.lifetime = Lifetime::Session;
        Ok(proc.info.clone())
    }
    fn tail_stream(
        &self,
        task_id: &str,
        stream: OutputStream,
        max_bytes: u32,
    ) -> Result<Option<TasksTailResult>> {
        let log = lock(&self.procs)
            .get(task_id)
            .map(|proc| proc.log.clone())
            .ok_or_else(|| CoreError::NotFound(task_id.into()))?;
        let path = match stream {
            OutputStream::Stdout => log.clone(),
            OutputStream::Stderr => log.with_extension("stderr"),
        };
        if !log.with_extension("stderr").exists() {
            return Ok(None);
        }
        let bytes = std::fs::read(&path)?;
        let start = bytes.len().saturating_sub(max_bytes as usize);
        Ok(Some(TasksTailResult {
            text: String::from_utf8_lossy(&bytes[start..]).into_owned(),
            next_offset: bytes.len() as u64,
        }))
    }
    async fn wait(&self, task_id: &str, timeout: Duration) -> Result<TaskInfo> {
        let started = Instant::now();
        loop {
            let info = self.poll(task_id)?;
            if info.state.is_terminal() || started.elapsed() >= timeout {
                return Ok(info);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

struct NoModels;

#[async_trait]
impl ModelResolver for NoModels {
    async fn resolve(&self, _session: &SessionInfo) -> Result<ResolvedModel> {
        Err(CoreError::Unavailable("no models in tests".into()))
    }
}

struct NoExternal;

#[async_trait]
impl ExternalTools for NoExternal {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        Vec::new()
    }
    async fn call(&self, _call: ProviderCall) -> Result<ProviderResult> {
        Err(CoreError::Unavailable("no providers in tests".into()))
    }
}

struct NoWaker;

impl SessionWaker for NoWaker {
    fn wake(&self, _session_id: &str) {}
}

/// A project directory, a fake home and trash, the fakes, and the tools.
pub struct Harness {
    /// Keeps the temporary directory alive.
    pub _root: tempfile::TempDir,
    pub cwd: PathBuf,
    pub home: PathBuf,
    pub trash: PathBuf,
    pub store: Arc<FakeStore>,
    pub approver: Arc<FakeApprover>,
    pub sink: Arc<FakeSink>,
    pub tasks: Arc<FakeSupervisor>,
    pub tools: ToolRegistry,
    pub session: String,
    pub preset: PermissionPreset,
    pub may_write: bool,
    pub cancel: CancellationToken,
}

impl Harness {
    pub fn new(preset: PermissionPreset) -> Self {
        Self::with_config(preset, |_| {})
    }

    pub fn with_config(preset: PermissionPreset, adjust: impl FnOnce(&mut ToolsConfig)) -> Self {
        let root = tempfile::tempdir().unwrap();
        let base = d1v_core::paths::simplify_verbatim(std::fs::canonicalize(root.path()).unwrap());
        let home = base.join("home");
        let cwd = home.join("project");
        let trash = base.join("trash");
        let logs = base.join("logs");
        for dir in [&cwd, &logs] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let mut config = ToolsConfig {
            sandbox: false,
            home: home.clone(),
            trash_dir: Some(trash.clone()),
            task_root: None,
            extra_writable: Vec::new(),
        };
        adjust(&mut config);
        Self {
            _root: root,
            cwd,
            home,
            trash,
            store: Arc::new(FakeStore::default()),
            approver: Arc::new(FakeApprover::new()),
            sink: Arc::new(FakeSink::default()),
            tasks: Arc::new(FakeSupervisor::new(logs)),
            tools: builtin_tools(config),
            session: "ses_test".into(),
            preset,
            may_write: true,
            cancel: CancellationToken::new(),
        }
    }

    pub fn ctx(&self) -> ToolContext {
        ToolContext {
            session_id: self.session.clone(),
            turn_id: "turn_test".into(),
            agent_path: vec!["main".into()],
            cwd: self.cwd.clone(),
            preset: self.preset,
            may_write: self.may_write,
            cancel: self.cancel.clone(),
            services: Services {
                store: self.store.clone(),
                sink: self.sink.clone(),
                approver: self.approver.clone(),
                tasks: self.tasks.clone(),
                models: Arc::new(NoModels),
                external: Arc::new(NoExternal),
                waker: Arc::new(NoWaker),
            },
        }
    }

    pub async fn call(&self, tool: &str, arguments: Value) -> ToolOutput {
        let tool = self.tools.get(tool).expect("tool registered");
        tool.call(&self.ctx(), arguments).await
    }

    /// Answers the next approvals with `decisions`, then `fallback`.
    pub fn answer(&self, decisions: &[Decision], fallback: Decision) {
        lock(&self.approver.script).extend(decisions.iter().copied());
        *lock(&self.approver.fallback) = fallback;
    }

    pub fn approvals(&self) -> Vec<Approval> {
        lock(&self.approver.requests).clone()
    }

    pub fn changes(&self) -> Vec<Change> {
        lock(&self.store.changes).clone()
    }

    pub fn path(&self, relative: &str) -> PathBuf {
        // Windows: the tools report `\`-separated paths.
        #[cfg(windows)]
        let relative = relative.replace('/', "\\");
        self.cwd.join(relative)
    }

    pub fn write(&self, relative: &str, content: impl AsRef<[u8]>) -> PathBuf {
        let path = self.path(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, content).unwrap();
        path
    }

    pub fn read(&self, relative: &str) -> String {
        std::fs::read_to_string(self.path(relative)).unwrap()
    }

    pub fn exists(&self, relative: &str) -> bool {
        Path::new(&self.path(relative)).exists()
    }

    pub fn specs(&self) -> Vec<TaskSpec> {
        lock(&self.tasks.specs).clone()
    }
}

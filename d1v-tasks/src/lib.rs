//! The task supervisor of the d1v local daemon. See docs/local-daemon/ARCHITECTURE.md.
//!
//! Every long-running thing in the daemon is started here and tagged with its
//! [`Origin`](d1v_proto::Origin): shell commands and dev servers run as process tasks,
//! subagents and child sessions are registered as virtual tasks. Process tasks write
//! straight to `<task_dir>/output.log` and record their exit status in
//! `<task_dir>/exit`, so they keep running, and can be found again, across a daemon
//! restart.

mod output;
mod piped;
mod sample;
mod sys;
#[cfg(windows)]
mod windows_launch;

#[cfg(test)]
mod tests;

#[cfg(not(windows))]
use std::process::Stdio;
use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use d1v_core::{
    CancellationToken, CoreError, EventLog, EventSink, Inbox, OutputStream, Paths, PipedSpec,
    PipedTask, Result, SessionWaker, Store, TaskFilter, TaskRecord, TaskStore, TaskSupervisor,
    VirtualTask, new_id, now_ms,
};
use d1v_proto::{
    Delivery, EventBody, Lifetime, MessageSource, TaskId, TaskInfo, TaskKind, TaskSpec, TaskState,
    TasksTailResult, Wake,
};
#[cfg(not(windows))]
use tokio::process::Command;
use tokio::{sync::watch, task::JoinHandle, time::Instant};

pub use output::{DEFAULT_TAIL_BYTES, MAX_TAIL_BYTES};
pub use sample::{GroupUsage, Sampler, system_sampler};
/// False on Windows, where each task's job object closes with the daemon.
pub use sys::TASKS_OUTLIVE_DAEMON;

#[cfg_attr(windows, allow(dead_code))]
/// Runs the user's shell (`"$@"`), then records its exit status next to the output.
/// Arguments: `$1` the task directory, then the shell, its flags and the command.
const WRAPPER: &str = r#"dir=$1
shift
"$@"
code=$?
printf '%s\n' "$code" > "$dir/exit.tmp" && mv -f "$dir/exit.tmp" "$dir/exit"
exit "$code""#;

#[cfg_attr(windows, allow(dead_code))]
/// Like [`WRAPPER`], and also keeps stdout and stderr apart: each goes through a `tee`
/// into its own file and into `output.log` (fd 3), so clients still see one combined
/// log. The command's status is passed out through `$dir/status`, since a pipeline
/// reports the status of its last member.
const SPLIT_WRAPPER: &str = r#"dir=$1
shift
exec 3>&1
{ { "$@" 3>&- 4>&-; printf '%s\n' "$?" > "$dir/status"; } 2>&1 1>&4 4>&- | tee -a "$dir/stderr.log" >&3; } 4>&1 | tee -a "$dir/stdout.log" >&3
code=$(cat "$dir/status" 2>/dev/null)
[ -n "$code" ] || code=1
printf '%s\n' "$code" > "$dir/exit.tmp" && mv -f "$dir/exit.tmp" "$dir/exit"
exit "$code""#;

/// How many output lines, and bytes, a task-finished note carries.
const NOTE_LINES: usize = 20;
const NOTE_BYTES: usize = 2000;

/// How long `stop` waits for the process to be reaped after SIGKILL.
const KILL_WAIT: Duration = Duration::from_secs(5);

/// Knobs of the supervisor. [`SupervisorConfig::default`] is what the daemon uses.
#[derive(Debug, Clone)]
pub struct SupervisorConfig {
    /// Time between SIGTERM and SIGKILL when stopping a task.
    pub stop_grace: Duration,
    /// Time between resource samples; `None` turns the sampler off.
    pub sample_interval: Option<Duration>,
    /// How often a reclaimed task (one we are not the parent of) is checked.
    pub reclaim_poll: Duration,
    /// The shell that runs a task's command, and the flags before the command. On
    /// Windows the kind of shell is told from the program's name (`pwsh`,
    /// `powershell`, `cmd`, else POSIX); see `d1v_core::shell`.
    pub shell: PathBuf,
    pub shell_args: Vec<String>,
}

impl Default for SupervisorConfig {
    #[cfg(windows)]
    fn default() -> Self {
        let shell = d1v_core::Shell::system();
        Self {
            stop_grace: Duration::from_secs(5),
            sample_interval: Some(Duration::from_secs(2)),
            reclaim_poll: Duration::from_millis(500),
            shell: shell.program.clone(),
            shell_args: shell.args.clone(),
        }
    }

    #[cfg(not(windows))]
    fn default() -> Self {
        let (shell, shell_args) = if cfg!(target_os = "macos") && Path::new("/bin/zsh").exists() {
            ("/bin/zsh", "-lc")
        } else {
            ("/bin/sh", "-c")
        };
        Self {
            stop_grace: Duration::from_secs(5),
            sample_interval: Some(Duration::from_secs(2)),
            reclaim_poll: Duration::from_millis(500),
            shell: PathBuf::from(shell),
            shell_args: vec![shell_args.to_string()],
        }
    }
}

/// A task that is not yet terminal, as the supervisor tracks it in memory.
struct Entry {
    record: TaskRecord,
    /// Turns true once the task is terminal.
    done: watch::Sender<bool>,
    /// Set by `stop`, so an exit afterwards reads as `Stopped`.
    stop_requested: bool,
    /// Present for virtual tasks.
    cancel: Option<CancellationToken>,
}

/// How a task ended.
enum End {
    /// The wrapper exited, or left an `exit` file, with this status.
    Exited(i32),
    /// Killed by a signal, or gone without an `exit` file.
    Killed,
    /// Could not be found after a daemon restart.
    Lost,
    /// A virtual task finished with this state and note.
    Virtual(TaskState, String),
}

pub struct Supervisor {
    me: Weak<Supervisor>,
    paths: Paths,
    config: SupervisorConfig,
    store: Arc<dyn TaskStore + Send + Sync>,
    inbox: Arc<dyn Inbox + Send + Sync>,
    events: Arc<dyn EventLog + Send + Sync>,
    sink: Arc<dyn EventSink>,
    waker: Arc<dyn SessionWaker>,
    live: Mutex<HashMap<TaskId, Entry>>,
    /// Shared with the blocking thread that takes each sample.
    sampler: Arc<Mutex<Box<dyn Sampler>>>,
    background: Mutex<Vec<JoinHandle<()>>>,
    closed: AtomicBool,
}

impl Supervisor {
    pub fn new(
        paths: Paths,
        store: Arc<dyn TaskStore + Send + Sync>,
        inbox: Arc<dyn Inbox + Send + Sync>,
        sink: Arc<dyn EventSink>,
        waker: Arc<dyn SessionWaker>,
        events: Arc<dyn EventLog + Send + Sync>,
    ) -> Arc<Self> {
        Self::with_config(
            paths,
            store,
            inbox,
            sink,
            waker,
            events,
            SupervisorConfig::default(),
        )
    }

    /// Same as [`Supervisor::new`], from one [`Store`] that provides all three roles.
    pub fn from_store(
        paths: Paths,
        store: Arc<dyn Store>,
        sink: Arc<dyn EventSink>,
        waker: Arc<dyn SessionWaker>,
        config: SupervisorConfig,
    ) -> Arc<Self> {
        let tasks: Arc<dyn TaskStore + Send + Sync> = store.clone();
        let inbox: Arc<dyn Inbox + Send + Sync> = store.clone();
        let events: Arc<dyn EventLog + Send + Sync> = store;
        Self::with_config(paths, tasks, inbox, sink, waker, events, config)
    }

    pub fn with_config(
        paths: Paths,
        store: Arc<dyn TaskStore + Send + Sync>,
        inbox: Arc<dyn Inbox + Send + Sync>,
        sink: Arc<dyn EventSink>,
        waker: Arc<dyn SessionWaker>,
        events: Arc<dyn EventLog + Send + Sync>,
        config: SupervisorConfig,
    ) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            paths,
            config,
            store,
            inbox,
            events,
            sink,
            waker,
            live: Mutex::new(HashMap::new()),
            sampler: Arc::new(Mutex::new(system_sampler())),
            background: Mutex::new(Vec::new()),
            closed: AtomicBool::new(false),
        })
    }

    /// Takes over the tasks a previous daemon left running and starts the sampler.
    pub async fn start(self: &Arc<Self>) -> Result<()> {
        self.reclaim().await?;
        if let Some(interval) = self.config.sample_interval {
            let weak = self.me.clone();
            self.track(tokio::spawn(async move {
                let mut ticker = tokio::time::interval(interval);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    ticker.tick().await;
                    let Some(this) = weak.upgrade() else {
                        return;
                    };
                    this.sample_once().await;
                }
            }));
        }
        Ok(())
    }

    /// Refuses new work and stops watching. With `stop_tasks`, every running task is
    /// stopped first; without it, processes keep running and the next daemon reclaims
    /// them. MCP servers always stop: their pipes end with this daemon.
    pub async fn shutdown(&self, stop_tasks: bool) {
        self.closed.store(true, Ordering::SeqCst);
        let ids: Vec<TaskId> = self
            .lock()
            .values()
            .filter(|entry| stop_tasks || entry.record.info.kind == TaskKind::Mcp)
            .map(|entry| entry.record.info.id.clone())
            .collect();
        self.stop_all(ids).await;
        for handle in self
            .background
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
        {
            handle.abort();
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<TaskId, Entry>> {
        self.live
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn start_token(&self, pid: i32) -> Option<String> {
        self.sampler
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .start_token(pid)
    }

    fn track(&self, handle: JoinHandle<()>) {
        let mut background = self.background.lock().unwrap_or_else(|e| e.into_inner());
        background.retain(|handle| !handle.is_finished());
        background.push(handle);
    }

    fn ensure_open(&self) -> Result<()> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(CoreError::Unavailable(
                "task supervisor is shut down".into(),
            ));
        }
        Ok(())
    }

    /// Persists and announces a record. Called with the `live` lock held, so a
    /// sampler write can never overwrite a newer state.
    fn publish(&self, record: &TaskRecord) -> Result<()> {
        self.store.put_task(record)?;
        self.sink.task_changed(&record.info);
        Ok(())
    }

    /// Starts tracking a stored, non-terminal task. Process tasks get a poll watcher,
    /// since this daemon is not their parent.
    fn adopt(&self, record: TaskRecord) {
        let id = record.info.id.clone();
        let pid = record.info.pid;
        let pgid = record.pgid.or(pid);
        let is_process = record.info.command.is_some();
        {
            let mut live = self.lock();
            if live.contains_key(&id) {
                return;
            }
            live.insert(
                id.clone(),
                Entry {
                    record,
                    done: watch::channel(false).0,
                    stop_requested: false,
                    cancel: (!is_process).then(CancellationToken::new),
                },
            );
        }
        if let (true, Some(pid), Some(pgid)) = (is_process, pid, pgid) {
            self.watch_by_polling(id, pid, pgid);
        }
    }

    /// Watches a task we are not the parent of: it ends once its leader `pid` has
    /// exited and no process is left in its group.
    fn watch_by_polling(&self, id: TaskId, pid: i32, pgid: i32) {
        let weak = self.me.clone();
        let poll = self.config.reclaim_poll;
        let dir = self.paths.task_dir(&id);
        self.track(tokio::spawn(async move {
            // Once the leader is gone its pid may be reused, so stop looking at it.
            let mut leader_gone = false;
            loop {
                tokio::time::sleep(poll).await;
                leader_gone = leader_gone || !sys::pid_alive(pid);
                if !leader_gone || sys::group_alive(pgid) {
                    continue;
                }
                let Some(this) = weak.upgrade() else {
                    return;
                };
                let end = output::read_exit(&dir).map_or(End::Killed, End::Exited);
                this.finish(&id, end);
                return;
            }
        }));
    }

    async fn reclaim(&self) -> Result<()> {
        let filter = TaskFilter {
            include_finished: true,
            ..TaskFilter::default()
        };
        let stale: Vec<TaskRecord> = self
            .store
            .tasks(&filter)?
            .into_iter()
            .filter(|record| !record.info.state.is_terminal())
            .collect();
        for record in stale {
            let id = record.info.id.clone();
            if self.lock().contains_key(&id) {
                continue;
            }
            let Some(pid) = record.info.pid.filter(|_| record.info.command.is_some()) else {
                // A virtual task's work died with the previous daemon.
                self.adopt(record);
                self.finish(&id, End::Lost);
                continue;
            };
            let current = self.start_token(pid);
            if sample::same_process_alive(pid, record.start_token.as_deref(), current).await {
                let orphan = record.info.kind == TaskKind::Mcp;
                self.adopt(record);
                // Its pipes went with the previous daemon: nobody can talk to it.
                if orphan && let Some(this) = self.me.upgrade() {
                    self.track(tokio::spawn(async move {
                        let _ = this.stop_one(&id).await;
                    }));
                }
                continue;
            }
            let exit = output::read_exit(&self.paths.task_dir(&id));
            // The leader ran to its end but left processes running in its group: keep
            // watching them. (Its pid is free, so a live pid would be someone else.)
            if exit.is_some() && !sys::pid_alive(pid) && record.pgid.is_some_and(sys::group_alive) {
                self.adopt(record);
                continue;
            }
            let end = exit.map_or(End::Lost, End::Exited);
            // Track without a watcher: the process is already gone.
            self.insert_untracked(record);
            self.finish(&id, end);
        }
        Ok(())
    }

    fn insert_untracked(&self, record: TaskRecord) {
        self.lock().insert(
            record.info.id.clone(),
            Entry {
                record,
                done: watch::channel(false).0,
                stop_requested: false,
                cancel: None,
            },
        );
    }

    async fn spawn_process(&self, spec: TaskSpec) -> Result<TaskInfo> {
        self.ensure_open()?;
        if spec.command.trim().is_empty() {
            return Err(CoreError::Invalid("empty command".into()));
        }
        if !Path::new(&spec.cwd).is_dir() {
            return Err(CoreError::Invalid(format!(
                "working directory does not exist: {}",
                spec.cwd
            )));
        }
        let id = new_id("task");
        let dir = self.paths.task_dir(&id);
        tokio::fs::create_dir_all(&dir).await?;
        tokio::fs::write(dir.join("command.sh"), format!("{}\n", spec.command)).await?;
        let output_path = dir.join("output.log");
        #[cfg(not(windows))]
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&output_path)?;
        // Windows: an append-only handle lacks FILE_WRITE_DATA, and the MSYS runtime
        // (Git Bash) cannot write to one. The file is new and only the task writes it.
        #[cfg(windows)]
        let log = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&output_path)?;
        #[cfg(not(windows))]
        let (child, pid) = {
            let log_err = log.try_clone()?;

            let mut command = Command::new("/bin/sh");
            command
                .arg("-c")
                .arg(if spec.split_stderr {
                    SPLIT_WRAPPER
                } else {
                    WRAPPER
                })
                .arg("d1v-task")
                .arg(&dir)
                .arg(&self.config.shell)
                .args(&self.config.shell_args)
                .arg(&spec.command)
                .current_dir(&spec.cwd)
                .envs(spec.env.iter().map(|(key, value)| (key, value)))
                .env("D1V_TASK_ID", &id)
                .stdin(Stdio::null())
                .stdout(Stdio::from(log))
                .stderr(Stdio::from(log_err))
                .process_group(0)
                .kill_on_drop(false);
            let child = command.spawn()?;
            let pid = child
                .id()
                .ok_or_else(|| CoreError::Other("task exited before it was tracked".into()))?
                as i32;
            (child, pid)
        };
        #[cfg(windows)]
        let windows_launch::Launched {
            child,
            pid,
            copiers,
        } = windows_launch::launch(&self.config, &dir, &spec, &id, log)?;
        #[cfg(not(windows))]
        let copiers = Vec::new();
        self.track_process(id, dir, spec, output_path, child, pid, copiers)
            .await
    }

    /// Records a process just started, and watches it until its whole group is gone.
    /// `copiers` copy its pipes and are waited for before the task ends.
    #[allow(clippy::too_many_arguments)]
    async fn track_process(
        &self,
        id: TaskId,
        dir: PathBuf,
        spec: TaskSpec,
        output_path: PathBuf,
        mut child: tokio::process::Child,
        pid: i32,
        copiers: Vec<JoinHandle<()>>,
    ) -> Result<TaskInfo> {
        #[cfg(not(windows))]
        let _ = &dir;
        let start_token = self.start_token(pid);

        let now = now_ms();
        let record = TaskRecord {
            info: TaskInfo {
                id: id.clone(),
                kind: spec.kind,
                title: spec.title,
                origin: spec.origin,
                command: Some(spec.command),
                cwd: Some(spec.cwd),
                state: TaskState::Running,
                exit_code: None,
                pid: Some(pid),
                ports: Vec::new(),
                cpu: 0.0,
                rss: 0,
                wake: spec.wake,
                lifetime: spec.lifetime,
                created_at: now,
                started_at: Some(now),
                ended_at: None,
            },
            pgid: Some(pid),
            start_token,
            output_path: Some(output_path.to_string_lossy().into_owned()),
            env: spec.env,
        };
        let info = record.info.clone();
        {
            let mut live = self.lock();
            if let Err(error) = self.publish(&record) {
                drop(live);
                sys::kill_group(pid, sys::Signal::Kill);
                let _ = child.wait().await;
                return Err(error);
            }
            live.insert(
                id.clone(),
                Entry {
                    record,
                    done: watch::channel(false).0,
                    stop_requested: false,
                    cancel: None,
                },
            );
        }

        let weak = self.me.clone();
        let max_poll = self.config.reclaim_poll;
        #[cfg(windows)]
        let task_dir = dir.clone();
        self.track(tokio::spawn(async move {
            let status = child.wait().await;
            #[cfg(windows)]
            windows_launch::write_exit(
                &task_dir,
                status.as_ref().ok().and_then(|status| status.code()),
            );
            let end = match status.ok().and_then(|status| status.code()) {
                Some(code) => End::Exited(code),
                None => End::Killed,
            };
            // Processes the leader started in the background (`cmd &`) are still in
            // its group: the task runs until they are gone too, and records the
            // leader's status. A plain command has none, so this returns at once.
            let mut poll = Duration::from_millis(10);
            while sys::group_alive(pid) {
                if weak.strong_count() == 0 {
                    return;
                }
                tokio::time::sleep(poll).await;
                poll = (poll * 2).min(max_poll);
            }
            // The pipes of a split task close once its processes are gone.
            for copier in copiers {
                let _ = tokio::time::timeout(Duration::from_secs(2), copier).await;
            }
            let Some(this) = weak.upgrade() else {
                return;
            };
            this.finish(&id, end);
        }));
        Ok(info)
    }

    /// Moves a tracked task to its terminal state, persists it, wakes whoever should
    /// hear about it, and stops tracking it. Does nothing if it already ended.
    fn finish(&self, id: &str, end: End) -> Option<TaskInfo> {
        let (ended, note) = {
            let mut live = self.lock();
            let entry = live.get_mut(id)?;
            if entry.record.info.state.is_terminal() {
                return None;
            }
            let stopped = entry.stop_requested;
            let info = &mut entry.record.info;
            let (state, exit_code, note) = match end {
                End::Exited(code) if stopped => (TaskState::Stopped, Some(code), None),
                End::Exited(0) => (TaskState::Succeeded, Some(0), None),
                End::Exited(code) => (TaskState::Failed, Some(code), None),
                End::Killed if stopped => (TaskState::Stopped, None, None),
                End::Killed => (TaskState::Failed, None, None),
                End::Lost => (TaskState::Lost, None, None),
                End::Virtual(state, note) => (state, None, Some(note)),
            };
            info.state = state;
            info.exit_code = exit_code;
            info.ended_at = Some(now_ms());
            info.ports.clear();
            info.cpu = 0.0;
            info.rss = 0;
            // A failed write leaves the old row; the next daemon reclaims it from the
            // exit file, so the outcome is not lost.
            let _ = self.publish(&entry.record);
            let entry = live.remove(id)?;
            // Windows: release the job object; it holds nothing alive any more.
            #[cfg(windows)]
            if let Some(pgid) = entry.record.pgid {
                sys::forget_group(pgid);
            }
            (entry, note)
        };
        // Waiters resume only once the note is out, so they observe it.
        self.announce(&ended.record, note);
        ended.done.send_replace(true);
        Some(ended.record.info)
    }

    /// Appends the task note to the origin session and, for a task that ran to its
    /// end, queues it as a `System` message for the session to wake on.
    fn announce(&self, record: &TaskRecord, note: Option<String>) {
        let info = &record.info;
        // An MCP server is plumbing: its end is reported by the calls it breaks.
        if info.kind == TaskKind::Mcp {
            return;
        }
        let body = match note {
            Some(note) => note,
            None => match (&record.output_path, info.state) {
                (_, TaskState::Lost) => {
                    "Its process could not be found after a daemon restart.".to_string()
                }
                (Some(path), _) => {
                    let tail = output::note_tail(Path::new(path), NOTE_LINES, NOTE_BYTES);
                    if tail.trim().is_empty() {
                        "(no output)".to_string()
                    } else {
                        format!("Last output:\n{tail}")
                    }
                }
                (None, _) => String::new(),
            },
        };
        // A virtual task may hand over the whole notice, already in the model's shape.
        let text = if body.starts_with("<background-result") {
            body
        } else {
            note_text(info, &body)
        };

        let target = match &info.wake {
            Wake::Origin => Some(info.origin.session_id.clone()),
            Wake::Session { session_id } => Some(session_id.clone()),
            Wake::None => None,
        };
        // A task someone stopped, or one lost in a restart, is recorded but does not
        // start a turn: stopping turn tasks at the end of a turn must not wake it.
        let wakes = matches!(info.state, TaskState::Succeeded | TaskState::Failed);
        let target = target.filter(|_| wakes);
        if let Some(session) = &target {
            let _ = self
                .inbox
                .push_inbox(session, MessageSource::System, &text, Delivery::Queue);
        }
        if let Ok(event) = self.events.append_event(
            &info.origin.session_id,
            &info.origin.agent_path,
            EventBody::TaskNote {
                task_id: info.id.clone(),
                text,
            },
        ) {
            self.sink.event(&event);
        }
        if let Some(session) = &target {
            self.sink.inbox_changed(session);
            self.waker.wake(session);
        }
    }

    async fn stop_one(&self, id: &str) -> Result<TaskInfo> {
        let tracked = {
            let mut live = self.lock();
            live.get_mut(id).map(|entry| {
                entry.stop_requested = true;
                (
                    entry.record.pgid.or(entry.record.info.pid),
                    entry.done.subscribe(),
                    entry.cancel.clone(),
                )
            })
        };
        let (pgid, done, cancel) = match tracked {
            Some(tracked) => tracked,
            None => {
                let record = self.store.task(id)?;
                if record.info.state.is_terminal() {
                    return Ok(record.info);
                }
                // Not tracked yet (`start` has not run): take it over, then stop it.
                self.adopt(record);
                return Box::pin(self.stop_one(id)).await;
            }
        };

        if let Some(cancel) = cancel {
            cancel.cancel();
            self.finish(id, End::Virtual(TaskState::Stopped, "Stopped.".into()));
            return self.get(id);
        }
        let Some(pgid) = pgid else {
            self.finish(id, End::Killed);
            return self.get(id);
        };

        sys::kill_group(pgid, sys::Signal::Term);
        let deadline = Instant::now() + self.config.stop_grace;
        let _ = tokio::time::timeout_at(deadline, wait_done(done.clone())).await;
        // The leader may be gone while other members of its group are still exiting.
        while sys::group_alive(pgid) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if sys::group_alive(pgid) {
            sys::kill_group(pgid, sys::Signal::Kill);
        }
        let reaped = KILL_WAIT + self.config.reclaim_poll * 2;
        if tokio::time::timeout(reaped, wait_done(done)).await.is_err() {
            // Unkillable or unobservable: record it as stopped rather than hang.
            self.finish(id, End::Killed);
        }
        self.get(id)
    }

    async fn stop_all(&self, ids: Vec<TaskId>) -> Vec<TaskInfo> {
        let Some(this) = self.me.upgrade() else {
            return Vec::new();
        };
        let mut set = tokio::task::JoinSet::new();
        for id in ids {
            let this = this.clone();
            set.spawn(async move { this.stop_one(&id).await });
        }
        let mut stopped = Vec::new();
        while let Some(result) = set.join_next().await {
            if let Ok(Ok(info)) = result {
                stopped.push(info);
            }
        }
        stopped.sort_by(|a, b| a.id.cmp(&b.id));
        stopped
    }

    fn session_tasks(&self, session_id: &str) -> Result<Vec<TaskRecord>> {
        let filter = TaskFilter {
            session_id: Some(session_id.to_string()),
            include_finished: false,
            ..TaskFilter::default()
        };
        Ok(self
            .store
            .tasks(&filter)?
            .into_iter()
            .filter(|record| {
                !record.info.state.is_terminal() && record.info.origin.session_id == session_id
            })
            .collect())
    }

    /// One sample of cpu, memory and listening ports for every running process task.
    async fn sample_once(&self) {
        let groups: Vec<i32> = self
            .lock()
            .values()
            .filter(|entry| entry.record.info.state == TaskState::Running)
            .filter_map(|entry| entry.record.pgid)
            .collect::<BTreeSet<i32>>()
            .into_iter()
            .collect();
        if groups.is_empty() {
            return;
        }
        // A sample is a few system calls per process; still, keep it off the runtime.
        let sampler = self.sampler.clone();
        let usage = tokio::task::spawn_blocking(move || {
            sampler
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .sample(&groups)
        })
        .await;
        let Ok(usage) = usage else {
            return;
        };

        let mut live = self.lock();
        for entry in live.values_mut() {
            let Some(group) = entry.record.pgid.and_then(|pgid| usage.get(&pgid)) else {
                continue;
            };
            if entry.record.info.state.is_terminal() {
                continue;
            }
            let info = &mut entry.record.info;
            let ports_changed = info.ports != group.ports;
            let changed = ports_changed || info.cpu != group.cpu || info.rss != group.rss;
            if !changed {
                continue;
            }
            info.cpu = group.cpu;
            info.rss = group.rss;
            if ports_changed {
                info.ports = group.ports.clone();
                let _ = self.store.put_task(&entry.record);
            }
            self.sink.task_changed(&entry.record.info);
        }
    }

    /// The stored task with live cpu, memory and ports laid over it.
    fn overlay(&self, mut info: TaskInfo) -> TaskInfo {
        if let Some(entry) = self.lock().get(&info.id)
            && !info.state.is_terminal()
        {
            info.cpu = entry.record.info.cpu;
            info.rss = entry.record.info.rss;
            info.ports = entry.record.info.ports.clone();
        }
        info
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        for handle in self
            .background
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
        {
            handle.abort();
        }
    }
}

async fn wait_done(mut done: watch::Receiver<bool>) {
    // An error means the entry was dropped, which only happens once it is terminal.
    let _ = done.wait_for(|done| *done).await;
}

fn state_name(state: TaskState) -> &'static str {
    match state {
        TaskState::Queued => "queued",
        TaskState::Running => "running",
        TaskState::Waiting => "waiting",
        TaskState::Succeeded => "succeeded",
        TaskState::Failed => "failed",
        TaskState::Stopped => "stopped",
        TaskState::Lost => "lost",
    }
}

/// `1.2s`, `3m 04s`, `2h 05m`.
fn format_runtime(ms: i64) -> String {
    let ms = ms.max(0);
    let secs = ms / 1000;
    if secs < 60 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else if secs < 3600 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

fn note_text(info: &TaskInfo, body: &str) -> String {
    let mut text = format!(
        "Background task \"{}\" ({}) {}",
        info.title,
        info.id,
        state_name(info.state)
    );
    if let Some(code) = info.exit_code {
        text.push_str(&format!(" with exit code {code}"));
    }
    if let (Some(started), Some(ended)) = (info.started_at, info.ended_at) {
        text.push_str(&format!(" after {}", format_runtime(ended - started)));
    }
    text.push('.');
    if !body.is_empty() {
        text.push('\n');
        text.push_str(body);
    }
    text
}

#[async_trait]
impl TaskSupervisor for Supervisor {
    async fn spawn(&self, spec: TaskSpec) -> Result<TaskInfo> {
        self.spawn_process(spec).await
    }

    async fn spawn_piped(&self, spec: PipedSpec) -> Result<PipedTask> {
        self.spawn_piped_process(spec).await
    }

    async fn register_virtual(
        &self,
        task: VirtualTask,
        cancel: CancellationToken,
    ) -> Result<TaskInfo> {
        self.ensure_open()?;
        let now = now_ms();
        let record = TaskRecord {
            info: TaskInfo {
                id: new_id("task"),
                kind: task.kind,
                title: task.title,
                origin: task.origin,
                command: None,
                cwd: None,
                state: TaskState::Running,
                exit_code: None,
                pid: None,
                ports: Vec::new(),
                cpu: 0.0,
                rss: 0,
                wake: task.wake,
                lifetime: task.lifetime,
                created_at: now,
                started_at: Some(now),
                ended_at: None,
            },
            pgid: None,
            start_token: None,
            output_path: None,
            env: Vec::new(),
        };
        let info = record.info.clone();
        let mut live = self.lock();
        self.publish(&record)?;
        live.insert(
            info.id.clone(),
            Entry {
                record,
                done: watch::channel(false).0,
                stop_requested: false,
                cancel: Some(cancel),
            },
        );
        Ok(info)
    }

    async fn finish_virtual(&self, task_id: &str, state: TaskState, note: &str) -> Result<()> {
        if !state.is_terminal() {
            return Err(CoreError::Invalid(format!(
                "{} is not a final state",
                state_name(state)
            )));
        }
        let is_virtual = self
            .lock()
            .get(task_id)
            .map(|entry| entry.record.info.command.is_none());
        match is_virtual {
            Some(true) => {
                self.finish(task_id, End::Virtual(state, note.to_string()));
                Ok(())
            }
            Some(false) => Err(CoreError::Invalid(format!("{task_id} is a process task"))),
            // Already finished (stopped, say) or unknown.
            None => self.store.task(task_id).map(|_| ()),
        }
    }

    async fn stop(&self, task_id: &str) -> Result<TaskInfo> {
        self.stop_one(task_id).await
    }

    async fn stop_session(&self, session_id: &str) -> Result<Vec<TaskInfo>> {
        let ids = self
            .session_tasks(session_id)?
            .into_iter()
            .filter(|record| record.info.lifetime != Lifetime::Pinned)
            .map(|record| record.info.id)
            .collect();
        Ok(self.stop_all(ids).await)
    }

    async fn stop_turn(&self, session_id: &str, turn_id: &str) -> Result<Vec<TaskInfo>> {
        let ids = self
            .session_tasks(session_id)?
            .into_iter()
            .filter(|record| {
                record.info.lifetime == Lifetime::Turn
                    && record.info.origin.turn_id.as_deref() == Some(turn_id)
            })
            .map(|record| record.info.id)
            .collect();
        Ok(self.stop_all(ids).await)
    }

    async fn restart(&self, task_id: &str) -> Result<TaskInfo> {
        let record = self.store.task(task_id)?;
        let info = record.info;
        // The stored command of an MCP server is a label, not something to run.
        if info.kind == TaskKind::Mcp {
            return Err(CoreError::Invalid(
                "an MCP server starts again by itself when one of its tools is called".into(),
            ));
        }
        let (Some(command), Some(cwd)) = (info.command, info.cwd) else {
            return Err(CoreError::Invalid(format!(
                "{task_id} has no process to restart"
            )));
        };
        if !info.state.is_terminal() {
            return Err(CoreError::Conflict(format!("{task_id} is still running")));
        }
        self.spawn_process(TaskSpec {
            kind: info.kind,
            title: info.title,
            origin: info.origin,
            command,
            cwd,
            env: record.env,
            wake: info.wake,
            lifetime: info.lifetime,
            split_stderr: false,
        })
        .await
    }

    async fn set_pinned(&self, task_id: &str, pinned: bool) -> Result<TaskInfo> {
        let lifetime = |current: Lifetime| match (pinned, current) {
            (true, _) => Lifetime::Pinned,
            (false, Lifetime::Pinned) => Lifetime::Session,
            (false, other) => other,
        };
        let mut live = self.lock();
        if let Some(entry) = live.get_mut(task_id) {
            entry.record.info.lifetime = lifetime(entry.record.info.lifetime);
            self.publish(&entry.record)?;
            return Ok(entry.record.info.clone());
        }
        let mut record = self.store.task(task_id)?;
        record.info.lifetime = lifetime(record.info.lifetime);
        self.publish(&record)?;
        Ok(record.info)
    }

    fn get(&self, task_id: &str) -> Result<TaskInfo> {
        Ok(self.overlay(self.store.task(task_id)?.info))
    }

    fn list(&self, filter: &TaskFilter) -> Result<Vec<TaskInfo>> {
        Ok(self
            .store
            .tasks(filter)?
            .into_iter()
            .map(|record| self.overlay(record.info))
            .collect())
    }

    fn tail(&self, task_id: &str, offset: Option<u64>, max_bytes: u32) -> Result<TasksTailResult> {
        let record = self.store.task(task_id)?;
        let Some(path) = record.output_path else {
            return Ok(TasksTailResult {
                text: String::new(),
                next_offset: 0,
            });
        };
        Ok(output::tail(Path::new(&path), offset, max_bytes)?)
    }

    async fn wait(&self, task_id: &str, timeout: Duration) -> Result<TaskInfo> {
        let done = self.lock().get(task_id).map(|entry| entry.done.subscribe());
        if let Some(done) = done {
            let _ = tokio::time::timeout(timeout, wait_done(done)).await;
        }
        self.get(task_id)
    }

    async fn to_background(&self, task_id: &str) -> Result<TaskInfo> {
        // Under the `live` lock, so the task either ends before (and is returned as
        // ended) or after the change (and then wakes its session).
        let mut live = self.lock();
        if let Some(entry) = live.get_mut(task_id)
            && !entry.record.info.state.is_terminal()
        {
            let info = &mut entry.record.info;
            info.wake = Wake::Origin;
            if info.lifetime == Lifetime::Turn {
                info.lifetime = Lifetime::Session;
            }
            self.publish(&entry.record)?;
            return Ok(entry.record.info.clone());
        }
        drop(live);
        self.get(task_id)
    }

    fn tail_stream(
        &self,
        task_id: &str,
        stream: OutputStream,
        max_bytes: u32,
    ) -> Result<Option<TasksTailResult>> {
        let record = self.store.task(task_id)?;
        let Some(output) = record.output_path else {
            return Ok(None);
        };
        let Some(path) = Path::new(&output)
            .parent()
            .map(|dir| dir.join(stream.file_name()))
            .filter(|path| path.exists())
        else {
            return Ok(None);
        };
        Ok(Some(output::tail(&path, None, max_bytes)?))
    }
}

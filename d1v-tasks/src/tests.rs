//! Supervisor tests against real processes and an in-memory store.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use d1v_core::{
    CancellationToken, CoreError, EventLog, EventSink, Inbox, InboxItem, OutputStream, Paths,
    PipedSpec, Result, SessionWaker, TaskFilter, TaskRecord, TaskStore, TaskSupervisor,
    VirtualTask, new_id, now_ms,
};
use d1v_proto::{
    Delivery, Event, EventBody, Lifetime, MessageSource, Millis, Origin, SessionId, SessionInfo,
    StreamDelta, TaskId, TaskInfo, TaskKind, TaskSpec, TaskState, Wake,
};

use crate::{Supervisor, SupervisorConfig, sys};

#[derive(Default)]
struct FakeStore {
    tasks: Mutex<HashMap<TaskId, TaskRecord>>,
    inbox: Mutex<Vec<InboxItem>>,
    events: Mutex<Vec<Event>>,
}

impl TaskStore for FakeStore {
    fn put_task(&self, record: &TaskRecord) -> Result<()> {
        self.tasks
            .lock()
            .unwrap()
            .insert(record.info.id.clone(), record.clone());
        Ok(())
    }

    fn task(&self, id: &str) -> Result<TaskRecord> {
        self.tasks
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| CoreError::NotFound(id.to_string()))
    }

    fn tasks(&self, filter: &TaskFilter) -> Result<Vec<TaskRecord>> {
        let mut tasks: Vec<TaskRecord> = self
            .tasks
            .lock()
            .unwrap()
            .values()
            .filter(|r| filter.include_finished || !r.info.state.is_terminal())
            .filter(|r| {
                filter
                    .session_id
                    .as_ref()
                    .is_none_or(|s| *s == r.info.origin.session_id)
            })
            .filter(|r| filter.state.is_none_or(|s| s == r.info.state))
            .cloned()
            .collect();
        tasks.sort_by(|a, b| a.info.id.cmp(&b.info.id));
        Ok(tasks)
    }

    fn prune_tasks(&self, _before: Millis) -> Result<Vec<TaskId>> {
        Ok(Vec::new())
    }
}

impl Inbox for FakeStore {
    fn push_inbox_with(
        &self,
        session_id: &str,
        source: MessageSource,
        text: &str,
        delivery: Delivery,
        _extras: d1v_core::MessageExtras,
    ) -> Result<InboxItem> {
        let item = InboxItem {
            id: new_id("inb"),
            session_id: session_id.to_string(),
            source,
            text: text.to_string(),
            delivery,
            created_at: now_ms(),
            attachments: Vec::new(),
            mentions: Vec::new(),
            route: None,
        };
        self.inbox.lock().unwrap().push(item.clone());
        Ok(item)
    }

    fn take_inbox(&self, session_id: &str, _steer_only: bool) -> Result<Vec<InboxItem>> {
        let mut inbox = self.inbox.lock().unwrap();
        let (taken, kept) = inbox.drain(..).partition(|i| i.session_id == session_id);
        *inbox = kept;
        Ok(taken)
    }

    fn sessions_with_inbox(&self) -> Result<Vec<SessionId>> {
        Ok(self
            .inbox
            .lock()
            .unwrap()
            .iter()
            .map(|i| i.session_id.clone())
            .collect())
    }
}

impl EventLog for FakeStore {
    fn append_event(
        &self,
        session_id: &str,
        agent_path: &[String],
        body: EventBody,
    ) -> Result<Event> {
        let mut events = self.events.lock().unwrap();
        let seq = events.iter().filter(|e| e.session_id == session_id).count() as u64 + 1;
        let event = Event {
            session_id: session_id.to_string(),
            seq,
            at: now_ms(),
            agent_path: agent_path.to_vec(),
            body,
        };
        events.push(event.clone());
        Ok(event)
    }

    fn events(&self, session_id: &str, after_seq: u64, _limit: u32) -> Result<Vec<Event>> {
        Ok(self
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.session_id == session_id && e.seq > after_seq)
            .cloned()
            .collect())
    }
}

#[derive(Default)]
struct Recorder {
    changes: Mutex<Vec<TaskInfo>>,
    events: Mutex<Vec<Event>>,
    woken: Mutex<Vec<String>>,
}

impl EventSink for Recorder {
    fn event(&self, event: &Event) {
        self.events.lock().unwrap().push(event.clone());
    }
    fn delta(&self, _delta: &StreamDelta) {}
    fn session_changed(&self, _session: &SessionInfo) {}
    fn task_changed(&self, task: &TaskInfo) {
        self.changes.lock().unwrap().push(task.clone());
    }
}

impl SessionWaker for Recorder {
    fn wake(&self, session_id: &str) {
        self.woken.lock().unwrap().push(session_id.to_string());
    }
}

struct Harness {
    dir: tempfile::TempDir,
    store: Arc<FakeStore>,
    recorder: Arc<Recorder>,
}

const SESSION: &str = "ses_test";
const LONG: Duration = Duration::from_secs(8);

#[cfg(not(windows))]
fn test_config() -> SupervisorConfig {
    SupervisorConfig {
        stop_grace: Duration::from_secs(1),
        sample_interval: None,
        reclaim_poll: Duration::from_millis(50),
        shell: "/bin/sh".into(),
        shell_args: vec!["-c".into()],
    }
}

/// Windows: the commands below are POSIX shell, so the tests need Git Bash (CI images
/// and the test VM have it).
#[cfg(windows)]
fn test_config() -> SupervisorConfig {
    let shell = d1v_core::Shell::system();
    assert_eq!(
        shell.kind,
        d1v_core::ShellKind::Posix,
        "the d1v-tasks tests need Git Bash on Windows"
    );
    SupervisorConfig {
        stop_grace: Duration::from_secs(1),
        sample_interval: None,
        reclaim_poll: Duration::from_millis(50),
        shell: shell.program.clone(),
        shell_args: shell.args.clone(),
    }
}

impl Harness {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            store: Arc::new(FakeStore::default()),
            recorder: Arc::new(Recorder::default()),
        }
    }

    fn supervisor(&self, config: SupervisorConfig) -> Arc<Supervisor> {
        Supervisor::with_config(
            Paths::new(self.dir.path()),
            self.store.clone(),
            self.store.clone(),
            self.recorder.clone(),
            self.recorder.clone(),
            self.store.clone(),
            config,
        )
    }

    async fn started(&self) -> Arc<Supervisor> {
        let supervisor = self.supervisor(test_config());
        supervisor.start().await.unwrap();
        supervisor
    }

    fn inbox(&self) -> Vec<InboxItem> {
        self.store.inbox.lock().unwrap().clone()
    }

    fn woken(&self) -> Vec<String> {
        self.recorder.woken.lock().unwrap().clone()
    }

    fn notes(&self, task_id: &str) -> Vec<String> {
        self.store
            .events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match &e.body {
                EventBody::TaskNote { task_id: id, text } if id == task_id => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    fn spec(&self, command: &str, lifetime: Lifetime, turn: Option<&str>) -> TaskSpec {
        TaskSpec {
            kind: TaskKind::Shell,
            title: format!("run {command}"),
            origin: Origin {
                session_id: SESSION.into(),
                turn_id: turn.map(str::to_string),
                agent_path: vec!["main".into()],
            },
            command: command.into(),
            cwd: self.dir.path().to_string_lossy().into_owned(),
            env: vec![("GREETING".into(), "hi".into())],
            wake: Wake::Origin,
            lifetime,
            split_stderr: false,
        }
    }
}

fn virtual_task(lifetime: Lifetime) -> VirtualTask {
    VirtualTask {
        kind: TaskKind::Subagent,
        title: "explore".into(),
        origin: Origin {
            session_id: SESSION.into(),
            turn_id: Some("turn_1".into()),
            agent_path: vec!["main".into(), "explore#1".into()],
        },
        wake: Wake::Session {
            session_id: "ses_other".into(),
        },
        lifetime,
    }
}

async fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + LONG;
    while !check() {
        assert!(tokio::time::Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn echo_succeeds_and_wakes_origin() {
    let h = Harness::new();
    let sup = h.started().await;
    let task = sup
        .spawn(h.spec("echo hi; echo $GREETING-env", Lifetime::Session, None))
        .await
        .unwrap();
    assert_eq!(task.state, TaskState::Running);
    assert!(task.pid.is_some());
    let record = h.store.task(&task.id).unwrap();
    assert_eq!(record.pgid, task.pid);
    assert!(record.start_token.is_some());

    let done = sup.wait(&task.id, LONG).await.unwrap();
    assert_eq!(done.state, TaskState::Succeeded);
    assert_eq!(done.exit_code, Some(0));
    assert!(done.ended_at.is_some());
    let tail = sup.tail(&task.id, None, 0).unwrap();
    assert!(tail.text.contains("hi\nhi-env"), "{}", tail.text);
    let dir = h.dir.path().join("tasks").join(&task.id);
    assert_eq!(
        std::fs::read_to_string(dir.join("command.sh")).unwrap(),
        "echo hi; echo $GREETING-env\n"
    );
    assert_eq!(std::fs::read_to_string(dir.join("exit")).unwrap(), "0\n");

    let inbox = h.inbox();
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].session_id, SESSION);
    assert_eq!(inbox[0].source, MessageSource::System);
    assert_eq!(inbox[0].delivery, Delivery::Queue);
    assert!(inbox[0].text.contains("succeeded"), "{}", inbox[0].text);
    assert!(inbox[0].text.contains(&task.id));
    assert!(inbox[0].text.contains("hi-env"));
    assert_eq!(h.woken(), vec![SESSION.to_string()]);
    assert_eq!(h.notes(&task.id).len(), 1);
    let changes = h.recorder.changes.lock().unwrap().clone();
    assert!(changes.iter().any(|t| t.state == TaskState::Running));
    assert!(changes.iter().any(|t| t.state == TaskState::Succeeded));
    sup.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn default_login_shell_runs_commands() {
    let h = Harness::new();
    let sup = h.supervisor(SupervisorConfig {
        sample_interval: None,
        ..SupervisorConfig::default()
    });
    sup.start().await.unwrap();
    let task = sup
        .spawn(h.spec("echo login-shell-ok", Lifetime::Session, None))
        .await
        .unwrap();
    let done = sup.wait(&task.id, LONG).await.unwrap();
    assert_eq!(done.state, TaskState::Succeeded);
    assert!(
        sup.tail(&task.id, None, 0)
            .unwrap()
            .text
            .contains("login-shell-ok")
    );
    sup.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failing_command_reports_exit_code() {
    let h = Harness::new();
    let sup = h.started().await;
    let task = sup
        .spawn(h.spec("echo oops >&2; exit 3", Lifetime::Session, None))
        .await
        .unwrap();
    let done = sup.wait(&task.id, LONG).await.unwrap();
    assert_eq!(done.state, TaskState::Failed);
    assert_eq!(done.exit_code, Some(3));
    assert!(sup.tail(&task.id, None, 0).unwrap().text.contains("oops"));
    assert!(h.inbox()[0].text.contains("exit code 3"));
    sup.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_rejects_missing_cwd() {
    let h = Harness::new();
    let sup = h.started().await;
    let mut spec = h.spec("true", Lifetime::Session, None);
    spec.cwd = "/definitely/not/here".into();
    assert!(matches!(sup.spawn(spec).await, Err(CoreError::Invalid(_))));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_kills_the_whole_process_group() {
    let h = Harness::new();
    let sup = h.started().await;
    let task = sup
        .spawn(h.spec("sleep 300 & sleep 300", Lifetime::Session, None))
        .await
        .unwrap();
    let pgid = task.pid.unwrap();
    // Let the grandchild start.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(sys::group_alive(pgid));

    let stopped = sup.stop(&task.id).await.unwrap();
    assert_eq!(stopped.state, TaskState::Stopped);
    assert!(stopped.ended_at.is_some());
    eventually("group gone", || !sys::group_alive(pgid)).await;

    // Stopping again is a no-op, and a stopped task does not wake its session.
    assert_eq!(sup.stop(&task.id).await.unwrap().state, TaskState::Stopped);
    assert!(h.inbox().is_empty());
    assert!(h.woken().is_empty());
    assert_eq!(h.notes(&task.id).len(), 1);
    sup.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_escalates_to_sigkill() {
    let h = Harness::new();
    let sup = h.supervisor(SupervisorConfig {
        stop_grace: Duration::from_millis(300),
        ..test_config()
    });
    sup.start().await.unwrap();
    let task = sup
        .spawn(h.spec(
            "trap '' TERM; while :; do sleep 0.05; done",
            Lifetime::Session,
            None,
        ))
        .await
        .unwrap();
    let pgid = task.pid.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let started = std::time::Instant::now();
    let stopped = sup.stop(&task.id).await.unwrap();
    assert_eq!(stopped.state, TaskState::Stopped);
    assert!(started.elapsed() < Duration::from_secs(5));
    eventually("group gone", || !sys::group_alive(pgid)).await;
    sup.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_session_leaves_pinned_tasks() {
    let h = Harness::new();
    let sup = h.started().await;
    let plain = sup
        .spawn(h.spec("sleep 30", Lifetime::Session, None))
        .await
        .unwrap();
    let pinned = sup
        .spawn(h.spec("sleep 30", Lifetime::Pinned, None))
        .await
        .unwrap();
    let stopped = sup.stop_session(SESSION).await.unwrap();
    assert_eq!(
        stopped.iter().map(|t| t.id.clone()).collect::<Vec<_>>(),
        vec![plain.id.clone()]
    );
    assert_eq!(sup.get(&plain.id).unwrap().state, TaskState::Stopped);
    assert_eq!(sup.get(&pinned.id).unwrap().state, TaskState::Running);
    assert!(sys::pid_alive(pinned.pid.unwrap()));

    // Unpinning makes it a session task again.
    let unpinned = sup.set_pinned(&pinned.id, false).await.unwrap();
    assert_eq!(unpinned.lifetime, Lifetime::Session);
    assert_eq!(
        h.store.task(&pinned.id).unwrap().info.lifetime,
        Lifetime::Session
    );
    let stopped = sup.stop_session(SESSION).await.unwrap();
    assert_eq!(stopped.len(), 1);
    assert_eq!(sup.get(&pinned.id).unwrap().state, TaskState::Stopped);
    sup.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_turn_only_stops_turn_tasks_of_that_turn() {
    let h = Harness::new();
    let sup = h.started().await;
    let this_turn = sup
        .spawn(h.spec("sleep 30", Lifetime::Turn, Some("turn_1")))
        .await
        .unwrap();
    let other_turn = sup
        .spawn(h.spec("sleep 30", Lifetime::Turn, Some("turn_2")))
        .await
        .unwrap();
    let session_task = sup
        .spawn(h.spec("sleep 30", Lifetime::Session, Some("turn_1")))
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let subagent = sup
        .register_virtual(virtual_task(Lifetime::Turn), cancel.clone())
        .await
        .unwrap();

    let stopped = sup.stop_turn(SESSION, "turn_1").await.unwrap();
    let mut ids: Vec<_> = stopped.iter().map(|t| t.id.clone()).collect();
    ids.sort();
    let mut expected = vec![this_turn.id.clone(), subagent.id.clone()];
    expected.sort();
    assert_eq!(ids, expected);
    assert!(cancel.is_cancelled());
    assert_eq!(sup.get(&other_turn.id).unwrap().state, TaskState::Running);
    assert_eq!(sup.get(&session_task.id).unwrap().state, TaskState::Running);
    sup.shutdown(true).await;
    assert_eq!(sup.get(&other_turn.id).unwrap().state, TaskState::Stopped);
    assert_eq!(sup.get(&session_task.id).unwrap().state, TaskState::Stopped);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn virtual_tasks_finish_and_cancel() {
    let h = Harness::new();
    let sup = h.started().await;
    let task = sup
        .register_virtual(virtual_task(Lifetime::Session), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(task.state, TaskState::Running);
    assert_eq!(task.pid, None);
    let tail = sup.tail(&task.id, None, 0).unwrap();
    assert_eq!(tail.text, "");
    assert!(matches!(
        sup.finish_virtual(&task.id, TaskState::Running, "x").await,
        Err(CoreError::Invalid(_))
    ));
    sup.finish_virtual(&task.id, TaskState::Succeeded, "found 3 files")
        .await
        .unwrap();
    let done = sup.wait(&task.id, LONG).await.unwrap();
    assert_eq!(done.state, TaskState::Succeeded);
    let inbox = h.inbox();
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].session_id, "ses_other");
    assert!(inbox[0].text.contains("found 3 files"));
    assert_eq!(h.woken(), vec!["ses_other".to_string()]);
    // The note goes to the origin session's log.
    assert_eq!(h.notes(&task.id).len(), 1);
    assert!(
        h.store
            .events(SESSION, 0, 0)
            .unwrap()
            .iter()
            .any(|e| e.agent_path == ["main", "explore#1"])
    );

    let cancel = CancellationToken::new();
    let second = sup
        .register_virtual(virtual_task(Lifetime::Session), cancel.clone())
        .await
        .unwrap();
    let stopped = sup.stop(&second.id).await.unwrap();
    assert_eq!(stopped.state, TaskState::Stopped);
    assert!(cancel.is_cancelled());
    // The worker reporting in afterwards changes nothing.
    sup.finish_virtual(&second.id, TaskState::Failed, "cancelled")
        .await
        .unwrap();
    assert_eq!(sup.get(&second.id).unwrap().state, TaskState::Stopped);
    assert_eq!(h.inbox().len(), 1);
    sup.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tail_follows_offsets() {
    let h = Harness::new();
    let sup = h.started().await;
    let task = sup
        .spawn(h.spec("printf 'abcdef'", Lifetime::Session, None))
        .await
        .unwrap();
    sup.wait(&task.id, LONG).await.unwrap();
    let all = sup.tail(&task.id, Some(0), 0).unwrap();
    assert_eq!((all.text.as_str(), all.next_offset), ("abcdef", 6));
    let part = sup.tail(&task.id, Some(2), 2).unwrap();
    assert_eq!((part.text.as_str(), part.next_offset), ("cd", 4));
    let rest = sup.tail(&task.id, Some(part.next_offset), 100).unwrap();
    assert_eq!((rest.text.as_str(), rest.next_offset), ("ef", 6));
    let last = sup.tail(&task.id, None, 3).unwrap();
    assert_eq!((last.text.as_str(), last.next_offset), ("def", 6));
    assert!(matches!(
        sup.tail("task_missing", None, 0),
        Err(CoreError::NotFound(_))
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_times_out_or_completes() {
    let h = Harness::new();
    let sup = h.started().await;
    let slow = sup
        .spawn(h.spec("sleep 30", Lifetime::Session, None))
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let still = sup
        .wait(&slow.id, Duration::from_millis(200))
        .await
        .unwrap();
    assert_eq!(still.state, TaskState::Running);
    assert!(started.elapsed() >= Duration::from_millis(200));
    assert!(started.elapsed() < Duration::from_secs(3));

    let quick = sup
        .spawn(h.spec("sleep 0.2", Lifetime::Session, None))
        .await
        .unwrap();
    let done = sup.wait(&quick.id, LONG).await.unwrap();
    assert_eq!(done.state, TaskState::Succeeded);
    // Waiting on a finished task returns at once.
    let again = sup.wait(&quick.id, LONG).await.unwrap();
    assert_eq!(again.state, TaskState::Succeeded);
    sup.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_starts_a_new_task() {
    let h = Harness::new();
    let sup = h.started().await;
    let running = sup
        .spawn(h.spec("sleep 30", Lifetime::Pinned, None))
        .await
        .unwrap();
    assert!(matches!(
        sup.restart(&running.id).await,
        Err(CoreError::Conflict(_))
    ));
    sup.stop(&running.id).await.unwrap();
    let virt = sup
        .register_virtual(virtual_task(Lifetime::Session), CancellationToken::new())
        .await
        .unwrap();
    assert!(matches!(
        sup.restart(&virt.id).await,
        Err(CoreError::Invalid(_))
    ));

    let first = sup
        .spawn(h.spec("echo again", Lifetime::Pinned, None))
        .await
        .unwrap();
    sup.wait(&first.id, LONG).await.unwrap();
    let second = sup.restart(&first.id).await.unwrap();
    assert_ne!(second.id, first.id);
    assert_eq!(second.lifetime, Lifetime::Pinned);
    assert_eq!(second.command.as_deref(), Some("echo again"));
    let done = sup.wait(&second.id, LONG).await.unwrap();
    assert_eq!(done.state, TaskState::Succeeded);
    sup.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_filters_through_the_store() {
    let h = Harness::new();
    let sup = h.started().await;
    let done = sup
        .spawn(h.spec("true", Lifetime::Session, None))
        .await
        .unwrap();
    sup.wait(&done.id, LONG).await.unwrap();
    let running = sup
        .spawn(h.spec("sleep 30", Lifetime::Session, None))
        .await
        .unwrap();
    let active = sup.list(&TaskFilter::default()).unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].id, running.id);
    let all = sup
        .list(&TaskFilter {
            include_finished: true,
            ..TaskFilter::default()
        })
        .unwrap();
    assert_eq!(all.len(), 2);
    sup.shutdown(true).await;
}

// Unix only: on Windows tasks never outlive the daemon (kill-on-close jobs), so
// there is nothing to reclaim; `windows_tasks_die_with_their_job` covers that.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reclaims_running_task_after_restart() {
    let h = Harness::new();
    let first = h.started().await;
    let task = first
        .spawn(h.spec("sleep 1; echo late; exit 7", Lifetime::Session, None))
        .await
        .unwrap();
    // The daemon goes away without stopping anything.
    first.shutdown(false).await;
    drop(first);

    let second = h.started().await;
    assert_eq!(second.get(&task.id).unwrap().state, TaskState::Running);
    let done = second.wait(&task.id, LONG).await.unwrap();
    assert_eq!(done.state, TaskState::Failed);
    assert_eq!(done.exit_code, Some(7));
    assert!(
        second
            .tail(&task.id, None, 0)
            .unwrap()
            .text
            .contains("late")
    );
    assert_eq!(h.inbox().len(), 1);
    second.shutdown(true).await;
}

// Unix only: on Windows tasks never outlive the daemon (kill-on-close jobs), so
// there is nothing to reclaim; `windows_tasks_die_with_their_job` covers that.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reclaimed_task_can_be_stopped() {
    let h = Harness::new();
    let first = h.started().await;
    let task = first
        .spawn(h.spec("sleep 300 & sleep 300", Lifetime::Session, None))
        .await
        .unwrap();
    first.shutdown(false).await;
    drop(first);

    let second = h.started().await;
    let pgid = task.pid.unwrap();
    let stopped = second.stop(&task.id).await.unwrap();
    assert_eq!(stopped.state, TaskState::Stopped);
    eventually("group gone", || !sys::group_alive(pgid)).await;
}

/// A dead pid: run a process to completion and take its id.
fn dead_pid() -> i32 {
    #[cfg(unix)]
    let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
    #[cfg(windows)]
    let mut child = std::process::Command::new("cmd.exe")
        .args(["/d", "/c", "exit"])
        .spawn()
        .unwrap();
    let pid = child.id() as i32;
    child.wait().unwrap();
    pid
}

fn stored_running(h: &Harness, command: Option<&str>, pid: Option<i32>) -> TaskRecord {
    let id = new_id("task");
    let dir = h.dir.path().join("tasks").join(&id);
    std::fs::create_dir_all(&dir).unwrap();
    let now = now_ms();
    let record = TaskRecord {
        info: TaskInfo {
            id,
            kind: TaskKind::Shell,
            title: "left over".into(),
            origin: Origin {
                session_id: SESSION.into(),
                turn_id: None,
                agent_path: vec!["main".into()],
            },
            command: command.map(str::to_string),
            cwd: Some(h.dir.path().to_string_lossy().into_owned()),
            state: TaskState::Running,
            exit_code: None,
            pid,
            ports: vec![3000],
            cpu: 1.0,
            rss: 1,
            wake: Wake::Origin,
            lifetime: Lifetime::Session,
            created_at: now - 1000,
            started_at: Some(now - 1000),
            ended_at: None,
        },
        pgid: pid,
        start_token: pid.map(|_| "Thu Jan  1 00:00:00 1970".into()),
        output_path: Some(dir.join("output.log").to_string_lossy().into_owned()),
        env: Vec::new(),
    };
    h.store.put_task(&record).unwrap();
    record
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dead_tasks_are_lost_or_finished_on_start() {
    let h = Harness::new();
    let lost = stored_running(&h, Some("sleep 30"), Some(dead_pid()));
    let finished = stored_running(&h, Some("true"), Some(dead_pid()));
    std::fs::write(
        h.dir
            .path()
            .join("tasks")
            .join(&finished.info.id)
            .join("exit"),
        "0\n",
    )
    .unwrap();
    let virt = stored_running(&h, None, None);
    // A live pid whose start time does not match is a reused pid: also lost.
    let reused = stored_running(&h, Some("sleep 30"), Some(std::process::id() as i32));

    let sup = h.started().await;
    let lost = sup.get(&lost.info.id).unwrap();
    assert_eq!(lost.state, TaskState::Lost);
    assert_eq!(lost.exit_code, None);
    assert!(lost.ports.is_empty());
    assert_eq!(sup.get(&virt.info.id).unwrap().state, TaskState::Lost);
    assert_eq!(sup.get(&reused.info.id).unwrap().state, TaskState::Lost);
    let finished = sup.get(&finished.info.id).unwrap();
    assert_eq!(finished.state, TaskState::Succeeded);
    assert_eq!(finished.exit_code, Some(0));
    // Only the task that ran to its end wakes the session.
    assert_eq!(h.inbox().len(), 1);
    assert_eq!(h.woken().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sampler_reports_memory() {
    let h = Harness::new();
    let sup = h.supervisor(SupervisorConfig {
        sample_interval: Some(Duration::from_millis(100)),
        ..test_config()
    });
    sup.start().await.unwrap();
    let task = sup
        .spawn(h.spec("sleep 30", Lifetime::Session, None))
        .await
        .unwrap();
    eventually("rss sampled", || sup.get(&task.id).unwrap().rss > 0).await;
    // Live values are not persisted on every sample.
    assert_eq!(h.store.task(&task.id).unwrap().info.rss, 0);
    assert!(
        h.recorder
            .changes
            .lock()
            .unwrap()
            .iter()
            .any(|t| t.id == task.id && t.rss > 0)
    );
    let stopped = sup.stop(&task.id).await.unwrap();
    assert_eq!(stopped.rss, 0);
    sup.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_refuses_new_tasks() {
    let h = Harness::new();
    let sup = h.started().await;
    sup.shutdown(true).await;
    assert!(matches!(
        sup.spawn(h.spec("true", Lifetime::Session, None)).await,
        Err(CoreError::Unavailable(_))
    ));
}

/// Waits until the group's leader (the wrapper shell) has exited and left its exit file.
async fn leader_exited(h: &Harness, task: &TaskInfo) {
    let exit = h.dir.path().join("tasks").join(&task.id).join("exit");
    let pid = task.pid.unwrap();
    eventually("leader exited", || exit.exists() && !sys::pid_alive(pid)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_children_keep_the_task_running() {
    let h = Harness::new();
    let sup = h.started().await;
    let task = sup
        .spawn(h.spec("sh -c 'sleep 30 & echo started'", Lifetime::Session, None))
        .await
        .unwrap();
    let pgid = task.pid.unwrap();
    leader_exited(&h, &task).await;
    // Give the supervisor time to notice the exit.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(sys::group_alive(pgid));
    let running = sup.get(&task.id).unwrap();
    assert_eq!(running.state, TaskState::Running);
    assert_eq!(running.title, task.title);
    let listed = sup.list(&TaskFilter::default()).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].state, TaskState::Running);
    assert!(
        sup.tail(&task.id, None, 0)
            .unwrap()
            .text
            .contains("started")
    );
    assert!(h.inbox().is_empty());

    let stopped = sup.stop(&task.id).await.unwrap();
    assert_eq!(stopped.state, TaskState::Stopped);
    // The leader's own status is what is recorded.
    assert_eq!(stopped.exit_code, Some(0));
    eventually("group gone", || !sys::group_alive(pgid)).await;
    assert!(h.inbox().is_empty());
    sup.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_children_finish_with_the_leaders_code() {
    let h = Harness::new();
    let sup = h.started().await;
    let task = sup
        .spawn(h.spec("sleep 0.5 & exit 4", Lifetime::Session, None))
        .await
        .unwrap();
    leader_exited(&h, &task).await;
    assert_eq!(sup.get(&task.id).unwrap().state, TaskState::Running);
    let done = sup.wait(&task.id, LONG).await.unwrap();
    assert_eq!(done.state, TaskState::Failed);
    assert_eq!(done.exit_code, Some(4));
    assert!(!sys::group_alive(task.pid.unwrap()));
    sup.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreground_commands_finish_at_once() {
    let h = Harness::new();
    let sup = h.supervisor(SupervisorConfig {
        // A slow poll must not slow down a command without background children.
        reclaim_poll: Duration::from_secs(5),
        ..test_config()
    });
    sup.start().await.unwrap();
    let started = std::time::Instant::now();
    let task = sup
        .spawn(h.spec("echo quick", Lifetime::Session, None))
        .await
        .unwrap();
    let done = sup.wait(&task.id, LONG).await.unwrap();
    assert_eq!(done.state, TaskState::Succeeded);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    sup.shutdown(true).await;
}

// Unix only: on Windows tasks never outlive the daemon (kill-on-close jobs), so
// there is nothing to reclaim; `windows_tasks_die_with_their_job` covers that.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reclaims_a_group_whose_leader_already_exited() {
    let h = Harness::new();
    let first = h.started().await;
    let task = first
        .spawn(h.spec("sleep 30 & echo started", Lifetime::Session, None))
        .await
        .unwrap();
    leader_exited(&h, &task).await;
    first.shutdown(false).await;
    drop(first);

    let second = h.started().await;
    let pgid = task.pid.unwrap();
    assert_eq!(second.get(&task.id).unwrap().state, TaskState::Running);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(second.get(&task.id).unwrap().state, TaskState::Running);
    let stopped = second.stop(&task.id).await.unwrap();
    assert_eq!(stopped.state, TaskState::Stopped);
    eventually("group gone", || !sys::group_alive(pgid)).await;
}

// Unix only: on Windows tasks never outlive the daemon (kill-on-close jobs), so
// there is nothing to reclaim; `windows_tasks_die_with_their_job` covers that.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reclaim_accepts_tokens_in_the_old_format() {
    let h = Harness::new();
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let pid = child.id() as i32;
    let mut legacy = stored_running(&h, Some("sleep 30"), Some(pid));
    legacy.start_token = Some(crate::sample::legacy_start(pid).await.unwrap());
    h.store.put_task(&legacy).unwrap();
    // A token in the current format that does not match is a reused pid.
    let mut stale = stored_running(&h, Some("sleep 30"), Some(pid));
    stale.start_token = Some("1.000000".into());
    h.store.put_task(&stale).unwrap();

    let sup = h.started().await;
    assert_eq!(sup.get(&legacy.info.id).unwrap().state, TaskState::Running);
    assert_eq!(sup.get(&stale.info.id).unwrap().state, TaskState::Lost);
    child.kill().unwrap();
    child.wait().unwrap();
    let done = sup.wait(&legacy.info.id, LONG).await.unwrap();
    assert!(done.state.is_terminal(), "{:?}", done.state);
    sup.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sampler_reports_listening_ports() {
    let h = Harness::new();
    let sup = h.supervisor(SupervisorConfig {
        sample_interval: Some(Duration::from_millis(100)),
        ..test_config()
    });
    sup.start().await.unwrap();
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    #[cfg(unix)]
    let command = format!("/usr/bin/nc -l 127.0.0.1 {port}");
    // Windows has no nc: a PowerShell listener, started from the Git Bash task.
    #[cfg(windows)]
    let command = format!(
        "powershell.exe -NoProfile -Command '$l = [System.Net.Sockets.TcpListener]::new([ipaddress]\"127.0.0.1\", {port}); $l.Start(); Start-Sleep 300'"
    );
    let task = sup
        .spawn(h.spec(&command, Lifetime::Session, None))
        .await
        .unwrap();
    eventually("port sampled", || {
        sup.get(&task.id).unwrap().ports == vec![port]
    })
    .await;
    // Ports are persisted when they change.
    assert_eq!(h.store.task(&task.id).unwrap().info.ports, vec![port]);
    let stopped = sup.stop(&task.id).await.unwrap();
    assert!(stopped.ports.is_empty());
    assert!(h.store.task(&task.id).unwrap().info.ports.is_empty());
    sup.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn split_stderr_keeps_streams_apart_and_combined() {
    let h = Harness::new();
    let sup = h.started().await;
    let mut spec = h.spec("echo out; echo err >&2; exit 4", Lifetime::Session, None);
    spec.split_stderr = true;
    let task = sup.spawn(spec).await.unwrap();
    let done = sup.wait(&task.id, LONG).await.unwrap();
    assert_eq!(done.state, TaskState::Failed);
    assert_eq!(done.exit_code, Some(4));
    let stdout = sup
        .tail_stream(&task.id, OutputStream::Stdout, 0)
        .unwrap()
        .unwrap();
    let stderr = sup
        .tail_stream(&task.id, OutputStream::Stderr, 0)
        .unwrap()
        .unwrap();
    assert_eq!(stdout.text, "out\n");
    assert_eq!(stderr.text, "err\n");
    // Clients still read one combined log.
    let combined = sup.tail(&task.id, None, 0).unwrap().text;
    assert!(
        combined.contains("out\n") && combined.contains("err\n"),
        "{combined}"
    );
    // A task without split streams has no stream files.
    let plain = sup
        .spawn(h.spec("echo plain", Lifetime::Session, None))
        .await
        .unwrap();
    sup.wait(&plain.id, LONG).await.unwrap();
    assert!(
        sup.tail_stream(&plain.id, OutputStream::Stdout, 0)
            .unwrap()
            .is_none()
    );
    sup.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn to_background_outlives_the_turn_and_wakes_the_session() {
    let h = Harness::new();
    let sup = h.started().await;
    let mut spec = h.spec("sleep 0.5; echo late", Lifetime::Turn, Some("turn_1"));
    spec.wake = Wake::None;
    let task = sup.spawn(spec).await.unwrap();
    let moved = sup.to_background(&task.id).await.unwrap();
    assert_eq!(moved.lifetime, Lifetime::Session);
    assert_eq!(moved.wake, Wake::Origin);
    // Ending the turn no longer stops it.
    assert!(sup.stop_turn(SESSION, "turn_1").await.unwrap().is_empty());
    let done = sup.wait(&task.id, LONG).await.unwrap();
    assert_eq!(done.state, TaskState::Succeeded);
    eventually("the session is woken", || {
        h.woken() == [SESSION.to_string()]
    })
    .await;
    assert!(h.inbox()[0].text.contains("late"));
    // A task that already ended is returned as it is.
    let again = sup.to_background(&task.id).await.unwrap();
    assert_eq!(again.state, TaskState::Succeeded);
    sup.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_background_result_envelope_is_delivered_verbatim() {
    let h = Harness::new();
    let sup = h.started().await;
    let task = sup
        .register_virtual(virtual_task(Lifetime::Session), CancellationToken::new())
        .await
        .unwrap();
    let envelope = "<background-result kind=\"subagent\" id=\"explore#1\" state=\"completed\">\nfound\n</background-result>";
    sup.finish_virtual(&task.id, TaskState::Succeeded, envelope)
        .await
        .unwrap();
    assert_eq!(h.inbox()[0].text, envelope);
    assert_eq!(h.notes(&task.id), [envelope.to_string()]);
    sup.shutdown(true).await;
}

/// The Windows counterpart of reclaiming: a task's processes live in a kill-on-close
/// job, so when the daemon's handle to the job closes (the daemon exits, or the task
/// is forgotten) every process in the tree ends, background children included.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn windows_tasks_die_with_their_job() {
    let h = Harness::new();
    let sup = h.started().await;
    let task = sup
        .spawn(h.spec("sleep 300 & sleep 300", Lifetime::Session, None))
        .await
        .unwrap();
    let pgid = task.pid.unwrap();
    eventually("both sleeps started", || sys::group_pids(pgid).len() >= 3).await;
    let pids = sys::group_pids(pgid);
    assert!(pids.iter().all(|pid| sys::pid_alive(*pid)));
    // What the daemon's exit does to every job handle it holds.
    sys::forget_group(pgid);
    eventually("every process in the tree gone", || {
        pids.iter().all(|pid| !sys::pid_alive(*pid))
    })
    .await;
    assert!(!d1v_tasks_outlive_daemon());
    sup.shutdown(true).await;
}

#[cfg(windows)]
fn d1v_tasks_outlive_daemon() -> bool {
    crate::TASKS_OUTLIVE_DAEMON
}

/// Windows: cmd looks for a program in the working directory before `PATH` unless
/// `NoDefaultCurrentDirectoryInExePath` is set. A `whoami.bat` planted there must not
/// run in place of `whoami.exe`.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn windows_cmd_tasks_do_not_run_programs_from_the_working_directory() {
    let h = Harness::new();
    std::fs::write(h.dir.path().join("whoami.bat"), "@echo PLANTED\r\n").unwrap();
    let windir = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let sup = h.supervisor(SupervisorConfig {
        shell: std::path::PathBuf::from(windir).join(r"System32\cmd.exe"),
        shell_args: vec!["/d".into(), "/s".into(), "/c".into()],
        ..test_config()
    });
    sup.start().await.unwrap();
    let task = sup
        .spawn(h.spec(
            "whoami & echo flag=%NoDefaultCurrentDirectoryInExePath%",
            Lifetime::Session,
            None,
        ))
        .await
        .unwrap();
    let done = sup.wait(&task.id, LONG).await.unwrap();
    let tail = sup.tail(&task.id, None, 0).unwrap();
    assert_eq!(done.state, TaskState::Succeeded, "{}", tail.text);
    assert!(!tail.text.contains("PLANTED"), "{}", tail.text);
    assert!(tail.text.contains("flag=1"), "{}", tail.text);
    sup.shutdown(true).await;
}

fn piped(harness: &Harness, script: &str) -> PipedSpec {
    PipedSpec {
        task: TaskSpec {
            kind: TaskKind::Mcp,
            ..harness.spec("a label", Lifetime::Session, None)
        },
        program: "sh".into(),
        args: vec!["-c".into(), script.into(), "$HOME; `x`".into()],
        env: vec![("TOKEN".into(), "abc-secret".into())],
        secrets: vec!["abc-secret".into()],
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_piped_process_talks_over_its_pipes_and_keeps_its_secrets() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let harness = Harness::new();
    let supervisor = harness.started().await;
    let script = r#"echo "oops $TOKEN" >&2; read line; echo "$line|$0|$TOKEN|${CARGO:-none}""#;
    let mut task = supervisor
        .spawn_piped(piped(&harness, script))
        .await
        .unwrap();
    task.stdin.write_all(b"hello\n").await.unwrap();
    let mut said = String::new();
    task.stdout.read_to_string(&mut said).await.unwrap();
    // Arguments arrive as they are; the environment is the given one, not ours.
    assert_eq!(said.trim_end(), "hello|$HOME; `x`|abc-secret|none");
    let id = &task.info.id;
    let done = supervisor.wait(id, Duration::from_secs(5)).await.unwrap();
    assert_eq!(done.state, TaskState::Succeeded);
    let log = supervisor.tail(id, None, 1000).unwrap().text;
    assert_eq!(log.trim_end(), "oops ***");
    let record = format!("{:?}", harness.store.task(id).unwrap());
    assert!(!record.contains("abc-secret"), "{record}");
    assert!(harness.notes(id).is_empty() && harness.inbox().is_empty());
    // Nobody would hold its pipes.
    assert!(supervisor.restart(id).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn piped_processes_do_not_outlive_their_session_or_the_daemon() {
    let harness = Harness::new();
    let supervisor = harness.started().await;
    let one = supervisor
        .spawn_piped(piped(&harness, "sleep 60"))
        .await
        .unwrap();
    supervisor
        .stop_session(&one.info.origin.session_id)
        .await
        .unwrap();
    assert_eq!(
        supervisor.get(&one.info.id).unwrap().state,
        TaskState::Stopped
    );
    let two = supervisor
        .spawn_piped(piped(&harness, "sleep 60"))
        .await
        .unwrap();
    supervisor.shutdown(false).await;
    assert!(
        harness
            .store
            .task(&two.info.id)
            .unwrap()
            .info
            .state
            .is_terminal()
    );
}

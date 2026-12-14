//! The d1v local daemon. See `docs/local-daemon/ARCHITECTURE.md`.

pub mod approvals;
pub mod attachments;
pub mod commands;
pub mod env;
pub mod external;
pub mod files;
pub mod hub;
pub mod models;
pub mod rpc;
pub mod runner;
pub mod server;
pub mod titles;
pub mod worktree;

use std::{
    sync::{Arc, OnceLock, Weak},
    time::Duration,
};

use async_trait::async_trait;
use d1v_agent::{Agent, AgentConfig};
use d1v_core::{CancellationToken, Paths, Services, SessionWaker, Store};
use d1v_proto::TurnOutcome;
use d1v_store::SqliteStore;
use d1v_tasks::{Supervisor, SupervisorConfig};
use d1v_tools::{ToolsConfig, builtin_tools};

use crate::{
    approvals::Approvals,
    external::Externals,
    hub::Hub,
    models::Models,
    rpc::Rpc,
    runner::{Runner, TurnEngine},
    titles::{TitleSink, Titles},
};

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub paths: Paths,
    /// Model for PAI sessions that do not name one.
    pub default_model: String,
    /// Steps one turn may take before it is asked to stop.
    pub max_steps: u32,
    /// How long an approval waits for an answer before it counts as refused.
    pub approval_timeout: Duration,
    /// Run shell commands inside the macOS sandbox unless the preset is full access.
    pub sandbox: bool,
    /// The user's home folder, for `~/.d1v/commands` and `~/.claude/commands`. `None`
    /// offers project commands only.
    pub user_home: Option<std::path::PathBuf>,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            paths: Paths::new(Paths::default_root()),
            default_model: std::env::var("D1V_LOCAL_MODEL").unwrap_or_else(|_| "kimi-k2.6".into()),
            max_steps: 200,
            approval_timeout: Duration::from_secs(30 * 60),
            sandbox: true,
            user_home: std::env::var_os("HOME").map(std::path::PathBuf::from),
        }
    }
}

struct AgentEngine(Arc<Agent>);

#[async_trait]
impl TurnEngine for AgentEngine {
    async fn run_turn(&self, session_id: &str, cancel: CancellationToken) -> TurnOutcome {
        self.0.run_turn(session_id, cancel).await
    }

    fn live_text(&self, session_id: &str) -> String {
        self.0.live_text(session_id)
    }

    fn session_archived(&self, session_id: &str) {
        self.0.session_archived(session_id);
    }

    fn watch_idle(&self, subscriber: &str, target: &str) {
        self.0.watch_idle(subscriber, target);
    }

    async fn compact(&self, session_id: &str, cancel: CancellationToken) -> d1v_core::Result<bool> {
        self.0.compact_now(session_id, cancel).await
    }

    fn rewind(&self, session_id: &str, through_seq: u64) -> d1v_core::Result<d1v_proto::Event> {
        self.0.rewind(session_id, through_seq)
    }
}

/// The supervisor is built before the runner it wakes, so the link is filled in later.
#[derive(Default)]
struct LateWaker(OnceLock<Weak<Runner>>);

impl SessionWaker for LateWaker {
    fn wake(&self, session_id: &str) {
        if let Some(runner) = self.0.get().and_then(Weak::upgrade) {
            runner::SystemWaker(Arc::downgrade(&runner)).wake(session_id);
        }
    }
}

/// A running daemon. Dropping it does not stop it; call [`Daemon::shutdown`].
pub struct Daemon {
    pub paths: Paths,
    stop: CancellationToken,
    runner: Arc<Runner>,
    supervisor: Arc<Supervisor>,
    server: tokio::task::JoinHandle<()>,
    _lock: std::fs::File,
}

impl Daemon {
    /// Opens the store, repairs what a previous run left behind, and starts serving.
    pub async fn start(config: DaemonConfig) -> anyhow::Result<Self> {
        let paths = config.paths.clone();
        std::fs::create_dir_all(paths.socket().parent().expect("socket has a parent"))?;
        let lock = single_instance(&paths)?;

        let sqlite = Arc::new(SqliteStore::open(&paths)?);
        let store: Arc<dyn Store> = sqlite.clone();
        let hub = Hub::new();
        hub.set_store(store.clone());
        let waker = Arc::new(LateWaker::default());
        let supervisor = Supervisor::from_store(
            paths.clone(),
            store.clone(),
            hub.clone(),
            waker.clone(),
            SupervisorConfig::default(),
        );
        let approvals = Approvals::new(store.clone(), hub.clone(), config.approval_timeout);
        let externals = Externals::new(hub.clone());
        let models = Models::new(
            paths.root.join("providers.json"),
            config.default_model.clone(),
        );
        let titles = Titles::new(
            store.clone(),
            hub.clone(),
            models.clone(),
            externals.clone(),
        );
        let services = Services {
            store: store.clone(),
            sink: Arc::new(TitleSink {
                inner: hub.clone(),
                titles: titles.clone(),
            }),
            approver: approvals.clone(),
            tasks: supervisor.clone(),
            models: models.clone(),
            external: externals.clone(),
            waker: waker.clone(),
        };

        let tools = builtin_tools(ToolsConfig {
            sandbox: config.sandbox,
            ..ToolsConfig::for_paths(&paths)
        });
        let agent_config = AgentConfig {
            max_steps: config.max_steps,
            // Spec 3.11: full text of capped tool output, kept seven days.
            tool_output_dir: Some(paths.root.join("tool-output")),
            ..AgentConfig::default()
        };
        let agent = Agent::new(services.clone(), tools, agent_config);

        // A session that was mid-turn when the daemon died is not resumed: it is marked
        // interrupted and its unfinished tool calls are closed.
        for session in sqlite.mark_interrupted_sessions()? {
            if let Err(error) = agent.repair_interrupted(&session.id) {
                tracing::warn!(session = %session.id, %error, "could not repair session");
            }
        }
        supervisor.start().await?;

        let runner = Runner::new(
            store.clone(),
            hub.clone(),
            Arc::new(AgentEngine(agent)),
            Some(titles),
        );
        let _ = waker.0.set(Arc::downgrade(&runner));
        runner.resume_pending();

        let rpc = Arc::new(Rpc {
            services,
            approvals,
            externals,
            control: runner.clone(),
            models: models.clone(),
            paths: paths.clone(),
            default_model: String::new(),
            files: files::FileIndex::new(),
            user_home: config.user_home.clone(),
        });
        let listener = server::bind(&paths.socket())?;
        let stop = CancellationToken::new();
        let server = tokio::spawn(server::serve(listener, hub, rpc, stop.clone()));
        tracing::info!(socket = %paths.socket().display(), "d1vd is listening");
        Ok(Self {
            paths,
            stop,
            runner,
            supervisor,
            server,
            _lock: lock,
        })
    }

    /// Stops turns and the socket. Background tasks keep running and are picked up
    /// again by the next daemon, unless `stop_tasks` is set.
    pub async fn shutdown(self, stop_tasks: bool) {
        self.runner.interrupt_all();
        self.stop.cancel();
        let _ = self.server.await;
        self.supervisor.shutdown(stop_tasks).await;
        let _ = std::fs::remove_file(self.paths.socket());
    }
}

/// A process keeps the signal mask of the thread that started it. The macOS app starts the
/// daemon from a GCD thread, which blocks most signals, so SIGTERM and SIGINT would stay
/// pending forever and nothing could stop the daemon short of SIGKILL. `run` executes on the
/// main thread; unblocking them there is enough for the kernel to deliver them.
fn accept_stop_signals() {
    // SAFETY: plain libc calls on a local, initialized sigset.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&mut set, signal);
        }
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
    }
}

/// Holds an exclusive lock for the life of the process, so two daemons never share a root.
fn single_instance(paths: &Paths) -> anyhow::Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(paths.lock_file())?;
    // SAFETY: `file` is an open descriptor owned by this function for the whole call.
    let locked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
    if !locked {
        anyhow::bail!(
            "another d1vd is already running on {}",
            paths.root.display()
        );
    }
    Ok(file)
}

/// Runs until SIGINT or SIGTERM.
pub async fn run(config: DaemonConfig) -> anyhow::Result<()> {
    accept_stop_signals();
    let daemon = Daemon::start(config).await?;
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate.recv() => {}
    }
    daemon.shutdown(false).await;
    Ok(())
}

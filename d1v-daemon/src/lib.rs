//! The d1v local daemon. See `docs/local-daemon/ARCHITECTURE.md`.

mod acp;
mod acp_agents;
mod acp_common;
mod agent_tools;
pub mod approvals;
pub mod attachments;
mod chrome;
mod claude_code;
mod codebuddy;
mod codex;
pub mod commands;
mod copilot;
pub mod env;
pub mod external;
pub mod files;
pub mod hub;
pub mod import;
mod local_agents;
pub mod mcp;
pub mod models;
mod opencode;
mod remote;
pub mod restore;
pub mod rpc;
pub mod runner;
mod schedules;
pub mod server;
mod sys;
pub mod titles;
mod turn_files;
mod usage;
mod whole;
pub mod worktree;
mod zcode;

pub use agent_tools::{FLAG as AGENT_TOOLS_FLAG, serve as serve_agent_tools};
/// The first argument that makes `d1vd` the native messaging host of the D1V extension,
/// and what then runs it.
pub const CHROME_BRIDGE_FLAG: &str = d1v_chrome::manifest::D1VD_HOST_ARGS[0];
pub use d1v_chrome::host::serve as serve_chrome_bridge;
/// The transport clients use to reach the daemon (`connect`, the endpoint halves).
pub use d1v_core::ipc;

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
    restore::Restorer,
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
    /// No effect elsewhere: there is no sandbox on Linux or Windows yet.
    pub sandbox: bool,
    /// The user's home folder, for `~/.d1v/commands` and `~/.claude/commands`. `None`
    /// offers project commands only.
    pub user_home: Option<std::path::PathBuf>,
    /// Where deleted files go; `None` is the user's Trash.
    pub trash_dir: Option<std::path::PathBuf>,
    /// Time limits of MCP servers.
    pub mcp: mcp::McpLimits,
    /// The Cloud Computer relay; `None` is `D1V_RELAY_URL`, else D1V's own.
    pub relay_url: Option<String>,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            paths: Paths::new(Paths::default_root()),
            default_model: std::env::var("D1V_LOCAL_MODEL").unwrap_or_else(|_| "kimi-k2.6".into()),
            max_steps: 200,
            approval_timeout: Duration::from_secs(30 * 60),
            sandbox: true,
            trash_dir: None,
            #[cfg(not(windows))]
            user_home: std::env::var_os("HOME").map(std::path::PathBuf::from),
            #[cfg(windows)]
            user_home: d1v_core::home_dir(),
            mcp: mcp::McpLimits::default(),
            relay_url: None,
        }
    }
}

struct AgentEngine(Arc<Agent>, Arc<Restorer>, Arc<acp_agents::Warm>);

#[async_trait]
impl TurnEngine for AgentEngine {
    async fn run_turn(&self, session_id: &str, cancel: CancellationToken) -> TurnOutcome {
        self.0.run_turn(session_id, cancel).await
    }

    fn live_text(&self, session_id: &str) -> String {
        acp_agents::unlogged(session_id, self.0.live_text(session_id))
    }

    fn session_archived(&self, session_id: &str) {
        self.0.session_archived(session_id);
        self.2.forget(session_id);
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

    fn rewind_files(
        &self,
        session_id: &str,
        through_seq: u64,
        conversation: bool,
    ) -> d1v_core::Result<d1v_proto::SessionsRewindResult> {
        let checked = self.0.check_rewind(session_id, through_seq)?;
        self.1.run(checked, through_seq, conversation)
    }

    fn rewind_preview(
        &self,
        session_id: &str,
        through_seq: u64,
    ) -> d1v_core::Result<d1v_proto::SessionsRewindPreviewResult> {
        let checked = self.0.check_rewind(session_id, through_seq)?;
        self.1.preview(checked, through_seq)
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
    warm: Arc<acp_agents::Warm>,
    remote: Arc<remote::Remote>,
}

impl Daemon {
    /// Opens the store, repairs what a previous run left behind, and starts serving.
    pub async fn start(config: DaemonConfig) -> anyhow::Result<Self> {
        let paths = config.paths.clone();
        std::fs::create_dir_all(paths.run_dir())?;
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
        approvals.allow_browser_in(paths.root.join("chrome").join("panel"));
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
        let sink = Arc::new(TitleSink {
            inner: hub.clone(),
            titles: titles.clone(),
        });
        let agent_tools = agent_tools::AgentTools::new(&paths, store.clone(), approvals.clone());
        let warm = Arc::<acp_agents::Warm>::default();
        let services = Services {
            store: store.clone(),
            sink: sink.clone(),
            approver: approvals.clone(),
            tasks: supervisor.clone(),
            models: Arc::new(acp_agents::Routes {
                models: models.clone(),
                host: acp_agents::Host {
                    store: store.clone(),
                    sink,
                    approver: approvals.clone(),
                    conversations: paths.root.clone(),
                    warm: warm.clone(),
                    tools: agent_tools.clone(),
                },
            }),
            external: externals.clone(),
            waker: waker.clone(),
        };

        let tools_config = ToolsConfig {
            sandbox: config.sandbox,
            trash_dir: config.trash_dir.clone(),
            ..ToolsConfig::for_paths(&paths)
        };
        let restorer = Arc::new(Restorer::new(services.clone(), tools_config.trash()));
        let tools = builtin_tools(tools_config);
        let agent_config = AgentConfig {
            max_steps: config.max_steps,
            // Spec 3.11: full text of capped tool output, kept seven days.
            tool_output_dir: Some(paths.root.join("tool-output")),
            ..AgentConfig::default()
        };
        let agent = Agent::new(services.clone(), tools, agent_config);
        let mcp = mcp::Mcp::new(services.clone(), &paths, config.mcp.clone());
        agent.set_session_tools(mcp.clone());
        agent_tools.set_agent(&agent);

        // A session that was mid-turn when the daemon died is not resumed: it is marked
        // interrupted and its unfinished tool calls are closed.
        for session in sqlite.mark_interrupted_sessions()? {
            if let Err(error) = agent.repair_interrupted(&session.id) {
                tracing::warn!(session = %session.id, %error, "could not repair session");
            }
        }
        restorer.recover();
        supervisor.start().await?;

        let runner = Runner::new(
            store.clone(),
            hub.clone(),
            Arc::new(AgentEngine(agent, restorer, warm.clone())),
            Some(titles),
        );
        let _ = waker.0.set(Arc::downgrade(&runner));
        runner.resume_pending();

        let stop = CancellationToken::new();
        let schedules = schedules::Schedules::new(
            &paths,
            services.clone(),
            hub.clone(),
            approvals.clone(),
            runner.clone(),
        );

        let remote = remote::Remote::new(&paths, hub.clone(), config.relay_url.clone());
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
            mcp,
            agent_tools,
            schedules: schedules.clone(),
            remote: remote.clone(),
        });
        let listener = server::bind(&paths.endpoint())?;
        remote.start(&rpc);
        tokio::spawn(schedules.keep(stop.clone()));
        let server = tokio::spawn(server::serve(listener, hub, rpc, stop.clone()));
        tracing::info!(endpoint = %paths.endpoint().display(), "d1vd is listening");
        Ok(Self {
            paths,
            stop,
            runner,
            supervisor,
            warm,
            remote,
            server,
            _lock: lock,
        })
    }

    /// Stops turns and the endpoint. Background tasks keep running and are picked up
    /// again by the next daemon, unless `stop_tasks` is set. On Windows tasks live in
    /// job objects that close with the daemon, so they are always stopped here, gently
    /// first, rather than killed at exit.
    pub async fn shutdown(self, stop_tasks: bool) {
        let stop_tasks = stop_tasks || !d1v_tasks::TASKS_OUTLIVE_DAEMON;
        // Devices first, so nothing new arrives while turns are stopped.
        self.remote.shutdown();
        self.runner.interrupt_all();
        // A stopped turn closes its agent, and a kept agent is closed here. Either must be
        // given the time to end its commands before the runtime goes away.
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(8);
        let pause = std::time::Duration::from_millis(20);
        while self.runner.any_running() && std::time::Instant::now() < limit {
            tokio::time::sleep(pause).await;
        }
        self.warm.clear();
        while acp_agents::CLOSING.load(std::sync::atomic::Ordering::SeqCst) > 0
            && std::time::Instant::now() < limit
        {
            tokio::time::sleep(pause).await;
        }
        self.stop.cancel();
        let _ = self.server.await;
        self.supervisor.shutdown(stop_tasks).await;
        d1v_core::ipc::Listener::cleanup(&self.paths.endpoint());
    }
}

/// Holds an exclusive lock for the life of the process, so two daemons never share a root.
fn single_instance(paths: &Paths) -> anyhow::Result<std::fs::File> {
    match sys::lock_exclusive(&paths.lock_file())? {
        Some(file) => Ok(file),
        None => anyhow::bail!(
            "another d1vd is already running on {}",
            paths.root.display()
        ),
    }
}

/// Asks the daemon on `paths` to stop, for a client that cannot signal it (Windows, a
/// daemon started without a console). `Ok(false)` when none is running there. On Unix
/// send SIGTERM to the pid `hello` reports instead.
pub fn request_stop(paths: &Paths) -> anyhow::Result<bool> {
    #[cfg(windows)]
    return Ok(d1v_core::ipc::request_stop(&paths.stop_event())?);
    #[cfg(not(windows))]
    {
        let _ = paths;
        anyhow::bail!("on this system, stop d1vd with SIGTERM")
    }
}

/// Runs until SIGINT or SIGTERM; on Windows until Ctrl+C, Ctrl+Break, the console
/// closes, the user logs off, the system shuts down, or [`request_stop`].
pub async fn run(config: DaemonConfig) -> anyhow::Result<()> {
    sys::prepare_process();
    // Windows: the stop event exists before the pipe, so a stop request sent as soon
    // as the pipe appears is not lost. Unix: likewise for SIGTERM and the socket.
    let mut stop = sys::StopRequests::new(&config.paths)?;
    let daemon = Daemon::start(config).await?;
    stop.wait().await;
    daemon.shutdown(false).await;
    Ok(())
}

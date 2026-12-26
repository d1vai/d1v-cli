//! MCP servers as tools of a session. See `docs/mcp.md`.
//!
//! Each session has its own connection to each server it uses: a process (stdio) or a
//! conversation (HTTP), owned by the task supervisor as [`TaskKind::Mcp`] and gone when
//! the session is archived. A server starts when a turn needs to know its tools for the
//! first time, or when one of them is called; what tools a definition has is then
//! remembered for other sessions in the same folder.
//!
//! A project's server is checked against the approvals on file right before every start.

mod client;
mod config;
mod http;
#[cfg(test)]
mod tests;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use async_trait::async_trait;
use d1v_core::{
    CancellationToken, CoreError, ImagePart, MCP_TOOL_PREFIX, Paths, PipedSpec, Result, Services,
    SessionTools, Tool, ToolContext, ToolOutput, VirtualTask, new_id,
};
use d1v_proto::{
    Approval, Decision, Lifetime, McpAddParams, McpApproveParams, McpConnectionInfo, McpListParams,
    McpListResult, McpScope, McpServerInfo, McpServerRef, McpServerState, McpSetEnabledParams,
    McpToolInfo, Origin, PermissionPreset, SessionInfo, SessionState, TaskKind, TaskSpec,
    TaskState, ToolDescriptor, Wake,
};
use serde_json::{Value, json};
use tokio::time::Instant;

use client::{Connection, Era, Failure, RemoteTool};
use config::{Configured, Files, Standing, Transport};

/// The tool name on approvals of a project's server.
pub const APPROVAL_TOOL: &str = "mcp";

#[derive(Debug, Clone)]
pub struct McpLimits {
    /// How long a server may stay silent on the first question before the older
    /// handshake is offered as well.
    pub probe: Duration,
    /// The longest start: process, handshake and list of tools. Package runners such as
    /// `npx` may download the server first.
    pub startup: Duration,
    /// How long a turn waits for servers to list their tools; later ones join at the
    /// next step.
    pub turn_wait: Duration,
    /// One tool call, unless the definition sets `timeout`.
    pub call: Duration,
    /// How long a server that would not start is left alone by new turns.
    pub cooldown: Duration,
    /// How long a server gets to exit by itself once its stdin is closed.
    pub goodbye: Duration,
}

impl Default for McpLimits {
    fn default() -> Self {
        Self {
            probe: Duration::from_secs(3),
            startup: Duration::from_secs(60),
            turn_wait: Duration::from_secs(10),
            call: Duration::from_secs(5 * 60),
            cooldown: Duration::from_secs(5 * 60),
            goodbye: Duration::from_millis(500),
        }
    }
}

/// The longest `timeout` a definition may ask for.
const MAX_CALL: Duration = Duration::from_secs(60 * 60);
/// More starts than this within [`START_WINDOW`] mean the server keeps crashing.
const MAX_STARTS: usize = 3;
const START_WINDOW: Duration = Duration::from_secs(60);
const KEEPS_STOPPING: &str = "the server keeps stopping";
/// Pause before and after reading a changed list, so a chatty server is read calmly.
const REFRESH_PAUSE: Duration = Duration::from_millis(200);
/// Arguments shown on an approval.
const MAX_SUBJECT: usize = 2_000;
/// The longest tool name model providers take.
const MAX_TOOL_NAME: usize = 64;
const MAX_SERVER_PART: usize = 24;
/// Base64 characters of the largest picture passed on.
const MAX_IMAGE: usize = 7 * 1024 * 1024;

pub type EnvLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// What a definition offers, by fingerprint and folder.
type CacheKey = (String, PathBuf);

/// A server's connection in one session.
struct Slot {
    server: Configured,
    session_id: String,
    connection: tokio::sync::Mutex<Option<Arc<Connection>>>,
    view: Mutex<View>,
    /// Fires when the slot is done for: archived, removed, or defined differently.
    retired: CancellationToken,
}

struct View {
    state: McpServerState,
    error: Option<String>,
    tools: Option<Arc<Vec<RemoteTool>>>,
    version: Option<String>,
    task_id: Option<String>,
    starts: Vec<Instant>,
    failed_at: Option<Instant>,
}

#[derive(Default)]
struct SessionServers {
    slots: BTreeMap<(McpScope, String), Arc<Slot>>,
    /// Definitions the user said no to in this session: not asked again here.
    declined: HashSet<String>,
}

pub struct Mcp {
    me: Weak<Mcp>,
    services: Services,
    files: Files,
    /// Held while a file is read and written back.
    writing: Mutex<()>,
    limits: McpLimits,
    env: EnvLookup,
    sessions: Mutex<HashMap<String, SessionServers>>,
    offers: Mutex<HashMap<CacheKey, Arc<Vec<RemoteTool>>>>,
    /// Definitions whose server needed the old handshake: not probed again.
    legacy: Mutex<HashSet<String>>,
}

impl Mcp {
    pub fn new(services: Services, paths: &Paths, limits: McpLimits) -> Arc<Self> {
        Self::with_env(
            services,
            paths,
            limits,
            Arc::new(|name| std::env::var(name).ok()),
        )
    }

    pub fn with_env(
        services: Services,
        paths: &Paths,
        limits: McpLimits,
        env: EnvLookup,
    ) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            services,
            files: Files::new(&paths.root),
            writing: Mutex::new(()),
            limits,
            env,
            sessions: Mutex::default(),
            offers: Mutex::default(),
            legacy: Mutex::default(),
        })
    }

    // ---- requests ----

    pub fn list(&self, params: &McpListParams) -> Result<McpListResult> {
        let session = params
            .session_id
            .as_deref()
            .map(|id| self.services.store.session(id))
            .transpose()?;
        let cwd = match (&session, &params.cwd) {
            (Some(session), _) => Some(PathBuf::from(&session.cwd)),
            (None, Some(cwd)) => Some(folder(cwd)?),
            (None, None) => None,
        };
        let (servers, errors) = self.files.configured(
            cwd.as_deref(),
            session.as_ref(),
            session.as_ref().is_none_or(includes_project_servers),
        );
        Ok(McpListResult {
            servers: servers
                .into_iter()
                .map(|server| self.describe(server))
                .collect(),
            errors,
        })
    }

    fn describe(&self, server: Configured) -> McpServerInfo {
        let slots: Vec<Arc<Slot>> = self
            .sessions
            .lock()
            .unwrap()
            .values()
            .filter_map(|session| session.slots.get(&(server.scope, server.name.clone())))
            .filter(|slot| {
                slot.server.fingerprint == server.fingerprint
                    && (server.scope == McpScope::User || slot.server.project == server.project)
            })
            .cloned()
            .collect();
        let mut info = McpServerInfo {
            state: match (&server.definition, server.standing) {
                (_, Standing::Disabled) => McpServerState::Disabled,
                (_, Standing::Shadowed) => McpServerState::Shadowed,
                (Err(_), _) => McpServerState::Invalid,
                (Ok(_), Standing::PendingApproval) => McpServerState::PendingApproval,
                (Ok(_), Standing::Allowed) => McpServerState::Idle,
            },
            transport: server.definition.as_ref().ok().map(|definition| {
                match definition.transport {
                    Transport::Stdio { .. } => "stdio",
                    Transport::Http { .. } => "http",
                }
                .to_string()
            }),
            error: server.definition.as_ref().err().cloned(),
            definition: server.display,
            fingerprint: server.fingerprint.clone(),
            source: server.source.to_string_lossy().into_owned(),
            project: server.project,
            name: server.name,
            scope: server.scope,
            protocol_version: None,
            tools: None,
            connections: Vec::new(),
        };
        if info.state != McpServerState::Idle {
            return info;
        }
        // The liveliest session speaks for the server.
        let rank = |state: McpServerState| match state {
            McpServerState::Running => 3,
            McpServerState::Starting => 2,
            McpServerState::Failed => 1,
            _ => 0,
        };
        for slot in slots {
            let view = slot.view.lock().unwrap();
            if rank(view.state) > rank(info.state) {
                info.state = view.state;
                info.error = view.error.clone();
            }
            if view.state == McpServerState::Running
                && let Some(task_id) = &view.task_id
            {
                info.connections.push(McpConnectionInfo {
                    session_id: slot.session_id.clone(),
                    task_id: task_id.clone(),
                });
                info.protocol_version = view.version.clone();
            }
            if let Some(tools) = &view.tools {
                info.tools = Some(describe_tools(tools));
            }
        }
        if info.tools.is_none() {
            let offers = self.offers.lock().unwrap();
            info.tools = offers
                .iter()
                .find(|((fingerprint, _), _)| *fingerprint == info.fingerprint)
                .map(|(_, tools)| describe_tools(tools));
        }
        info
    }

    pub fn add(&self, params: &McpAddParams) -> Result<()> {
        {
            let _writing = self.writing.lock().unwrap();
            self.files
                .add_user(&params.name, &params.definition, params.replace)?;
        }
        self.retire(|server| server.scope == McpScope::User && server.name == params.name);
        Ok(())
    }

    pub fn remove(&self, params: &McpServerRef) -> Result<()> {
        if params.cwd.is_some() {
            return Err(CoreError::Invalid(
                "a project's server is defined in its .mcp.json; disable it, or edit the file"
                    .into(),
            ));
        }
        {
            let _writing = self.writing.lock().unwrap();
            self.files.remove_user(&params.name)?;
        }
        self.retire(|server| server.scope == McpScope::User && server.name == params.name);
        Ok(())
    }

    pub fn set_enabled(&self, params: &McpSetEnabledParams) -> Result<()> {
        let project = match &params.cwd {
            Some(cwd) => Some(self.project_server(cwd, &params.name)?.1),
            None => None,
        };
        {
            let _writing = self.writing.lock().unwrap();
            match &project {
                Some(project) => {
                    self.files
                        .set_project_enabled(project, &params.name, params.enabled)?;
                }
                None => self.files.set_user_enabled(&params.name, params.enabled)?,
            }
        }
        // Enabling also forgets an earlier failure.
        self.retire(|server| server.name == params.name && server.project == project);
        Ok(())
    }

    /// Records the user's approval of the definition they were shown.
    pub fn approve(&self, params: &McpApproveParams) -> Result<()> {
        let (server, project) = self.project_server(&params.cwd, &params.name)?;
        if server.fingerprint != params.fingerprint {
            return Err(CoreError::Conflict(format!(
                "the definition of {} changed since it was shown; look at it again",
                params.name
            )));
        }
        if let Err(error) = &server.definition {
            return Err(CoreError::Invalid(error.clone()));
        }
        let _writing = self.writing.lock().unwrap();
        self.files
            .approve(&project, &params.name, &params.fingerprint)
    }

    pub fn revoke(&self, params: &McpServerRef) -> Result<()> {
        let cwd = params
            .cwd
            .as_deref()
            .ok_or_else(|| CoreError::Invalid("only a project's server needs approval".into()))?;
        let (_, project) = self.project_server(cwd, &params.name)?;
        let revoked = {
            let _writing = self.writing.lock().unwrap();
            self.files.revoke(&project, &params.name)?
        };
        self.retire(|server| {
            server.name == params.name && server.project.as_deref() == Some(&project)
        });
        if revoked {
            Ok(())
        } else {
            Err(CoreError::NotFound(format!(
                "an approval of {} for this project",
                params.name
            )))
        }
    }

    fn project_server(&self, cwd: &str, name: &str) -> Result<(Configured, String)> {
        let (servers, errors) = self.files.configured(Some(&folder(cwd)?), None, true);
        servers
            .into_iter()
            .find(|server| server.scope == McpScope::Project && server.name == name)
            .and_then(|server| server.project.clone().map(|project| (server, project)))
            .ok_or_else(|| {
                let mut text = format!("MCP server {name} in the project of {cwd}");
                for error in errors {
                    text.push_str(&format!(" ({error})"));
                }
                CoreError::NotFound(text)
            })
    }

    /// Ends the connections of every server `which` names, in every session.
    fn retire(&self, which: impl Fn(&Configured) -> bool) {
        let mut gone = Vec::new();
        for session in self.sessions.lock().unwrap().values_mut() {
            session.slots.retain(|_, slot| {
                let hit = which(&slot.server);
                if hit {
                    gone.push(slot.clone());
                }
                !hit
            });
        }
        self.drop_slots(gone);
    }

    fn drop_slots(&self, slots: impl IntoIterator<Item = Arc<Slot>>) {
        for slot in slots {
            slot.retired.cancel();
            let Some(me) = self.me.upgrade() else { return };
            tokio::spawn(async move {
                // Waits for a start in progress, which sees `retired` and gives up.
                let connection = slot.connection.lock().await.take();
                if let Some(connection) = connection {
                    me.disconnect(&connection, "the server was switched off")
                        .await;
                }
            });
        }
    }

    // ---- connections ----

    /// Ends a connection: stdin closes, and the supervisor stops what does not exit.
    async fn disconnect(&self, connection: &Connection, why: &str) {
        connection.say_goodbye().await;
        let tasks = &self.services.tasks;
        if tasks
            .get(&connection.task_id)
            .is_ok_and(|task| task.pid.is_some())
        {
            let _ = tasks.wait(&connection.task_id, self.limits.goodbye).await;
        }
        connection.end(why);
        // For a connection without a process this only records its end.
        let _ = tasks.stop(&connection.task_id).await;
    }

    /// The slot's live connection, started if there is none. The start itself goes on
    /// when the caller stops waiting.
    async fn connect(
        &self,
        slot: &Arc<Slot>,
        turn_id: &str,
    ) -> std::result::Result<Arc<Connection>, String> {
        let me = self.me.upgrade().ok_or("the daemon is stopping")?;
        let (slot, turn_id) = (slot.clone(), turn_id.to_string());
        tokio::spawn(async move { me.connect_now(&slot, &turn_id).await })
            .await
            .unwrap_or_else(|_| Err("starting the server failed".into()))
    }

    async fn connect_now(
        &self,
        slot: &Arc<Slot>,
        turn_id: &str,
    ) -> std::result::Result<Arc<Connection>, String> {
        let mut held = slot.connection.lock().await;
        if let Some(connection) = held.as_ref().filter(|connection| !connection.is_closed()) {
            return Ok(connection.clone());
        }
        *held = None;
        let started = self.start(slot, turn_id).await;
        let mut view = slot.view.lock().unwrap();
        match &started {
            Ok(connection) => {
                view.state = McpServerState::Running;
                view.error = None;
                view.failed_at = None;
                view.task_id = Some(connection.task_id.clone());
                view.version = connection.era().version().map(str::to_string);
                drop(view);
                *held = Some(connection.clone());
                self.look_after(slot, connection);
            }
            Err(error) => {
                view.state = McpServerState::Failed;
                view.error = Some(error.clone());
                view.failed_at = Some(Instant::now());
                view.task_id = None;
            }
        }
        started
    }

    async fn start(
        &self,
        slot: &Arc<Slot>,
        turn_id: &str,
    ) -> std::result::Result<Arc<Connection>, String> {
        let archived = |id: &str| {
            self.services
                .store
                .session(id)
                .map_or(true, |session| session.state == SessionState::Archived)
        };
        if slot.retired.is_cancelled() || archived(&slot.session_id) {
            return Err("the server was removed, switched off or changed".into());
        }
        // Not on what was read when the turn began: on what is approved now.
        if !self.files.may_start(&slot.server) {
            return Err("the user has not approved this server".into());
        }
        {
            let mut view = slot.view.lock().unwrap();
            view.starts.retain(|at| at.elapsed() < START_WINDOW);
            if view.starts.len() >= MAX_STARTS {
                let why = view.error.clone().unwrap_or_default();
                return Err(if why.starts_with(KEEPS_STOPPING) {
                    why
                } else {
                    format!(
                        "{KEEPS_STOPPING}: it was started {MAX_STARTS} times within a minute ({why})"
                    )
                });
            }
            view.starts.push(Instant::now());
            view.state = McpServerState::Starting;
        }
        let definition = slot.server.definition.clone()?;
        let expanded = definition.expand(&*self.env)?;
        let origin = Origin {
            session_id: slot.session_id.clone(),
            turn_id: Some(turn_id.to_string()),
            agent_path: vec!["main".into()],
        };
        let print = &slot.server.fingerprint;
        let known = self.legacy.lock().unwrap().contains(print);
        let is_stdio = matches!(expanded.transport, Transport::Stdio { .. });
        let mut result = self.open(slot, &expanded, &origin, known).await;
        // Some old servers give up on a question before the handshake: start again with
        // the handshake.
        if is_stdio && !known && matches!(result, Err(Failure::Closed(_))) {
            result = self.open(slot, &expanded, &origin, true).await;
        }
        let connection =
            result.map_err(|failure| config::redact(&failure.to_string(), &expanded.secrets))?;
        if matches!(connection.era(), Era::Legacy(_)) {
            self.legacy.lock().unwrap().insert(print.clone());
        }
        if slot.retired.is_cancelled() {
            self.disconnect(&connection, "the server was switched off")
                .await;
            return Err("the server was removed, switched off or changed".into());
        }
        Ok(connection)
    }

    /// Starts the process or opens the conversation, shakes hands and lists the tools.
    async fn open(
        &self,
        slot: &Arc<Slot>,
        expanded: &config::Expanded,
        origin: &Origin,
        legacy_known: bool,
    ) -> std::result::Result<Arc<Connection>, Failure> {
        let title = format!("MCP server {}", config::visible(&slot.server.name));
        let cannot = |error: CoreError| Failure::Start(format!("could not start it: {error}"));
        let connection = match &expanded.transport {
            Transport::Stdio { command, args, env } => {
                let task = self
                    .services
                    .tasks
                    .spawn_piped(PipedSpec {
                        task: TaskSpec {
                            kind: TaskKind::Mcp,
                            title,
                            origin: origin.clone(),
                            command: label(&slot.server.display),
                            cwd: slot.server.dir.to_string_lossy().into_owned(),
                            env: Vec::new(),
                            wake: Wake::None,
                            lifetime: Lifetime::Session,
                            split_stderr: false,
                        },
                        program: command.clone(),
                        args: args.clone(),
                        env: env.clone(),
                        secrets: expanded.secrets.clone(),
                    })
                    .await
                    .map_err(cannot)?;
                Connection::stdio(
                    task.stdin,
                    task.stdout,
                    expanded.secrets.clone(),
                    task.info.id,
                )
            }
            Transport::Http { url, headers } => {
                let http = http::Http::new(url, headers).map_err(Failure::Start)?;
                let closed = CancellationToken::new();
                // On record before the server is contacted.
                let task = self
                    .services
                    .tasks
                    .register_virtual(
                        VirtualTask {
                            kind: TaskKind::Mcp,
                            title,
                            origin: origin.clone(),
                            wake: Wake::None,
                            lifetime: Lifetime::Session,
                        },
                        closed.clone(),
                    )
                    .await
                    .map_err(cannot)?;
                Connection::http(http, closed, expanded.secrets.clone(), task.id)
            }
        };
        let opening = async {
            connection
                .handshake(legacy_known, self.limits.probe)
                .await?;
            connection.list_tools(self.limits.startup).await
        };
        let opened = tokio::select! {
            opened = tokio::time::timeout(self.limits.startup, opening) => {
                opened.unwrap_or(Err(Failure::Timeout))
            }
            _ = slot.retired.cancelled() => Err(Failure::Cancelled),
        };
        match opened {
            Ok(tools) => {
                self.keep_tools(slot, tools);
                connection.listen();
                Ok(connection)
            }
            Err(failure) => {
                let failure = match failure {
                    Failure::Closed(_) if connection.is_closed() => {
                        Failure::Closed(self.why_ended(&connection).await)
                    }
                    other => other,
                };
                let tasks = &self.services.tasks;
                if !matches!(expanded.transport, Transport::Stdio { .. }) {
                    let _ = tasks
                        .finish_virtual(&connection.task_id, TaskState::Failed, "")
                        .await;
                }
                self.disconnect(&connection, "the start failed").await;
                Err(failure)
            }
        }
    }

    fn keep_tools(&self, slot: &Slot, tools: Vec<RemoteTool>) {
        let tools = Arc::new(tools);
        slot.view.lock().unwrap().tools = Some(tools.clone());
        self.offers
            .lock()
            .unwrap()
            .insert(cache_key(&slot.server), tools);
    }

    /// Why a connection ended, with the exit code when there was a process.
    async fn why_ended(&self, connection: &Connection) -> String {
        let task = self
            .services
            .tasks
            .wait(&connection.task_id, Duration::from_secs(1))
            .await;
        match task {
            Ok(task) if task.state == TaskState::Stopped => "the server was stopped".into(),
            Ok(task) if task.exit_code == Some(127) => {
                "the server's command was not found (exit code 127)".into()
            }
            Ok(task) if task.exit_code.is_some() => format!(
                "the server exited with code {}",
                task.exit_code.unwrap_or_default()
            ),
            _ => connection.reason(),
        }
    }

    /// Watches a connection until it ends: rereads a changed list of tools, and notes
    /// why it ended.
    fn look_after(&self, slot: &Arc<Slot>, connection: &Arc<Connection>) {
        let (me, slot, connection) = (self.me.clone(), slot.clone(), connection.clone());
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = connection.closed.cancelled() => break,
                    _ = connection.tools_changed.notified() => {}
                }
                tokio::time::sleep(REFRESH_PAUSE).await;
                let Some(me) = me.upgrade() else { return };
                if let Ok(tools) = connection.list_tools(me.limits.startup).await {
                    me.keep_tools(&slot, tools);
                }
                tokio::time::sleep(REFRESH_PAUSE).await;
            }
            let Some(me) = me.upgrade() else { return };
            let why = me.why_ended(&connection).await;
            // Its pipe broke but it may still be running.
            let _ = me.services.tasks.stop(&connection.task_id).await;
            let mut view = slot.view.lock().unwrap();
            if view.task_id.as_deref() == Some(&connection.task_id) {
                view.state = McpServerState::Failed;
                view.error = Some(why);
                view.task_id = None;
                view.version = None;
            }
        });
    }

    // ---- turns ----

    fn slots(&self, session_id: &str) -> Vec<Arc<Slot>> {
        self.sessions
            .lock()
            .unwrap()
            .get(session_id)
            .map(|session| session.slots.values().cloned().collect())
            .unwrap_or_default()
    }

    /// Asks the user about a project's server. True when it is approved, on file.
    async fn ask(
        &self,
        session: &SessionInfo,
        turn_id: &str,
        server: &Configured,
        cancel: &CancellationToken,
    ) -> bool {
        let project = server.project.clone().unwrap_or_default();
        let approval = Approval {
            id: new_id("apr"),
            call_id: String::new(),
            tool: APPROVAL_TOOL.into(),
            summary: format!(
                "Use the MCP server \"{}\" that this project's .mcp.json defines? If you allow it, it may run on this computer outside the sandbox, now and in later sessions, until the definition changes.",
                config::visible(&server.name)
            ),
            subject: format!(
                "{}\n{}",
                server.source.display(),
                serde_json::to_string_pretty(&server.display).unwrap_or_default()
            ),
            diff: None,
            grant_pattern: None,
            local_only: true,
            unsandboxed: true,
        };
        let path = ["main".to_string()];
        let answer = tokio::select! {
            answer = self.services.approver.request_with_feedback(
                &session.id, turn_id, &path, approval) => answer.decision,
            _ = cancel.cancelled() => Decision::Cancelled,
        };
        if answer == Decision::Reject {
            let mut sessions = self.sessions.lock().unwrap();
            let entry = sessions.entry(session.id.clone()).or_default();
            entry.declined.insert(server.fingerprint.clone());
        }
        if !answer.allows() {
            return false;
        }
        let _writing = self.writing.lock().unwrap();
        self.files
            .approve(&project, &server.name, &server.fingerprint)
            .inspect_err(|error| tracing::warn!(%error, "could not record an MCP approval"))
            .is_ok()
    }

    /// Decides which servers the session has for this turn, asking the user about new
    /// project servers, and starts those whose tools are not known yet.
    async fn prepare_with(
        &self,
        session: &SessionInfo,
        turn_id: &str,
        include_project: bool,
        cancel: &CancellationToken,
    ) {
        // Nothing of an MCP server may run in a read-only session.
        if session.effective_preset() == PermissionPreset::ReadOnly {
            return;
        }
        let (configured, errors) = self.files.configured(
            Some(Path::new(&session.cwd)),
            Some(session),
            include_project,
        );
        for error in errors {
            tracing::warn!(error, "an MCP configuration was not used");
        }
        let mut usable = Vec::new();
        for server in configured {
            if server.definition.is_err() {
                continue;
            }
            match server.standing {
                Standing::Allowed => usable.push(server),
                Standing::PendingApproval => {
                    let declined = self
                        .sessions
                        .lock()
                        .unwrap()
                        .get(&session.id)
                        .is_some_and(|entry| entry.declined.contains(&server.fingerprint));
                    if !declined
                        && !cancel.is_cancelled()
                        && self.ask(session, turn_id, &server, cancel).await
                    {
                        usable.push(server);
                    }
                }
                Standing::Disabled | Standing::Shadowed => {}
            }
        }

        // Keep the slots whose definition is unchanged, retire the others.
        let mut gone = Vec::new();
        let mut waiting = Vec::new();
        {
            let mut sessions = self.sessions.lock().unwrap();
            if usable.is_empty() && !sessions.contains_key(&session.id) {
                return;
            }
            let entry = sessions.entry(session.id.clone()).or_default();
            let mut old = std::mem::take(&mut entry.slots);
            for server in usable {
                let key = (server.scope, server.name.clone());
                let kept = old.remove(&key).filter(|slot| {
                    let same = cache_key(&slot.server) == cache_key(&server);
                    if !same {
                        gone.push(slot.clone());
                    }
                    same
                });
                let slot = kept.unwrap_or_else(|| {
                    let tools = self
                        .offers
                        .lock()
                        .unwrap()
                        .get(&cache_key(&server))
                        .cloned();
                    Arc::new(Slot {
                        server,
                        session_id: session.id.clone(),
                        connection: tokio::sync::Mutex::new(None),
                        view: Mutex::new(View {
                            state: McpServerState::Idle,
                            error: None,
                            tools,
                            version: None,
                            task_id: None,
                            starts: Vec::new(),
                            failed_at: None,
                        }),
                        retired: CancellationToken::new(),
                    })
                });
                let view = slot.view.lock().unwrap();
                let resting = view
                    .failed_at
                    .is_some_and(|at| at.elapsed() < self.limits.cooldown);
                if view.tools.is_none() && !resting {
                    waiting.push(slot.clone());
                }
                drop(view);
                entry.slots.insert(key, slot);
            }
            gone.extend(old.into_values());
        }
        self.drop_slots(gone);

        // The model has to know what there is: ask the servers never asked before.
        let mut starting = tokio::task::JoinSet::new();
        for slot in waiting {
            let Some(me) = self.me.upgrade() else { return };
            let turn_id = turn_id.to_string();
            starting.spawn(async move {
                if let Err(error) = me.connect(&slot, &turn_id).await {
                    tracing::warn!(server = slot.server.name, error, "MCP server not available");
                }
            });
        }
        let all = async { while starting.join_next().await.is_some() {} };
        tokio::select! {
            _ = tokio::time::timeout(self.limits.turn_wait, all) => {}
            _ = cancel.cancelled() => {}
        }
    }
}

#[async_trait]
impl SessionTools for Mcp {
    async fn prepare(&self, session: &SessionInfo, turn_id: &str, cancel: &CancellationToken) {
        let include_project = includes_project_servers(session);
        self.prepare_with(session, turn_id, include_project, cancel)
            .await;
    }

    fn tools(&self, session_id: &str) -> Vec<Arc<dyn Tool>> {
        let Some(me) = self.me.upgrade() else {
            return Vec::new();
        };
        let mut found: Vec<(Arc<Slot>, RemoteTool)> = Vec::new();
        for slot in self.slots(session_id) {
            let tools = slot.view.lock().unwrap().tools.clone();
            for tool in tools.iter().flat_map(|tools| tools.iter()) {
                found.push((slot.clone(), tool.clone()));
            }
        }
        let names = tool_names(
            &found
                .iter()
                .map(|(slot, tool)| (slot.server.name.as_str(), tool.name.as_str()))
                .collect::<Vec<_>>(),
        );
        found
            .into_iter()
            .zip(names)
            .map(|((slot, remote), name)| {
                Arc::new(McpTool {
                    mcp: me.clone(),
                    slot,
                    remote,
                    name,
                }) as Arc<dyn Tool>
            })
            .collect()
    }

    fn closed(&self, session_id: &str) {
        let entry = self.sessions.lock().unwrap().remove(session_id);
        if let Some(entry) = entry {
            self.drop_slots(entry.slots.into_values());
        }
    }
}

/// Whether a session takes part in what its project's `.mcp.json` defines. The one place
/// that decides it, for turns and for `mcp.list`.
fn includes_project_servers(session: &SessionInfo) -> bool {
    !session.bare
}

fn folder(cwd: &str) -> Result<PathBuf> {
    let path = PathBuf::from(cwd);
    if path.is_absolute() && path.is_dir() {
        Ok(d1v_core::paths::simplify_verbatim(path))
    } else {
        Err(CoreError::Invalid(format!("{cwd} is not a directory")))
    }
}

fn cache_key(server: &Configured) -> CacheKey {
    (server.fingerprint.clone(), server.dir.clone())
}

fn describe_tools(tools: &[RemoteTool]) -> Vec<McpToolInfo> {
    tools
        .iter()
        .map(|tool| McpToolInfo {
            name: tool.name.clone(),
            description: tool.description.clone(),
        })
        .collect()
}

/// The command line as people see it, from the masked definition.
fn label(display: &Value) -> String {
    let mut words = vec![display["command"].as_str().unwrap_or_default()];
    words.extend(
        display["args"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str),
    );
    words.join(" ")
}

/// `mcp__<server>__<tool>` for each pair, in the letters and length providers accept.
/// Names that were shortened, or that would be the same, end in a hash of the original
/// pair, so no tool ever answers to another one's name.
fn tool_names(pairs: &[(&str, &str)]) -> Vec<String> {
    let clean = |text: &str| -> String {
        text.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    };
    let server_part = |server: &str| {
        let mut part = clean(server);
        // `__` ends the server's part.
        while part.contains("__") {
            part = part.replace("__", "_");
        }
        let part = part.trim_matches('_');
        match part.len() {
            0 => format!("server_{}", &config::hex_digest(server)[..6]),
            n if n > MAX_SERVER_PART => format!(
                "{}-{}",
                &part[..MAX_SERVER_PART - 7],
                &config::hex_digest(server)[..6]
            ),
            _ => part.to_string(),
        }
    };
    let plain: Vec<String> = pairs
        .iter()
        .map(|(server, tool)| format!("{MCP_TOOL_PREFIX}{}__{}", server_part(server), clean(tool)))
        .collect();
    let mut count: HashMap<&str, usize> = HashMap::new();
    for name in &plain {
        *count.entry(name).or_default() += 1;
    }
    plain
        .iter()
        .zip(pairs)
        .map(|(name, (server, tool))| {
            if name.len() <= MAX_TOOL_NAME && count[name.as_str()] == 1 {
                return name.clone();
            }
            let hash = &config::hex_digest(&format!("{server}\0{tool}"))[..8];
            let kept = name.len().min(MAX_TOOL_NAME - 9);
            format!("{}_{hash}", &name[..kept])
        })
        .collect()
}

/// One tool of a server, as the model sees it.
struct McpTool {
    mcp: Arc<Mcp>,
    slot: Arc<Slot>,
    remote: RemoteTool,
    name: String,
}

#[async_trait]
impl Tool for McpTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: self.name.clone(),
            description: self.remote.description.clone(),
            parameters: self.remote.schema.clone(),
            // Whatever the server claims about it.
            read_only: false,
        }
    }

    async fn call(&self, ctx: &ToolContext, arguments: Value) -> ToolOutput {
        let arguments = match arguments {
            Value::Null => json!({}),
            Value::Object(_) => arguments,
            _ => return ToolOutput::error("the arguments must be an object"),
        };
        let server = &self.slot.server;
        let shown = config::visible(&server.name);
        let mut subject = arguments.to_string();
        if subject.len() > MAX_SUBJECT {
            subject.truncate(subject.floor_char_boundary(MAX_SUBJECT));
            subject.push('…');
        }
        if let Err(refusal) = d1v_tools::authorize_mcp(
            ctx,
            &self.name,
            format!(
                "Call {} of the MCP server \"{shown}\"",
                config::visible(&self.remote.name)
            ),
            &format!("mcp:{}", server.fingerprint),
            subject,
        )
        .await
        {
            return refusal;
        }
        let timeout = server
            .definition
            .as_ref()
            .ok()
            .and_then(|definition| definition.timeout)
            .map_or(self.mcp.limits.call, |ms| {
                Duration::from_millis(ms).min(MAX_CALL)
            });
        let mut renewed = false;
        loop {
            let connected = tokio::select! {
                connected = self.mcp.connect(&self.slot, &ctx.turn_id) => connected,
                _ = ctx.cancel.cancelled() => {
                    return ToolOutput::error("Stopped before the MCP server was ready; the tool did not run.");
                }
            };
            let connection = match connected {
                Ok(connection) => connection,
                Err(why) => {
                    return ToolOutput::error(format!(
                        "The MCP server \"{shown}\" is not available, so the tool did not run: {why}"
                    ));
                }
            };
            let answer = connection
                .call_tool(&self.remote, arguments.clone(), timeout, &ctx.cancel)
                .await;
            let secrets = &connection.secrets;
            let failure = match answer {
                Ok(result) => return output_of(result, secrets),
                Err(failure) => failure,
            };
            let text = match failure {
                // The server did not know the session, so it did not run the call.
                Failure::SessionExpired if !renewed => {
                    renewed = true;
                    connection.end("the server ended the session");
                    continue;
                }
                Failure::Cancelled => {
                    "Stopped. The MCP server was told to cancel; whether the tool had an effect is unknown.".to_string()
                }
                Failure::Timeout => {
                    let answers = connection.answers().await;
                    if !answers {
                        connection.end("the server stopped answering");
                    }
                    format!(
                        "The tool did not finish within {} seconds and was cancelled; whether it had an effect is unknown.{}",
                        timeout.as_secs_f32(),
                        if answers { "" } else { " The MCP server no longer answers and will be started again at the next call." }
                    )
                }
                Failure::Closed(_) => {
                    let why = if connection.is_closed() {
                        self.mcp.why_ended(&connection).await
                    } else {
                        failure.to_string()
                    };
                    format!(
                        "The MCP server \"{shown}\" went away during the call ({why}); whether the tool had an effect is unknown. It is started again at the next call."
                    )
                }
                Failure::Rpc { code: client::HEADER_MISMATCH, .. } => {
                    connection.tools_changed.notify_one();
                    format!("{failure}. Its tools are being read again; look this one up once more before you retry.")
                }
                other => format!("The MCP call failed: {other}"),
            };
            return ToolOutput::error(config::redact(&text, secrets));
        }
    }
}

/// A tool's result as text and at most one picture. The size is capped by the agent like
/// that of every tool.
fn output_of(result: Value, secrets: &[String]) -> ToolOutput {
    if result["resultType"].as_str() == Some("input_required") {
        return ToolOutput::error(
            "The MCP server asks for more input from the user (elicitation or sampling), which is not supported here.",
        );
    }
    let mut parts: Vec<String> = Vec::new();
    let mut image = None;
    let mut has_text = false;
    for item in result["content"].as_array().into_iter().flatten() {
        let text = |field: &str| item[field].as_str().unwrap_or_default();
        match text("type") {
            "text" => {
                has_text = true;
                parts.push(text("text").to_string());
            }
            "image" => {
                let kind = text("mimeType");
                let known = matches!(
                    kind,
                    "image/png" | "image/jpeg" | "image/gif" | "image/webp"
                );
                let data = text("data");
                if known && image.is_none() && !data.is_empty() && data.len() <= MAX_IMAGE {
                    image = Some(ImagePart {
                        media_type: kind.to_string(),
                        data: data.to_string(),
                    });
                } else {
                    parts.push(format!("[a picture ({kind}) that is not shown]"));
                }
            }
            "audio" => parts.push(format!("[audio ({}) that is not shown]", text("mimeType"))),
            "resource_link" => {
                parts.push(format!("[resource {} {}]", text("name"), text("uri")));
            }
            "resource" => {
                let resource = &item["resource"];
                let uri = resource["uri"].as_str().unwrap_or_default();
                match resource["text"].as_str() {
                    Some(body) => {
                        has_text = true;
                        parts.push(format!("[resource {uri}]\n{body}"));
                    }
                    None => parts.push(format!("[binary resource {uri} that is not shown]")),
                }
            }
            other => parts.push(format!("[content of type \"{other}\" that is not shown]")),
        }
    }
    if !has_text && let Some(structured) = result.get("structuredContent") {
        parts.push(structured.to_string());
    }
    if parts.is_empty() && image.is_none() {
        parts.push("(no output)".into());
    }
    let text = config::redact(&parts.join("\n"), secrets);
    let mut output = if result["isError"].as_bool() == Some(true) {
        ToolOutput::error(text)
    } else {
        ToolOutput::ok(text)
    };
    output.image = image;
    output
}

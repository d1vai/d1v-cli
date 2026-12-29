//! Client → daemon requests.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use d1v_agent::title::PLACEHOLDER_TITLE;
use d1v_core::{
    CoreError, ImportRecord, MessageExtras, NewSession, Paths, Result, Services, SessionPatch,
    TaskFilter, new_id, now_ms,
};
use d1v_proto::{
    AccountSetDefaultEnvParams, ApprovalsRespondParams, ChromeConnectParams, CommandsExpandParams,
    CommandsExpandResult, CommandsListParams, CommandsListResult, Delivery, EnvMergeParams,
    EnvStatusParams, EventsListParams, EventsListResult, EventsSubscribeParams,
    EventsSubscribeResult, FilesSearchParams, GrantsListResult, GrantsRevokeParams, HelloParams,
    HelloResult, ImportOutcome, ImportScanParams, ImportScanResult, ImportSource, ImportStatus,
    InboxEntry, InboxItemRef, InboxListResult, MessageSource, Millis, ModelsListParams,
    PROTOCOL_VERSION, PermissionPreset, ProvidersRegisterParams, ProvidersRemoveParams,
    ProvidersSaveParams, ProvidersSaveResult, ProvidersTestParams, ScheduleRef,
    SchedulesSaveParams, SessionInfo, SessionRef, SessionState, SessionsCreateParams,
    SessionsForkParams, SessionsGetResult, SessionsImportParams, SessionsImportResult,
    SessionsListParams, SessionsListResult, SessionsRewindParams, SessionsRewindPreviewParams,
    SessionsRewindPreviewResult, SessionsRewindResult, SessionsSendParams, SessionsSideParams,
    SessionsUpdateParams, TaskRef, TasksListParams, TasksListResult, TasksPinParams,
    TasksTailParams, TitleSource, methods, notifications,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::{
    approvals::Approvals,
    attachments, chrome, commands, env,
    external::Externals,
    files::FileIndex,
    hub::Conn,
    import,
    models::Models,
    remote::policy,
    titles::git_meta,
    worktree::{self, Removal},
};

/// What the request handlers need from the session runner.
pub trait SessionControl: Send + Sync {
    /// Starts a turn if the session is idle and has something in its inbox.
    fn wake(&self, session_id: &str);
    /// Stops the running turn. Returns false when none was running.
    fn interrupt(&self, session_id: &str) -> bool;
    /// Assistant text of the step in progress.
    fn live_text(&self, session_id: &str) -> String;
    /// The session was just archived.
    fn archived(&self, _session_id: &str) {}
    /// One-shot `<session-idle>` notice for `subscriber` when `target` next ends a turn
    /// or is archived.
    fn watch_idle(&self, _subscriber: &str, _target: &str) {}
    /// Rewinds the session's conversation to just after event `through_seq`; refused
    /// while a turn runs. Returns the `rewound` event.
    fn rewind(&self, _session_id: &str, _through_seq: u64) -> Result<d1v_proto::Event> {
        Err(CoreError::Unavailable(
            "rewinding is not supported here".into(),
        ))
    }
    /// Takes the files the session changed back to how they were after event
    /// `through_seq`, and the conversation too when asked. Blocks on file I/O.
    fn rewind_files(
        &self,
        _session_id: &str,
        _through_seq: u64,
        _conversation: bool,
    ) -> Result<SessionsRewindResult> {
        Err(CoreError::Unavailable(
            "restoring files is not supported here".into(),
        ))
    }
    /// What [`SessionControl::rewind_files`] would do. Changes nothing.
    fn rewind_preview(
        &self,
        _session_id: &str,
        _through_seq: u64,
    ) -> Result<SessionsRewindPreviewResult> {
        Err(CoreError::Unavailable(
            "restoring files is not supported here".into(),
        ))
    }
    /// Compacts the session's history now; refused while a turn runs. False when there
    /// was nothing to compact.
    fn compact(&self, _session_id: &str) -> BoxFuture<Result<bool>> {
        Box::pin(async {
            Err(CoreError::Unavailable(
                "compaction is not supported here".into(),
            ))
        })
    }
}

pub type BoxFuture<T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>>;

const EVENTS_PAGE_LIMIT: u32 = 500;

/// Upper bound on the code points of a user-set emoji (ZWJ sequences are long).
const MAX_EMOJI_CHARS: usize = 16;

pub struct Rpc {
    pub services: Services,
    pub approvals: Arc<Approvals>,
    pub externals: Arc<Externals>,
    pub control: Arc<dyn SessionControl>,
    pub models: Arc<Models>,
    pub paths: Paths,
    /// Model used when a session does not name one.
    pub default_model: String,
    /// `files.search` indexes, per folder.
    pub files: Arc<FileIndex>,
    /// For the user's own slash commands; `None` lists project commands only.
    pub user_home: Option<std::path::PathBuf>,
    pub mcp: Arc<crate::mcp::Mcp>,
    pub schedules: Arc<crate::schedules::Schedules>,
    pub(crate) agent_tools: Arc<crate::agent_tools::AgentTools>,
    pub(crate) remote: Arc<crate::remote::Remote>,
}

/// Longest title of a side session, taken from its question.
const SIDE_TITLE_CHARS: usize = 60;

/// Every method [`Rpc::handle`] dispatches, `hello` included. Sent in `hello` so a
/// client knows up front what this daemon supports. Must name exactly the arms of
/// `handle`: `tests::dispatched_methods_are_the_arms_of_handle` reads this file and
/// fails on any difference, and the e2e test calls every name and expects none to be
/// `method_not_found`.
const DISPATCHED: &[&str] = &[
    methods::HELLO,
    methods::SESSIONS_LIST,
    methods::SESSIONS_CREATE,
    methods::SESSIONS_GET,
    methods::SESSIONS_SEND,
    methods::SESSIONS_INTERRUPT,
    methods::SESSIONS_ARCHIVE,
    methods::SESSIONS_UPDATE,
    methods::EVENTS_SUBSCRIBE,
    methods::EVENTS_LIST,
    methods::APPROVALS_RESPOND,
    methods::SCHEDULES_LIST,
    methods::SCHEDULES_SAVE,
    methods::SCHEDULES_DELETE,
    methods::SCHEDULES_RUN,
    methods::TASKS_LIST,
    methods::TASKS_GET,
    methods::TASKS_STOP,
    methods::TASKS_STOP_SESSION,
    methods::TASKS_RESTART,
    methods::TASKS_TAIL,
    methods::TASKS_PIN,
    methods::GRANTS_LIST,
    methods::GRANTS_REVOKE,
    methods::PROVIDERS_REGISTER,
    methods::CHROME_STATUS,
    methods::CHROME_CONNECT,
    methods::ACCOUNT_SWITCH,
    methods::USAGE_LIST,
    methods::MODELS_LIST,
    methods::ENV_STATUS,
    methods::ENV_MERGE,
    methods::ACCOUNT_SET_DEFAULT_ENV,
    methods::ACCOUNT_CLEAR_DEFAULT_ENV,
    methods::ACCOUNT_STATUS,
    methods::PROVIDERS_SAVE,
    methods::PROVIDERS_REMOVE,
    methods::PROVIDERS_TEST,
    methods::FILES_SEARCH,
    methods::COMMANDS_LIST,
    methods::COMMANDS_EXPAND,
    methods::SESSIONS_FORK,
    methods::SESSIONS_SIDE,
    methods::SESSIONS_COMPACT,
    methods::SESSIONS_REWIND,
    methods::SESSIONS_REWIND_PREVIEW,
    methods::INBOX_LIST,
    methods::INBOX_CANCEL,
    methods::INBOX_PROMOTE,
    methods::SESSIONS_IMPORT_SCAN,
    methods::SESSIONS_IMPORT,
    methods::MCP_LIST,
    methods::MCP_ADD,
    methods::MCP_REMOVE,
    methods::MCP_SET_ENABLED,
    methods::MCP_APPROVE,
    methods::MCP_REVOKE,
    methods::AGENT_TOOLS_LIST,
    methods::AGENT_TOOLS_CALL,
    methods::REMOTE_STATUS,
    methods::REMOTE_ENABLE,
    methods::REMOTE_DISABLE,
    methods::REMOTE_SET,
    methods::REMOTE_RESPOND,
    methods::REMOTE_UPDATE_DEVICE,
    methods::REMOTE_REMOVE_DEVICE,
    methods::REMOTE_SELF,
];

/// Every name in [`DISPATCHED`], for the policy of remote connections.
pub(crate) fn all_methods() -> &'static [&'static str] {
    DISPATCHED
}

/// The methods this daemon dispatches, sorted, as sent in `hello`.
pub fn dispatched_methods() -> Vec<String> {
    let mut names: Vec<String> = DISPATCHED.iter().map(|name| name.to_string()).collect();
    names.sort();
    names
}

impl Rpc {
    fn chrome(&self) -> Result<chrome::Chrome> {
        let home = self.user_home.clone();
        let home = home.ok_or_else(|| CoreError::Unavailable("no home folder".into()))?;
        Ok(chrome::Chrome::new(home, self.paths.root.clone()))
    }

    /// Where session worktrees live: `<local root>/worktrees`.
    /// Resolved through symlinks (`/var` → `/private/var`) once it exists, so session
    /// directories are the paths tools and git report.
    pub fn worktrees_dir(&self) -> std::path::PathBuf {
        let dir = self.paths.root.join("worktrees");
        // Windows: without the `\\?\` prefix, which git cannot take.
        #[cfg(windows)]
        return d1v_core::paths::simplify_verbatim(dir.canonicalize().unwrap_or(dir));
        #[cfg(not(windows))]
        dir.canonicalize().unwrap_or(dir)
    }
}

/// Most events a tail is stretched to, looking for the start of a turn.
const TAIL_CAP: usize = 5_000;

/// The latest `want` events before `before` (0: of the whole log), oldest first, cut so the
/// first one starts a turn: a user message right after a finished turn, or the first event
/// of the log. A turn is never split, so the rows built from the events are complete. When
/// no turn starts inside the window it is stretched backwards, up to [`TAIL_CAP`] events.
fn tail_events(
    store: &dyn d1v_core::Store,
    session_id: &str,
    before: u64,
    want: usize,
) -> Result<Vec<d1v_proto::Event>> {
    use d1v_proto::EventBody;
    let starts_turn = |events: &[d1v_proto::Event], index: usize| -> bool {
        let user = matches!(
            &events[index].body,
            EventBody::Message {
                source: MessageSource::User | MessageSource::RemoteUser,
                ..
            }
        );
        if !user {
            return false;
        }
        // Back over what can sit between turns (notes, summaries) to the end of the last
        // turn, or to the start of the log; unknown when the window begins before that.
        let mut back = index;
        while let Some(prev) = back.checked_sub(1) {
            match events[prev].body {
                EventBody::TurnFinished { .. } => return true,
                EventBody::Message { .. }
                | EventBody::Compacted { .. }
                | EventBody::TaskNote { .. }
                | EventBody::FilesRestored { .. }
                | EventBody::Rewound { .. } => back = prev,
                _ => return false,
            }
        }
        events[0].seq == 1
    };
    let mut events = store.events_before(session_id, before, want as u32)?;
    loop {
        // The earliest turn start inside the window (its first event counts only when it is
        // the start of the log: the one before it is not known).
        if let Some(cut) = (0..events.len()).find(|&index| starts_turn(&events, index)) {
            events.drain(..cut);
            return Ok(events);
        }
        let first = events.first().map_or(0, |event| event.seq);
        if first <= 1 || events.len() >= TAIL_CAP {
            return Ok(events);
        }
        let mut more = store.events_before(session_id, first, 200)?;
        if more.is_empty() {
            return Ok(events);
        }
        more.append(&mut events);
        events = more;
    }
}

/// Runs blocking work (git, file writes) off the async workers.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| CoreError::Other(format!("background work failed: {error}")))?
}

fn parse<T: DeserializeOwned>(params: Value) -> Result<T> {
    let params = if params.is_null() { json!({}) } else { params };
    serde_json::from_value(params).map_err(|error| CoreError::Invalid(error.to_string()))
}

fn reply(value: impl Serialize) -> Result<Value> {
    serde_json::to_value(value).map_err(|error| CoreError::Other(error.to_string()))
}

impl Rpc {
    pub async fn handle(&self, conn: &Arc<Conn>, method: &str, params: Value) -> Result<Value> {
        // The one gate of remote connections: nothing is dispatched before it.
        let params = match conn.remote_access() {
            Some(access) => policy::admit(
                access,
                method,
                params,
                self.services.store.as_ref(),
                &|id| Ok(self.services.tasks.get(id)?.origin.session_id),
            )?,
            None => params,
        };
        if method == methods::HELLO {
            let hello: HelloParams = parse(params)?;
            if hello.protocol != PROTOCOL_VERSION {
                return Err(CoreError::Conflict(format!(
                    "protocol {} is not supported; this daemon speaks {PROTOCOL_VERSION}",
                    hello.protocol
                )));
            }
            conn.mark_hello(&hello.client);
            return reply(HelloResult {
                protocol: PROTOCOL_VERSION,
                daemon_version: env!("CARGO_PKG_VERSION").to_string(),
                pid: std::process::id(),
                methods: Some(match conn.remote_access() {
                    Some(access) => policy::methods_for(access),
                    None => dispatched_methods(),
                }),
            });
        }
        if !conn.said_hello() {
            return Err(CoreError::Conflict("send hello first".into()));
        }
        let store = &self.services.store;
        let tasks = &self.services.tasks;
        match method {
            methods::SESSIONS_LIST => {
                let params: SessionsListParams = parse(params)?;
                reply(SessionsListResult {
                    sessions: store.sessions(params.include_archived)?,
                })
            }
            methods::SESSIONS_CREATE => {
                let params: SessionsCreateParams = parse(params)?;
                let report_to = match &params.report_to {
                    Some(id) => {
                        let parent = store.session(id)?;
                        if parent.state == SessionState::Archived {
                            return Err(CoreError::Conflict(format!(
                                "session {id} is archived and cannot receive a report"
                            )));
                        }
                        Some(parent)
                    }
                    None => None,
                };
                let cwd = Path::new(&params.cwd);
                if !cwd.is_absolute() || !cwd.is_dir() {
                    return Err(CoreError::Invalid(format!(
                        "{} is not a directory",
                        params.cwd
                    )));
                }
                // A title from the client is the user's; otherwise a placeholder until
                // the first message gives the daemon something to name.
                let (title, title_source) = match params.title {
                    Some(title) if !title.trim().is_empty() => {
                        (title.trim().to_string(), TitleSource::User)
                    }
                    _ => (PLACEHOLDER_TITLE.to_string(), TitleSource::Placeholder),
                };
                let mut meta = git_meta(cwd);
                let session_id = new_id("ses");
                let mut session_cwd = params.cwd.clone();
                let mut worktree_base = None;
                if params.worktree {
                    let Some(root) = meta.project_root.clone() else {
                        return Err(CoreError::Invalid(format!(
                            "{} is not inside a git repository, so it cannot get a worktree",
                            params.cwd
                        )));
                    };
                    let worktrees = self.worktrees_dir();
                    let id = session_id.clone();
                    let branch_title = (title_source == TitleSource::User).then(|| title.clone());
                    let original = cwd.to_path_buf();
                    let created = blocking(move || {
                        worktree::create(
                            &worktrees,
                            &id,
                            branch_title.as_deref(),
                            Path::new(&root),
                            &original,
                        )
                    })
                    .await?;
                    session_cwd = created.cwd.to_string_lossy().into_owned();
                    // `project_root` stays the original repository, so the app groups the
                    // session with its project.
                    meta.branch = Some(created.branch);
                    worktree_base = Some(created.base);
                }
                let created = store.create_session(NewSession {
                    id: Some(session_id.clone()),
                    title,
                    title_source,
                    emoji: None,
                    project_root: meta.project_root.clone(),
                    branch: meta.branch.clone(),
                    cwd: session_cwd,
                    parent_id: None,
                    preset: params.preset,
                    engine: params.engine,
                    provider: params.provider,
                    model: params.model.unwrap_or_else(|| self.default_model.clone()),
                    effort: params.effort,
                    worktree: params.worktree,
                    worktree_base: worktree_base.clone(),
                    report_to: report_to.as_ref().map(|parent| parent.id.clone()),
                    bare: params.bare,
                    ..NewSession::default()
                });
                let session = match created {
                    Ok(session) => session,
                    Err(error) => {
                        // Do not leave an orphaned worktree behind (it holds no work yet).
                        if let (Some(root), Some(base)) = (meta.project_root, worktree_base) {
                            let top = worktree::top(&self.worktrees_dir(), &session_id);
                            let branch = meta.branch;
                            let _ = blocking(move || {
                                Ok(worktree::remove_if_clean(
                                    Path::new(&root),
                                    &top,
                                    branch.as_deref(),
                                    Some(&base),
                                ))
                            })
                            .await;
                        }
                        return Err(error);
                    }
                };
                // A linked subtask: told whom to report to, and the parent hears when
                // its turn ends even if it never reports.
                let session = match &report_to {
                    Some(parent) => {
                        store.append_event(
                            &session.id,
                            &["main".to_string()],
                            d1v_agent::fork::report_note(parent),
                        )?;
                        self.control.watch_idle(&parent.id, &session.id);
                        store.session(&session.id)?
                    }
                    None => session,
                };
                self.services.sink.session_changed(&session);
                reply(session)
            }
            methods::SESSIONS_GET => {
                let params: SessionRef = parse(params)?;
                reply(SessionsGetResult {
                    session: store.session(&params.session_id)?,
                    live_text: self.control.live_text(&params.session_id),
                })
            }
            methods::SESSIONS_SEND => {
                let params: SessionsSendParams = parse(params)?;
                let session = store.session(&params.session_id)?;
                if session.state == SessionState::Archived {
                    return Err(CoreError::Conflict("the session is archived".into()));
                }
                if params.text.trim().is_empty() && params.attachments.is_empty() {
                    return Err(CoreError::Invalid("the message is empty".into()));
                }
                let delivery = match session.state {
                    SessionState::Running | SessionState::Waiting => params.delivery,
                    _ => Delivery::Queue,
                };
                let mut extras = if params.attachments.is_empty() && params.mentions.is_empty() {
                    MessageExtras::default()
                } else {
                    let root = self.paths.root.clone();
                    let id = params.session_id.clone();
                    let sent = params.attachments.clone();
                    let attachments =
                        blocking(move || attachments::prepare(&root, &id, &sent)).await?;
                    let mentions = attachments::resolve_mentions(
                        Path::new(&session.cwd),
                        &params.mentions,
                        store.as_ref(),
                    );
                    MessageExtras {
                        target: None,
                        attachments,
                        mentions,
                    }
                };
                extras.target = params.target;
                // The user is here now, so the session may ask again.
                if source_of(conn).can_authorize() {
                    self.approvals.attend(&params.session_id);
                }
                let item = store.push_inbox_with(
                    &params.session_id,
                    source_of(conn),
                    &params.text,
                    delivery,
                    extras,
                )?;
                self.services.sink.inbox_changed(&params.session_id);
                self.control.wake(&params.session_id);
                // Additive: the pending item's id, for `inbox.cancel` / `inbox.promote`.
                reply(json!({ "inbox_id": item.id }))
            }
            methods::SCHEDULES_LIST => reply(self.schedules.list()),
            // A schedule runs programs on its own later: not through the relay.
            methods::SCHEDULES_SAVE => {
                on_this_computer(conn)?;
                reply(self.schedules.save(parse::<SchedulesSaveParams>(params)?)?)
            }
            methods::SCHEDULES_DELETE => {
                on_this_computer(conn)?;
                self.schedules.delete(&parse::<ScheduleRef>(params)?.id)?;
                reply(json!({}))
            }
            methods::SCHEDULES_RUN => {
                on_this_computer(conn)?;
                reply(self.schedules.run(&parse::<ScheduleRef>(params)?.id)?)
            }
            methods::SESSIONS_INTERRUPT => {
                let params: SessionRef = parse(params)?;
                self.approvals.cancel_session(&params.session_id);
                reply(json!({ "interrupted": self.control.interrupt(&params.session_id) }))
            }
            methods::SESSIONS_ARCHIVE => {
                let params: SessionRef = parse(params)?;
                self.approvals.cancel_session(&params.session_id);
                self.control.interrupt(&params.session_id);
                tasks.stop_session(&params.session_id).await?;
                store.release_leases(&params.session_id)?;
                let patch = SessionPatch {
                    state: Some(SessionState::Archived),
                    ..SessionPatch::default()
                };
                let session = store.update_session(&params.session_id, patch)?;
                self.services.sink.session_changed(&session);
                self.control.archived(&params.session_id);
                // Side questions go with the session they were about.
                for side in store.sessions(false)? {
                    if side.side_of.as_deref() == Some(params.session_id.as_str()) {
                        self.archive_side(&side.id).await;
                    }
                }
                let mut result = reply(&session)?;
                if session.worktree {
                    let removal = self.remove_worktree(&session).await;
                    result["worktree_kept"] = json!(matches!(removal, Removal::Kept { .. }));
                    if let Removal::Kept { path, reason } = removal {
                        result["path"] = json!(path.to_string_lossy());
                        result["reason"] = json!(reason);
                    }
                }
                Ok(result)
            }
            methods::SESSIONS_UPDATE => {
                let params: SessionsUpdateParams = parse(params)?;
                let title = params.title.map(|title| title.trim().to_string());
                if title.as_ref().is_some_and(String::is_empty) {
                    return Err(CoreError::Invalid("the title is empty".into()));
                }
                let emoji = params.emoji.map(|emoji| emoji.trim().to_string());
                if let Some(emoji) = &emoji
                    && (emoji.is_empty() || emoji.chars().count() > MAX_EMOJI_CHARS)
                {
                    return Err(CoreError::Invalid("the emoji must be one emoji".into()));
                }
                // A side question only looks: its permission mode stays read-only.
                if let Some(preset) = params.preset
                    && preset != PermissionPreset::ReadOnly
                    && store.session(&params.session_id)?.side_of.is_some()
                {
                    return Err(CoreError::Invalid(
                        "a side question is read-only; its permission mode cannot be changed"
                            .into(),
                    ));
                }
                if params.plan == Some(true) {
                    let session = store.session(&params.session_id)?;
                    if session.side_of.is_some() {
                        return Err(CoreError::Invalid("a side question cannot plan".into()));
                    }
                    // Another agent keeps the permissions its turn started with.
                    if matches!(session.state, SessionState::Running | SessionState::Waiting) {
                        return Err(CoreError::Conflict(
                            "planning can start once the running turn has ended".into(),
                        ));
                    }
                    let provider = params.provider.as_deref().or(session.provider.as_deref());
                    let kind = crate::acp_agents::Kind::of_provider(provider);
                    if kind.is_some_and(|kind| !kind.can_only_read()) {
                        return Err(CoreError::Invalid(
                            "this agent changes files without asking, so it cannot be held to \
                             a plan. Choose another model to plan with."
                                .into(),
                        ));
                    }
                }
                let patch = SessionPatch {
                    title_source: title.as_ref().map(|_| TitleSource::User),
                    title,
                    emoji_by_user: emoji.is_some(),
                    emoji,
                    preset: params.preset,
                    provider: params
                        .provider
                        .map(|name| (!name.is_empty()).then_some(name)),
                    model: params.model,
                    effort: params.effort.map(Some),
                    plan: params.plan,
                    ..SessionPatch::default()
                };
                let session = store.update_session(&params.session_id, patch)?;
                self.services.sink.session_changed(&session);
                if params.preset == Some(PermissionPreset::FullAccess) {
                    self.approvals
                        .stop_asking(&params.session_id, &source_of(conn));
                }
                reply(session)
            }
            methods::EVENTS_SUBSCRIBE => {
                let params: EventsSubscribeParams = parse(params)?;
                // Subscribe before replaying: an event appended in between arrives twice
                // and the client drops the duplicate by sequence number.
                conn.subscribe(params.session_id.as_deref());
                let mut result = EventsSubscribeResult {
                    from_seq: params.after_seq + 1,
                    has_earlier: false,
                };
                if let Some(session_id) = &params.session_id {
                    store.session(session_id)?;
                    let events = match params.tail.filter(|_| params.after_seq == 0) {
                        // The latest turns first: a client opening a long session shows the
                        // end at once and asks for the rest when the reader scrolls up.
                        Some(tail) => {
                            let store = store.clone();
                            let id = session_id.clone();
                            let events = blocking(move || {
                                tail_events(&*store, &id, 0, tail.max(1) as usize)
                            })
                            .await?;
                            result.from_seq = events.first().map_or(1, |event| event.seq);
                            result.has_earlier = result.from_seq > 1;
                            events
                        }
                        None => store.events(session_id, params.after_seq, 0)?,
                    };
                    for event in events {
                        conn.notify(notifications::EVENT, &event);
                    }
                }
                reply(result)
            }
            methods::EVENTS_LIST => {
                let params: EventsListParams = parse(params)?;
                let limit = match params.limit {
                    0 => EVENTS_PAGE_LIMIT,
                    limit => limit.min(EVENTS_PAGE_LIMIT),
                };
                if let Some(before) = params.before_seq {
                    // A page of history: the latest events before `before`, from the start of
                    // a turn.
                    let store = store.clone();
                    let id = params.session_id.clone();
                    let events =
                        blocking(move || tail_events(&*store, &id, before, limit as usize)).await?;
                    let has_more = events.first().is_some_and(|event| event.seq > 1);
                    return reply(EventsListResult { events, has_more });
                }
                let mut events = store.events(&params.session_id, params.after_seq, limit + 1)?;
                let has_more = events.len() as u32 > limit;
                events.truncate(limit as usize);
                reply(EventsListResult { events, has_more })
            }
            methods::APPROVALS_RESPOND => {
                let params: ApprovalsRespondParams = parse(params)?;
                let status = self.approvals.respond(
                    &params.session_id,
                    &params.approval_id,
                    params.decision,
                    source_of(conn),
                    params.feedback,
                )?;
                // Older clients ignore the body; newer ones drop a stale card on `expired`.
                reply(json!({"status": status.as_str()}))
            }
            methods::TASKS_LIST => {
                let params: TasksListParams = parse(params)?;
                let filter = TaskFilter {
                    session_id: params.session_id,
                    turn_id: None,
                    kind: params.kind,
                    state: params.state,
                    include_finished: params.include_finished,
                };
                reply(TasksListResult {
                    tasks: tasks.list(&filter)?,
                })
            }
            methods::TASKS_GET => reply(tasks.get(&parse::<TaskRef>(params)?.task_id)?),
            methods::TASKS_STOP => reply(tasks.stop(&parse::<TaskRef>(params)?.task_id).await?),
            methods::TASKS_STOP_SESSION => {
                let params: SessionRef = parse(params)?;
                reply(TasksListResult {
                    tasks: tasks.stop_session(&params.session_id).await?,
                })
            }
            methods::TASKS_RESTART => {
                reply(tasks.restart(&parse::<TaskRef>(params)?.task_id).await?)
            }
            methods::TASKS_TAIL => {
                let params: TasksTailParams = parse(params)?;
                reply(tasks.tail(&params.task_id, params.offset, params.max_bytes)?)
            }
            methods::TASKS_PIN => {
                let params: TasksPinParams = parse(params)?;
                reply(tasks.set_pinned(&params.task_id, params.pinned).await?)
            }
            methods::GRANTS_LIST => reply(GrantsListResult {
                grants: store.grants()?,
            }),
            methods::GRANTS_REVOKE => {
                store.revoke_grant(&parse::<GrantsRevokeParams>(params)?.grant_id)?;
                reply(json!({}))
            }
            methods::PROVIDERS_REGISTER => {
                let params: ProvidersRegisterParams = parse(params)?;
                self.externals.register(conn.id, params);
                reply(json!({}))
            }
            methods::CHROME_STATUS => {
                let chrome = self.chrome()?;
                let connected = self.externals.instances(chrome::PROVIDER);
                reply(blocking(move || Ok(chrome.status(connected))).await?)
            }
            methods::CHROME_CONNECT => {
                let params: ChromeConnectParams = parse(params)?;
                let chrome = self.chrome()?;
                let externals = self.externals.clone();
                reply(
                    blocking(move || {
                        chrome.connect(params.browser.as_deref())?;
                        Ok(chrome.status(externals.instances(chrome::PROVIDER)))
                    })
                    .await?,
                )
            }
            methods::ACCOUNT_SWITCH => {
                let target = format!("agent:{}", params["id"].as_str().unwrap_or_default());
                if store.sessions(false)?.iter().any(|s| {
                    s.provider.as_deref() == Some(target.as_str())
                        && matches!(s.state, SessionState::Running | SessionState::Waiting)
                }) {
                    return Err(CoreError::Conflict(
                        "Wait until this agent finishes its turn".into(),
                    ));
                }
                reply(crate::local_agents::switch(params)?)
            }
            methods::USAGE_LIST => {
                reply(crate::usage::list(params["include_accounts"].as_bool() == Some(true)).await)
            }
            methods::MODELS_LIST => {
                let params: ModelsListParams = parse(params)?;
                let list = self.models.list(params.cwd.as_deref());
                let mut result = if params.include_agents {
                    let (mut result, agents) = tokio::join!(list, crate::local_agents::catalog());
                    result.providers.extend(agents);
                    result
                } else {
                    list.await
                };
                // Endpoints are this computer's business (they can name its network).
                if conn.is_remote() {
                    for provider in &mut result.providers {
                        provider.base_url = None;
                    }
                }
                reply(result)
            }
            methods::ENV_STATUS => {
                let params: EnvStatusParams = parse(params)?;
                reply(blocking(move || env::status(&params.cwd)).await?)
            }
            methods::ENV_MERGE => {
                let params: EnvMergeParams = parse(params)?;
                reply(
                    blocking(move || env::merge(&params.cwd, &params.variables, params.mode))
                        .await?,
                )
            }
            methods::ACCOUNT_SET_DEFAULT_ENV => {
                let params: AccountSetDefaultEnvParams = parse(params)?;
                let models = self.models.clone();
                blocking(move || {
                    models.set_default_env(
                        &params.project_id,
                        &params.pai_api_key,
                        params.base_url.as_deref(),
                    )
                })
                .await?;
                reply(json!({}))
            }
            methods::ACCOUNT_CLEAR_DEFAULT_ENV => {
                let models = self.models.clone();
                blocking(move || models.clear_default_env()).await?;
                reply(json!({}))
            }
            methods::ACCOUNT_STATUS => reply(self.models.account_status()),
            methods::PROVIDERS_SAVE => {
                let params: ProvidersSaveParams = parse(params)?;
                let models = self.models.clone();
                let id = blocking(move || models.save_profile(&params)).await?;
                reply(ProvidersSaveResult { id })
            }
            methods::PROVIDERS_REMOVE => {
                let params: ProvidersRemoveParams = parse(params)?;
                let models = self.models.clone();
                blocking(move || models.remove_profile(&params.id)).await?;
                reply(json!({}))
            }
            methods::PROVIDERS_TEST => {
                let params: ProvidersTestParams = parse(params)?;
                reply(self.models.test_profile(&params).await)
            }
            methods::FILES_SEARCH => {
                let params: FilesSearchParams = parse(params)?;
                reply(
                    self.files
                        .search(&params.cwd, &params.query, params.limit)
                        .await?,
                )
            }
            methods::COMMANDS_LIST => {
                let params: CommandsListParams = parse(params)?;
                let cwd = existing_dir(&params.cwd)?;
                let home = self.user_home.clone();
                reply(CommandsListResult {
                    commands: blocking(move || Ok(commands::list(&cwd, home.as_deref()))).await?,
                })
            }
            methods::COMMANDS_EXPAND => {
                let params: CommandsExpandParams = parse(params)?;
                let cwd = existing_dir(&params.cwd)?;
                let home = self.user_home.clone();
                let text = blocking(move || {
                    commands::expand(&cwd, home.as_deref(), &params.name, &params.arguments)
                })
                .await?;
                reply(CommandsExpandResult { text })
            }
            methods::SESSIONS_FORK => {
                let params: SessionsForkParams = parse(params)?;
                let source = store.session(&params.session_id)?;
                if source.parent_id.is_some() {
                    return Err(CoreError::Invalid(
                        "a subagent session cannot be forked".into(),
                    ));
                }
                let (title, title_source) = match params.title.map(|t| t.trim().to_string()) {
                    Some(title) if !title.is_empty() => (title, TitleSource::User),
                    _ if source.title_source == TitleSource::Placeholder => {
                        (PLACEHOLDER_TITLE.to_string(), TitleSource::Placeholder)
                    }
                    _ => (format!("{} (fork)", source.title), TitleSource::Auto),
                };
                let note = d1v_agent::fork::fork_note(&source);
                let session = self
                    .seeded_session(
                        &source,
                        NewSession {
                            title,
                            title_source,
                            emoji: source.emoji.clone(),
                            forked_from: Some(source.id.clone()),
                            preset: source.preset,
                            ..NewSession::default()
                        },
                        note,
                        params.through_seq,
                    )
                    .await?;
                reply(session)
            }
            methods::SESSIONS_SIDE => {
                let params: SessionsSideParams = parse(params)?;
                let question = params.text.trim().to_string();
                if question.is_empty() {
                    return Err(CoreError::Invalid("the question is empty".into()));
                }
                let parent = store.session(&params.session_id)?;
                if parent.state == SessionState::Archived {
                    return Err(CoreError::Conflict("the session is archived".into()));
                }
                if parent.side_of.is_some() || parent.parent_id.is_some() {
                    return Err(CoreError::Invalid(
                        "ask side questions about a main session".into(),
                    ));
                }
                // Not a copy of the parent's history: a digest of where it stands, so the
                // model starts from a few hundred tokens and answers "how far are we?" fast.
                let events = {
                    let store = store.clone();
                    let id = parent.id.clone();
                    blocking(move || store.events(&id, 0, 0)).await?
                };
                let note = d1v_agent::fork::side_digest(&parent, &events);
                let session = self
                    .side_session(
                        &parent,
                        NewSession {
                            title: side_title(&question),
                            // Not a placeholder: a side question gets no title turn.
                            title_source: TitleSource::Auto,
                            side_of: Some(parent.id.clone()),
                            preset: PermissionPreset::ReadOnly,
                            // Short answers do not need long reasoning (only where the parent chose an effort, so models without one are left alone).
                            effort: parent.effort.map(|_| d1v_proto::Effort::Low),
                            ..NewSession::default()
                        },
                        note,
                    )
                    .await?;
                store.push_inbox(&session.id, source_of(conn), &question, Delivery::Queue)?;
                self.services.sink.inbox_changed(&session.id);
                self.control.wake(&session.id);
                reply(session)
            }
            methods::SESSIONS_COMPACT => {
                let params: SessionRef = parse(params)?;
                let session = store.session(&params.session_id)?;
                if session.state == SessionState::Archived {
                    return Err(CoreError::Conflict("the session is archived".into()));
                }
                let agent = crate::acp_agents::Kind::of_provider(session.provider.as_deref());
                if let Some(agent) = agent {
                    return Err(CoreError::Conflict(format!(
                        "nothing to compact: {} compacts its own conversation",
                        agent.name()
                    )));
                }
                if !self.control.compact(&params.session_id).await? {
                    return Err(CoreError::Conflict(
                        "nothing to compact: the conversation is too short".into(),
                    ));
                }
                reply(json!({}))
            }
            methods::SESSIONS_REWIND => {
                let params: SessionsRewindParams = parse(params)?;
                store.session(&params.session_id)?;
                let scope = params.restore.unwrap_or_default();
                if scope.files() {
                    let control = self.control.clone();
                    let id = params.session_id.clone();
                    let result = blocking(move || {
                        control.rewind_files(&id, params.through_seq, scope.conversation())
                    })
                    .await?;
                    if scope.conversation() {
                        self.retitle_after_rewind(&params.session_id);
                    }
                    return reply(result);
                }
                let rewound = self
                    .control
                    .rewind(&params.session_id, params.through_seq)?;
                self.retitle_after_rewind(&params.session_id);
                reply(rewound)
            }
            methods::SESSIONS_REWIND_PREVIEW => {
                let params: SessionsRewindPreviewParams = parse(params)?;
                store.session(&params.session_id)?;
                let control = self.control.clone();
                reply(
                    blocking(move || {
                        control.rewind_preview(&params.session_id, params.through_seq)
                    })
                    .await?,
                )
            }
            methods::INBOX_LIST => {
                let params: SessionRef = parse(params)?;
                store.session(&params.session_id)?;
                let items = store.pending_inbox(&params.session_id)?;
                reply(InboxListResult {
                    items: items.into_iter().map(InboxEntry::from).collect(),
                })
            }
            methods::INBOX_CANCEL => {
                let params: InboxItemRef = parse(params)?;
                store.session(&params.session_id)?;
                // Atomic against a turn taking it: whichever runs first wins, and the
                // loser sees `not_found`.
                let item = store.cancel_inbox(&params.session_id, &params.id)?;
                self.services.sink.inbox_changed(&params.session_id);
                reply(InboxEntry::from(item))
            }
            methods::INBOX_PROMOTE => {
                let params: InboxItemRef = parse(params)?;
                let session = store.session(&params.session_id)?;
                if session.state == SessionState::Archived {
                    return Err(CoreError::Conflict("the session is archived".into()));
                }
                // A running turn takes steer items before its next step; an idle session
                // starts a turn with it, as `sessions.send` does.
                let item = store.promote_inbox(&params.session_id, &params.id)?;
                self.services.sink.inbox_changed(&params.session_id);
                self.control.wake(&params.session_id);
                reply(InboxEntry::from(item))
            }
            methods::SESSIONS_IMPORT_SCAN => {
                let params: ImportScanParams = parse(params)?;
                let home = self.import_home()?;
                let records = self.live_imports(params.source)?;
                let source = params.source;
                let candidates =
                    blocking(move || Ok(import::scan(source, &home, &records))).await?;
                reply(ImportScanResult { candidates })
            }
            methods::SESSIONS_IMPORT => {
                let params: SessionsImportParams = parse(params)?;
                let home = self.import_home()?;
                let records = self.live_imports(params.source)?;
                let source = params.source;
                let lookup = home.clone();
                let (paths, names) = blocking(move || {
                    let paths: HashMap<String, import::Found> = import::find(source, &lookup)
                        .into_iter()
                        .map(|found| (found.source_id.clone(), found))
                        .collect();
                    Ok((paths, import::names(source, &lookup)))
                })
                .await?;
                let mut results = Vec::with_capacity(params.source_ids.len());
                for source_id in &params.source_ids {
                    let outcome = self
                        .import_one(&params, source_id, &home, &paths, &names, &records)
                        .await
                        .unwrap_or_else(|error| ImportOutcome {
                            source_id: source_id.clone(),
                            status: ImportStatus::Failed,
                            session_id: None,
                            messages: 0,
                            error: Some(error.to_string()),
                        });
                    results.push(outcome);
                }
                reply(SessionsImportResult { results })
            }
            methods::MCP_LIST => reply(self.mcp.list(&parse(params)?)?),
            methods::MCP_ADD => {
                on_this_computer(conn)?;
                self.mcp.add(&parse(params)?)?;
                reply(json!({}))
            }
            methods::MCP_REMOVE => {
                self.mcp.remove(&parse(params)?)?;
                reply(json!({}))
            }
            methods::MCP_SET_ENABLED => {
                on_this_computer(conn)?;
                self.mcp.set_enabled(&parse(params)?)?;
                reply(json!({}))
            }
            methods::MCP_APPROVE => {
                on_this_computer(conn)?;
                self.mcp.approve(&parse(params)?)?;
                reply(json!({}))
            }
            methods::MCP_REVOKE => {
                self.mcp.revoke(&parse(params)?)?;
                reply(json!({}))
            }
            methods::AGENT_TOOLS_LIST => self.agent_tools.list(&params),
            methods::AGENT_TOOLS_CALL => self.agent_tools.call(params, &conn.closed).await,
            methods::REMOTE_STATUS => {
                on_this_computer(conn)?;
                reply(self.remote.status())
            }
            methods::REMOTE_ENABLE => {
                on_this_computer(conn)?;
                reply(self.remote.enable(parse(params)?).await?)
            }
            methods::REMOTE_DISABLE => {
                on_this_computer(conn)?;
                reply(self.remote.disable(parse(params)?)?)
            }
            methods::REMOTE_SET => {
                on_this_computer(conn)?;
                reply(self.remote.set(parse(params)?)?)
            }
            methods::REMOTE_RESPOND => {
                on_this_computer(conn)?;
                reply(self.remote.respond(parse(params)?)?)
            }
            methods::REMOTE_UPDATE_DEVICE => {
                on_this_computer(conn)?;
                reply(self.remote.update_device(parse(params)?)?)
            }
            methods::REMOTE_REMOVE_DEVICE => {
                on_this_computer(conn)?;
                reply(self.remote.remove_device(parse(params)?)?)
            }
            methods::REMOTE_SELF => reply(self.remote.describe(conn)?),
            other => Err(CoreError::NotFound(format!("method {other}"))),
        }
    }
}

impl Rpc {
    /// The home folder other agents keep their conversations in.
    fn import_home(&self) -> Result<PathBuf> {
        self.user_home
            .clone()
            .ok_or_else(|| CoreError::Invalid("the home folder is unknown".into()))
    }

    /// Earlier imports from `source` whose session is still there, by source id. An
    /// archived session counts as gone: importing again starts a new one.
    fn live_imports(&self, source: ImportSource) -> Result<HashMap<String, ImportRecord>> {
        let store = &self.services.store;
        Ok(store
            .imports(source.as_str())?
            .into_iter()
            .filter(|record| {
                store
                    .session(&record.session_id)
                    .is_ok_and(|session| session.state != SessionState::Archived)
            })
            .map(|record| (record.source_id.clone(), record))
            .collect())
    }

    /// Imports one conversation: a new session, or what is new since the last import
    /// appended to its session.
    async fn import_one(
        &self,
        params: &SessionsImportParams,
        source_id: &str,
        home: &Path,
        paths: &HashMap<String, import::Found>,
        names: &HashMap<String, String>,
        records: &HashMap<String, ImportRecord>,
    ) -> Result<ImportOutcome> {
        let store = self.services.store.clone();
        let source = params.source;
        let path = paths.get(source_id).cloned().ok_or_else(|| {
            CoreError::NotFound(format!("{} conversation {source_id}", source.label()))
        })?;
        let record = records.get(source_id);
        let existing = match record {
            Some(record) => {
                let session = store.session(&record.session_id)?;
                if matches!(session.state, SessionState::Running | SessionState::Waiting) {
                    return Err(CoreError::Conflict(
                        "its session is busy; import again when it is idle".into(),
                    ));
                }
                Some(session)
            }
            None => None,
        };
        let after = record.map(|record| record.cursor);
        let name = names.get(source_id).cloned();
        let found = path.clone();
        let conversation = blocking(move || {
            import::read(source, &found, import::LIMIT, after, name.as_deref()).map_err(|error| {
                CoreError::Other(format!("could not read {}: {error}", found.path.display()))
            })
        })
        .await?;
        let source_mtime = path.updated_at();
        let title = conversation
            .title_or_first_message()
            .filter(|title| !title.trim().is_empty())
            .unwrap_or_else(|| format!("{} conversation", source.label()));
        let count = import::importable(&conversation.messages);
        let save = |session_id: &str, cursor: Millis| {
            store.save_import(&ImportRecord {
                source: source.as_str().to_string(),
                source_id: source_id.to_string(),
                session_id: session_id.to_string(),
                cursor,
                source_mtime,
                imported_at: now_ms(),
            })
        };
        if count == 0 {
            return match (existing, record) {
                (Some(session), Some(record)) => {
                    save(&session.id, record.cursor)?;
                    Ok(ImportOutcome {
                        source_id: source_id.to_string(),
                        status: ImportStatus::Unchanged,
                        session_id: Some(session.id),
                        messages: 0,
                        error: None,
                    })
                }
                _ => Err(CoreError::Invalid(
                    "nothing to import: no messages from the user with a reply".into(),
                )),
            };
        }
        let note = import::note(source, &title, count, existing.is_some());
        let (events, cursor, count) = import::events(&conversation.messages, note);
        let (session, status) = match existing {
            Some(session) => (session, ImportStatus::Updated),
            None => {
                let cwd = conversation
                    .cwd
                    .clone()
                    .filter(|cwd| Path::new(cwd).is_absolute() && Path::new(cwd).is_dir())
                    .unwrap_or_else(|| home.to_string_lossy().into_owned());
                let meta = git_meta(Path::new(&cwd));
                let session = store.create_session(NewSession {
                    title: title.replace(['\n', '\r'], " "),
                    title_source: TitleSource::User,
                    project_root: meta.project_root,
                    branch: meta.branch.or(conversation.branch.clone()),
                    cwd,
                    preset: params.preset,
                    provider: params.provider.clone(),
                    model: params
                        .model
                        .clone()
                        .unwrap_or_else(|| self.default_model.clone()),
                    effort: params.effort,
                    ..NewSession::default()
                })?;
                (session, ImportStatus::Created)
            }
        };
        let id = session.id.clone();
        let appended = {
            let store = store.clone();
            blocking(move || store.append_event_batch(&id, events)).await
        };
        let appended = match appended {
            Ok(appended) => appended,
            Err(error) => {
                if status == ImportStatus::Created {
                    // Do not leave a half-imported session in the list.
                    let _ = store.update_session(
                        &session.id,
                        SessionPatch {
                            state: Some(SessionState::Archived),
                            ..SessionPatch::default()
                        },
                    );
                }
                return Err(error);
            }
        };
        save(&session.id, cursor)?;
        if status == ImportStatus::Updated {
            for event in &appended {
                self.services.sink.event(event);
            }
        }
        let session = store.session(&session.id)?;
        self.services.sink.session_changed(&session);
        Ok(ImportOutcome {
            source_id: source_id.to_string(),
            status,
            session_id: Some(session.id),
            messages: count,
            error: None,
        })
    }
}

impl Rpc {
    /// A side question's session: the parent's folder and model, and `note` (the digest) as
    /// the only event before the question. `seeded_through: 0` tells clients to hide the note.
    async fn side_session(
        &self,
        parent: &SessionInfo,
        new: NewSession,
        note: d1v_proto::EventBody,
    ) -> Result<SessionInfo> {
        let store = self.services.store.clone();
        let meta = git_meta(Path::new(&parent.cwd));
        let session = store.create_session(NewSession {
            cwd: parent.cwd.clone(),
            project_root: parent.project_root.clone().or(meta.project_root),
            branch: meta.branch.or_else(|| parent.branch.clone()),
            engine: parent.engine,
            provider: parent.provider.clone(),
            model: parent.model.clone(),
            seeded_through: Some(0),
            bare: parent.bare,
            ..new
        })?;
        let id = session.id.clone();
        let appended = {
            let store = store.clone();
            blocking(move || store.append_event_batch(&id, vec![(vec!["main".to_string()], note)]))
                .await
        };
        if let Err(error) = appended {
            let patch = SessionPatch {
                state: Some(SessionState::Archived),
                ..SessionPatch::default()
            };
            let _ = store.update_session(&session.id, patch);
            return Err(error);
        }
        let session = store.session(&session.id)?;
        self.services.sink.session_changed(&session);
        Ok(session)
    }

    /// A session seeded with `source`'s history (see `d1v_agent::fork`): same folder,
    /// provider, model and effort, a copy of the history the model sees, then `note`.
    /// With `through_seq`, only the source's events up to that sequence number count.
    async fn seeded_session(
        &self,
        source: &SessionInfo,
        new: NewSession,
        note: d1v_proto::EventBody,
        through_seq: Option<u64>,
    ) -> Result<SessionInfo> {
        let store = self.services.store.clone();
        let mut events = store.events(&source.id, 0, 0)?;
        if let Some(through_seq) = through_seq {
            events.retain(|event| event.seq <= through_seq);
        }
        let mut seed = d1v_agent::fork::seed(&events);
        let seeded_through = seed.len() as u64;
        seed.push((vec!["main".to_string()], note));
        let meta = git_meta(Path::new(&source.cwd));
        let session = store.create_session(NewSession {
            cwd: source.cwd.clone(),
            project_root: source.project_root.clone().or(meta.project_root),
            branch: meta.branch.or_else(|| source.branch.clone()),
            engine: source.engine,
            provider: source.provider.clone(),
            model: source.model.clone(),
            effort: source.effort,
            seeded_through: (seeded_through > 0).then_some(seeded_through),
            bare: source.bare,
            ..new
        })?;
        let id = session.id.clone();
        let appended = {
            let store = store.clone();
            blocking(move || store.append_event_batch(&id, seed)).await
        };
        if let Err(error) = appended {
            // Do not leave a half-seeded session in the list.
            let patch = SessionPatch {
                state: Some(SessionState::Archived),
                ..SessionPatch::default()
            };
            let _ = store.update_session(&session.id, patch);
            return Err(error);
        }
        let session = store.session(&session.id)?;
        self.services.sink.session_changed(&session);
        Ok(session)
    }

    /// After a rewind to before the session's first message from the user, a generated
    /// title no longer describes anything: the session gets its placeholder back (title
    /// text kept until then), so the next first message names it again. A title the user
    /// set stays (the patch is automatic).
    fn retitle_after_rewind(&self, session_id: &str) {
        let store = &self.services.store;
        let Ok(session) = store.session(session_id) else {
            return;
        };
        if session.title_source != TitleSource::Auto {
            return;
        }
        let Ok(events) = store.events(session_id, 0, 0) else {
            return;
        };
        let main = ["main".to_string()];
        let spoken = d1v_agent::rewind::visible_on(&events, &main)
            .iter()
            .any(|event| {
                matches!(&event.body, d1v_proto::EventBody::Message { source, .. } if source.can_authorize())
            });
        if spoken {
            return;
        }
        let patch = SessionPatch {
            title_source: Some(TitleSource::Placeholder),
            automatic: true,
            ..SessionPatch::default()
        };
        if let Ok(session) = store.update_session(session_id, patch) {
            self.services.sink.session_changed(&session);
        }
    }

    /// Archives a side session with its parent.
    async fn archive_side(&self, session_id: &str) {
        self.approvals.cancel_session(session_id);
        self.control.interrupt(session_id);
        let _ = self.services.tasks.stop_session(session_id).await;
        let _ = self.services.store.release_leases(session_id);
        let patch = SessionPatch {
            state: Some(SessionState::Archived),
            ..SessionPatch::default()
        };
        if let Ok(session) = self.services.store.update_session(session_id, patch) {
            self.services.sink.session_changed(&session);
            self.control.archived(session_id);
        }
    }

    /// Removes an archived session's worktree when nothing would be lost.
    async fn remove_worktree(&self, session: &d1v_proto::SessionInfo) -> Removal {
        let top = worktree::top(&self.worktrees_dir(), &session.id);
        let Some(root) = session.project_root.clone() else {
            return Removal::Kept {
                path: top,
                reason: "the repository it was made from is unknown".into(),
            };
        };
        let base = match self.services.store.worktree_base(&session.id) {
            Ok(base) => base,
            Err(error) => {
                return Removal::Kept {
                    path: top,
                    reason: format!("its base commit could not be read: {error}"),
                };
            }
        };
        let branch = session.branch.clone();
        let path = top.clone();
        let removal = blocking(move || {
            Ok(worktree::remove_if_clean(
                Path::new(&root),
                &path,
                branch.as_deref(),
                base.as_deref(),
            ))
        })
        .await;
        removal.unwrap_or_else(|error| Removal::Kept {
            path: top,
            reason: error.to_string(),
        })
    }
}

/// A paired device speaks for the same user; everything on the socket is the user at
/// this Mac, unless it calls itself `relay`, which only takes rights away.
fn source_of(conn: &Conn) -> MessageSource {
    if conn.is_remote() || conn.client() == "relay" {
        MessageSource::RemoteUser
    } else {
        MessageSource::User
    }
}

/// What lets a program run here is decided here, not through the relay.
fn on_this_computer(conn: &Conn) -> Result<()> {
    if source_of(conn) == MessageSource::RemoteUser {
        return Err(CoreError::Denied(
            "this must be done on the computer itself".into(),
        ));
    }
    Ok(())
}

fn existing_dir(cwd: &str) -> Result<std::path::PathBuf> {
    let path = std::path::PathBuf::from(cwd);
    if !path.is_absolute() || !path.is_dir() {
        return Err(CoreError::Invalid(format!("{cwd} is not a directory")));
    }
    Ok(path)
}

/// A side session's title: its question on one line, cut to 60 characters.
fn side_title(question: &str) -> String {
    let line = question.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= SIDE_TITLE_CHARS {
        return line;
    }
    let cut: String = line.chars().take(SIDE_TITLE_CHARS - 1).collect();
    format!("{}…", cut.trim_end())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    /// The `methods::NAME` constants on lines of `text` that start with one (or with
    /// `if method == ` and one), read up to the first of `ends`: match arms
    /// (`methods::A | methods::B =>`), the hello check (`{`), or the entries of
    /// [`super::DISPATCHED`] (`,`).
    fn constants(text: &str, ends: &[&str]) -> Vec<String> {
        let mut names = Vec::new();
        for line in text.lines().map(str::trim) {
            let line = line.strip_prefix("if method == ").unwrap_or(line);
            if !line.starts_with("methods::") {
                continue;
            }
            let Some(head_end) = ends.iter().filter_map(|end| line.find(end)).min() else {
                continue;
            };
            for part in line[..head_end].split("methods::").skip(1) {
                let name: String = part
                    .chars()
                    .take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '_')
                    .collect();
                if !name.is_empty() {
                    names.push(name);
                }
            }
        }
        names
    }

    #[test]
    fn dispatched_methods_are_the_arms_of_handle() {
        let source = include_str!("rpc.rs");
        let start = source
            .find("pub async fn handle(")
            .expect("Rpc::handle in rpc.rs");
        let end = start
            + source[start..]
                .find("other => Err(CoreError::NotFound(")
                .expect("the method_not_found arm of Rpc::handle");
        let arms = constants(&source[start..end], &["=>", "{"]);
        let list_start = source.find("const DISPATCHED").expect("DISPATCHED");
        let list_end = list_start + source[list_start..].find("];").unwrap();
        let listed = constants(&source[list_start..list_end], &[","]);

        assert!(arms.len() > 30, "parsed too few arms: {arms:?}");
        let arm_set: BTreeSet<_> = arms.iter().collect();
        let listed_set: BTreeSet<_> = listed.iter().collect();
        assert_eq!(arm_set.len(), arms.len(), "a method has two arms");
        assert_eq!(
            listed_set.len(),
            listed.len(),
            "DISPATCHED repeats a method"
        );
        let missing: Vec<_> = arm_set.difference(&listed_set).collect();
        let extra: Vec<_> = listed_set.difference(&arm_set).collect();
        assert!(
            missing.is_empty() && extra.is_empty(),
            "DISPATCHED is out of step with Rpc::handle: missing {missing:?}, not dispatched {extra:?}"
        );
        assert_eq!(super::DISPATCHED.len(), listed.len());
    }

    #[test]
    fn dispatched_methods_are_sorted_and_unique() {
        let names = super::dispatched_methods();
        assert!(names.windows(2).all(|pair| pair[0] < pair[1]), "{names:?}");
        assert!(names.iter().any(|name| name == "hello"));
        assert!(names.iter().any(|name| name == "inbox.promote"));
    }

    #[test]
    fn side_titles_are_one_line_and_short() {
        assert_eq!(
            super::side_title("why  did we\npick sqlite?"),
            "why did we pick sqlite?"
        );
        let long = super::side_title(&"word ".repeat(30));
        assert_eq!(long.chars().count(), 60);
        assert!(long.ends_with('…'));
    }
}

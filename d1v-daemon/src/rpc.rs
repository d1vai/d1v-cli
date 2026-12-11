//! Client → daemon requests.

use std::{path::Path, sync::Arc};

use d1v_agent::title::PLACEHOLDER_TITLE;
use d1v_core::{CoreError, NewSession, Paths, Result, Services, SessionPatch, TaskFilter, new_id};
use d1v_proto::{
    AccountSetDefaultEnvParams, ApprovalsRespondParams, Delivery, EnvMergeParams, EnvStatusParams,
    EventsListParams, EventsListResult, EventsSubscribeParams, GrantsListResult,
    GrantsRevokeParams, HelloParams, HelloResult, MessageSource, ModelsListParams,
    PROTOCOL_VERSION, ProvidersRegisterParams, SessionRef, SessionState, SessionsCreateParams,
    SessionsGetResult, SessionsListParams, SessionsListResult, SessionsSendParams,
    SessionsUpdateParams, TaskRef, TasksListParams, TasksListResult, TasksPinParams,
    TasksTailParams, TitleSource, methods, notifications,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::{
    approvals::Approvals,
    env,
    external::Externals,
    hub::Conn,
    models::Models,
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
}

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
}

impl Rpc {
    /// Where session worktrees live: `<local root>/worktrees`.
    /// Resolved through symlinks (`/var` → `/private/var`) once it exists, so session
    /// directories are the paths tools and git report.
    pub fn worktrees_dir(&self) -> std::path::PathBuf {
        let dir = self.paths.root.join("worktrees");
        dir.canonicalize().unwrap_or(dir)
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
                if params.text.trim().is_empty() {
                    return Err(CoreError::Invalid("the message is empty".into()));
                }
                let delivery = match session.state {
                    SessionState::Running | SessionState::Waiting => params.delivery,
                    _ => Delivery::Queue,
                };
                store.push_inbox(&params.session_id, source_of(conn), &params.text, delivery)?;
                self.control.wake(&params.session_id);
                reply(json!({}))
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
                    ..SessionPatch::default()
                };
                let session = store.update_session(&params.session_id, patch)?;
                self.services.sink.session_changed(&session);
                reply(session)
            }
            methods::EVENTS_SUBSCRIBE => {
                let params: EventsSubscribeParams = parse(params)?;
                // Subscribe before replaying: an event appended in between arrives twice
                // and the client drops the duplicate by sequence number.
                conn.subscribe(params.session_id.as_deref());
                if let Some(session_id) = &params.session_id {
                    store.session(session_id)?;
                    for event in store.events(session_id, params.after_seq, 0)? {
                        conn.notify(notifications::EVENT, &event);
                    }
                }
                reply(json!({}))
            }
            methods::EVENTS_LIST => {
                let params: EventsListParams = parse(params)?;
                let limit = match params.limit {
                    0 => EVENTS_PAGE_LIMIT,
                    limit => limit.min(EVENTS_PAGE_LIMIT),
                };
                let mut events = store.events(&params.session_id, params.after_seq, limit + 1)?;
                let has_more = events.len() as u32 > limit;
                events.truncate(limit as usize);
                reply(EventsListResult { events, has_more })
            }
            methods::APPROVALS_RESPOND => {
                let params: ApprovalsRespondParams = parse(params)?;
                self.approvals.respond(
                    &params.session_id,
                    &params.approval_id,
                    params.decision,
                    source_of(conn),
                    params.feedback,
                )?;
                reply(json!({}))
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
                self.externals
                    .register(conn.id, params.provider, params.tools);
                reply(json!({}))
            }
            methods::MODELS_LIST => {
                let params: ModelsListParams = parse(params)?;
                reply(self.models.list(params.cwd.as_deref()).await)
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
            other => Err(CoreError::NotFound(format!("method {other}"))),
        }
    }
}

impl Rpc {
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

/// The relay speaks for the same user on another device; everything else on the
/// socket is the user at this Mac.
fn source_of(conn: &Conn) -> MessageSource {
    if conn.client() == "relay" {
        MessageSource::RemoteUser
    } else {
        MessageSource::User
    }
}

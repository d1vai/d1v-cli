//! Method names and their parameter and result types.
//!
//! Client → daemon requests are listed in [`methods`]; daemon → client notifications in
//! [`notifications`]; daemon → client requests (capability providers) in [`provider`].

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    Attachment, Decision, Delivery, Effort, Engine, Event, Grant, Mention, PermissionPreset,
    SessionId, SessionInfo, TaskId, TaskInfo, TaskKind, TaskState,
};

pub mod methods {
    pub const HELLO: &str = "hello";
    pub const SESSIONS_LIST: &str = "sessions.list";
    pub const SESSIONS_CREATE: &str = "sessions.create";
    pub const SESSIONS_GET: &str = "sessions.get";
    pub const SESSIONS_SEND: &str = "sessions.send";
    pub const SESSIONS_INTERRUPT: &str = "sessions.interrupt";
    pub const SESSIONS_ARCHIVE: &str = "sessions.archive";
    pub const SESSIONS_UPDATE: &str = "sessions.update";
    pub const EVENTS_SUBSCRIBE: &str = "events.subscribe";
    pub const EVENTS_LIST: &str = "events.list";
    pub const APPROVALS_RESPOND: &str = "approvals.respond";
    pub const SCHEDULES_LIST: &str = "schedules.list";
    pub const SCHEDULES_SAVE: &str = "schedules.save";
    pub const SCHEDULES_DELETE: &str = "schedules.delete";
    pub const SCHEDULES_RUN: &str = "schedules.run";
    pub const TASKS_LIST: &str = "tasks.list";
    pub const TASKS_GET: &str = "tasks.get";
    pub const TASKS_STOP: &str = "tasks.stop";
    pub const TASKS_STOP_SESSION: &str = "tasks.stop_session";
    pub const TASKS_RESTART: &str = "tasks.restart";
    pub const TASKS_TAIL: &str = "tasks.tail";
    pub const TASKS_PIN: &str = "tasks.pin";
    pub const GRANTS_LIST: &str = "grants.list";
    pub const GRANTS_REVOKE: &str = "grants.revoke";
    pub const PROVIDERS_REGISTER: &str = "providers.register";
    /// Params: `{}`; result: [`crate::ChromeStatus`].
    pub const CHROME_STATUS: &str = "chrome.status";
    /// Registers the native messaging host and makes the extension available.
    /// Params: [`crate::ChromeConnectParams`]; result: [`crate::ChromeStatus`].
    pub const CHROME_CONNECT: &str = "chrome.connect";
    pub const ACCOUNT_SWITCH: &str = "account.switch";
    pub const USAGE_LIST: &str = "usage.list";
    pub const MODELS_LIST: &str = "models.list";
    pub const ENV_STATUS: &str = "env.status";
    pub const ENV_MERGE: &str = "env.merge";
    pub const ACCOUNT_SET_DEFAULT_ENV: &str = "account.set_default_env";
    pub const ACCOUNT_CLEAR_DEFAULT_ENV: &str = "account.clear_default_env";
    pub const ACCOUNT_STATUS: &str = "account.status";
    pub const PROVIDERS_SAVE: &str = "providers.save";
    pub const PROVIDERS_REMOVE: &str = "providers.remove";
    pub const PROVIDERS_TEST: &str = "providers.test";
    pub const FILES_SEARCH: &str = "files.search";
    pub const COMMANDS_LIST: &str = "commands.list";
    pub const COMMANDS_EXPAND: &str = "commands.expand";
    pub const SESSIONS_FORK: &str = "sessions.fork";
    pub const SESSIONS_SIDE: &str = "sessions.side";
    pub const SESSIONS_COMPACT: &str = "sessions.compact";
    /// Params: [`crate::SessionsRewindParams`]; result: the `rewound` [`crate::Event`].
    pub const SESSIONS_REWIND: &str = "sessions.rewind";
    /// What a rewind would do to files, without doing it.
    /// Params: [`crate::SessionsRewindPreviewParams`]; result:
    /// [`crate::SessionsRewindPreviewResult`].
    pub const SESSIONS_REWIND_PREVIEW: &str = "sessions.rewind_preview";
    /// Params: [`crate::SessionRef`]; result: [`crate::InboxListResult`].
    pub const INBOX_LIST: &str = "inbox.list";
    /// Params: [`crate::InboxItemRef`]; result: the removed [`crate::InboxEntry`].
    pub const INBOX_CANCEL: &str = "inbox.cancel";
    /// Params: [`crate::InboxItemRef`]; result: the [`crate::InboxEntry`], now `steer`.
    pub const INBOX_PROMOTE: &str = "inbox.promote";
    /// Params: [`crate::ImportScanParams`]; result: [`crate::ImportScanResult`].
    pub const SESSIONS_IMPORT_SCAN: &str = "sessions.import_scan";
    /// Params: [`crate::SessionsImportParams`]; result: [`crate::SessionsImportResult`].
    pub const SESSIONS_IMPORT: &str = "sessions.import";
    /// Params: [`crate::McpListParams`]; result: [`crate::McpListResult`].
    pub const MCP_LIST: &str = "mcp.list";
    /// Params: [`crate::McpAddParams`]; result: `{}`.
    pub const MCP_ADD: &str = "mcp.add";
    /// Params: [`crate::McpServerRef`]; result: `{}`. The user's own servers only.
    pub const MCP_REMOVE: &str = "mcp.remove";
    /// Params: [`crate::McpSetEnabledParams`]; result: `{}`.
    pub const MCP_SET_ENABLED: &str = "mcp.set_enabled";
    /// Params: [`crate::McpApproveParams`]; result: `{}`.
    pub const MCP_APPROVE: &str = "mcp.approve";
    /// Params: [`crate::McpServerRef`] with `cwd`; result: `{}`.
    pub const MCP_REVOKE: &str = "mcp.revoke";
    /// For the server of D1V's own tools that a whole-turn agent starts, not for clients.
    /// Params: `{key}`; result: `{tools: [ToolDescriptor]}`.
    pub const AGENT_TOOLS_LIST: &str = "agent_tools.list";
    /// Params: `{key, name, arguments, meta}`; result: `{ok, output, image?: {media_type, data}}`.
    /// Closing the connection cancels the call.
    pub const AGENT_TOOLS_CALL: &str = "agent_tools.call";
    /// Cloud Computer. All but `remote.self` are for this computer's own clients.
    /// Params: `{}`; result: [`crate::RemoteStatus`], as for the other changes below.
    pub const REMOTE_STATUS: &str = "remote.status";
    /// Params: [`crate::RemoteEnableParams`].
    pub const REMOTE_ENABLE: &str = "remote.enable";
    /// Params: [`crate::RemoteDisableParams`].
    pub const REMOTE_DISABLE: &str = "remote.disable";
    /// Params: [`crate::RemoteSetParams`].
    pub const REMOTE_SET: &str = "remote.set";
    /// Params: [`crate::RemoteRespondParams`].
    pub const REMOTE_RESPOND: &str = "remote.respond";
    /// Params: [`crate::RemoteUpdateDeviceParams`].
    pub const REMOTE_UPDATE_DEVICE: &str = "remote.update_device";
    /// Params: [`crate::RemoteDeviceRef`].
    pub const REMOTE_REMOVE_DEVICE: &str = "remote.remove_device";
    /// For a connected device. Params: `{}`; result: [`crate::RemoteSelf`].
    pub const REMOTE_SELF: &str = "remote.self";
}

pub mod notifications {
    pub const SCHEDULES_CHANGED: &str = "schedules.changed";
    /// Params: [`crate::Event`].
    pub const EVENT: &str = "event";
    /// Params: [`crate::StreamDelta`].
    pub const STREAM_DELTA: &str = "stream.delta";
    /// Params: [`crate::SessionInfo`].
    pub const SESSION_CHANGED: &str = "session.changed";
    /// Params: [`crate::TaskInfo`].
    pub const TASK_CHANGED: &str = "task.changed";
    /// Params: [`crate::InboxChanged`].
    pub const INBOX_CHANGED: &str = "inbox.changed";
    /// Params: [`crate::RemoteStatus`]. To this computer's own clients only.
    pub const REMOTE_CHANGED: &str = "remote.changed";
    /// Params: [`crate::RemoteSelf`]. To a device whose level changed.
    pub const REMOTE_ACCESS_CHANGED: &str = "remote.access_changed";
}

pub mod provider {
    /// Daemon → client request. Params: [`super::ProviderCall`]; result: [`super::ProviderResult`].
    pub const CALL: &str = "provider.call";
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HelloParams {
    pub protocol: u32,
    /// `app`, `cli`, `helper`, `chrome` ...
    pub client: String,
    pub client_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HelloResult {
    pub protocol: u32,
    pub daemon_version: String,
    pub pid: u32,
    /// Every method this daemon dispatches, sorted, `hello` included. Absent from
    /// daemons that predate it: a client then learns what is missing from
    /// `method_not_found`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub methods: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SessionsListParams {
    #[serde(default)]
    pub include_archived: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionsCreateParams {
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub preset: PermissionPreset,
    #[serde(default)]
    pub engine: Engine,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    /// Work in a new git worktree of the repository containing `cwd`, on a branch of
    /// its own. `cwd` must be inside a git repository.
    #[serde(default)]
    pub worktree: bool,
    /// A linked subtask: the new session is told to report to this session, which
    /// gets a `<session-idle>` notice when the subtask's first turn ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_to: Option<SessionId>,
    /// Ignore the project's own configuration: see [`SessionInfo::bare`]. A daemon that
    /// predates the field ignores it, so check `bare` in the result.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bare: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionRef {
    pub session_id: SessionId,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionsGetResult {
    pub session: SessionInfo,
    /// Assistant text of the step in progress, if a turn is running.
    #[serde(default)]
    pub live_text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionsSendParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<DefaultModel>,
    pub session_id: SessionId,
    /// May be empty when there is at least one attachment.
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub delivery: Delivery,
    /// At most 10.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<Mention>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionsUpdateParams {
    pub session_id: SessionId,
    /// Sets `title_source` to `user`: the daemon stops retitling the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// A user-set emoji is kept from then on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emoji: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<PermissionPreset>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    /// Starts or ends planning (`SessionInfo::plan`). It cannot start while a turn runs. A
    /// daemon that predates the field ignores it, so check `plan` in the result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<bool>,
}

/// Subscribes this connection. Durable events after `after_seq` are replayed first,
/// then live ones follow. Without `session_id` the connection gets every session's
/// events from now on, with no replay.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct EventsSubscribeParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
    #[serde(default)]
    pub after_seq: u64,
    /// With `after_seq` 0: replay only about this many of the latest events instead of the
    /// whole log, starting at the beginning of a turn (never in the middle of one). The
    /// result says where the replay begins; older events come from `events.list` with
    /// `before_seq`. Ignored when `after_seq` is not 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EventsSubscribeResult {
    /// Sequence number of the first event replayed, or the one the next event will have when
    /// nothing was replayed. A client that had no events yet starts its log there.
    #[serde(default)]
    pub from_seq: u64,
    /// Events of the session exist before `from_seq`.
    #[serde(default)]
    pub has_earlier: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EventsListParams {
    pub session_id: SessionId,
    #[serde(default)]
    pub after_seq: u64,
    /// Instead of `after_seq`: the latest events before this sequence number (a page of
    /// history), oldest first and starting at the beginning of a turn. `has_more` then says
    /// whether even earlier events exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_seq: Option<u64>,
    /// Capped by the daemon at 500.
    #[serde(default)]
    pub limit: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EventsListResult {
    pub events: Vec<Event>,
    pub has_more: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ApprovalsRespondParams {
    pub session_id: SessionId,
    pub approval_id: String,
    pub decision: Decision,
    /// With `reject`: what to do instead. The call is refused with this text and the
    /// turn continues; a rejection without feedback ends the turn. Ignored otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct TasksListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<TaskKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<TaskState>,
    /// Finished tasks are included only when set.
    #[serde(default)]
    pub include_finished: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TaskRef {
    pub task_id: TaskId,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TasksTailParams {
    pub task_id: TaskId,
    /// Read from this byte offset; `None` reads the last `max_bytes`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
    #[serde(default)]
    pub max_bytes: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TasksTailResult {
    pub text: String,
    /// Pass back as `offset` to read what was written since.
    pub next_offset: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TasksPinParams {
    pub task_id: TaskId,
    pub pinned: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GrantsListResult {
    pub grants: Vec<Grant>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GrantsRevokeParams {
    pub grant_id: String,
}

/// A client offering tools the daemon cannot run itself (Chrome, simulator, desktop).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProvidersRegisterParams {
    /// `chrome`, `simulator`, `desktop`, `terminal`.
    pub provider: String,
    pub tools: Vec<ToolDescriptor>,
    /// Which one of several of its kind this is, e.g. the browser a `chrome` provider
    /// runs in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    /// Tells instances with the same name apart, and stays the same across connections.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolDescriptor {
    pub name: String,
    pub description: String,
    /// JSON Schema of the arguments.
    pub parameters: Value,
    /// True when the tool only reads and never needs approval.
    #[serde(default)]
    pub read_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProviderCall {
    pub session_id: SessionId,
    pub tool: String,
    pub arguments: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProviderResult {
    pub ok: bool,
    pub output: String,
    /// Base64 image, for tools that return a picture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// MIME type of `image`; PNG when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_mime: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionsListResult {
    pub sessions: Vec<SessionInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TasksListResult {
    pub tasks: Vec<TaskInfo>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ModelsListParams {
    #[serde(default)]
    pub include_agents: bool,
    /// Folder whose project environment (`.env` with a PAI key) is offered; `None` when
    /// no folder is chosen yet.
    #[serde(default)]
    pub cwd: Option<String>,
}

/// Where a provider entry comes from.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    Agent,
    /// PAI: the project key in the folder's `.env`, else the account's default project.
    Pai,
    /// A profile in `providers.json`.
    Profile,
}

/// The wire protocol a provider is spoken with.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ModelProtocol {
    Chat,
    Responses,
    Anthropic,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelEntry {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    /// The model accepts a reasoning effort (`low`, `medium`, `high`).
    #[serde(default)]
    pub supports_effort: bool,
    /// PAI lists the model as free of charge. Absent (false) for other providers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub free: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProviderModels {
    /// Profile id; `None` for the project's PAI key.
    pub id: Option<String>,
    pub name: String,
    pub kind: ProviderKind,
    pub available: bool,
    /// Why the provider is unavailable.
    #[serde(default)]
    pub reason: Option<String>,
    pub protocol: ModelProtocol,
    pub models: Vec<ModelEntry>,
    /// PAI only: true when PAI is available only through the account's default
    /// project (no key in the folder's `.env`). Omitted when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub account_default: bool,
    /// Profiles only: the endpoint, for editing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Profiles only: the protocol the profile asks for (`auto` unless set).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_protocol: Option<ProfileProtocol>,
    /// Profiles only: the models listed by hand; empty when the endpoint's list is used.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pinned_models: Vec<String>,
    /// Profiles only: true for the profile used when a folder has no PAI key.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_default: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DefaultModel {
    pub provider: Option<String>,
    pub model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelsListResult {
    pub providers: Vec<ProviderModels>,
    pub default: DefaultModel,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EnvStatusParams {
    pub cwd: String,
}

/// The project environment of a folder. Key names only, never values.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EnvStatusResult {
    pub env_file: bool,
    pub project_id: Option<String>,
    pub has_pai_key: bool,
    pub keys: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EnvVariable {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EnvMergeMode {
    /// Adds missing keys and fills empty ones; never overwrites a non-empty value.
    #[default]
    Fill,
    /// Also overwrites existing keys with the given (cloud-provisioned) values.
    Replace,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EnvMergeParams {
    pub cwd: String,
    pub variables: Vec<EnvVariable>,
    #[serde(default)]
    pub mode: EnvMergeMode,
}

/// Key names only.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct EnvMergeResult {
    pub added: Vec<String>,
    pub replaced: Vec<String>,
    pub kept: Vec<String>,
}

/// The account's default project environment: its PAI key is used by sessions whose
/// folder has no `D1V_PAI_API_KEY` and no default provider profile applies.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct AccountSetDefaultEnvParams {
    pub project_id: String,
    pub pai_api_key: String,
    /// PAI endpoint; the daemon's built-in PAI URL when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
}

/// Never prints the key.
impl std::fmt::Debug for AccountSetDefaultEnvParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountSetDefaultEnvParams")
            .field("project_id", &self.project_id)
            .field("pai_api_key", &"<redacted>")
            .field("base_url", &self.base_url)
            .finish()
    }
}

/// The protocol a provider profile asks for.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProfileProtocol {
    /// Chosen per model from the base URL and model id.
    #[default]
    Auto,
    Chat,
    Responses,
    Anthropic,
}

/// `providers.save`: adds a third-party provider profile, or changes one.
#[derive(Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ProvidersSaveParams {
    /// The profile to change; a new profile when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
    pub base_url: String,
    #[serde(default)]
    pub protocol: ProfileProtocol,
    /// The key. Absent or empty when changing a profile keeps its key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Models listed by hand; empty to use the endpoint's own list.
    #[serde(default)]
    pub models: Vec<String>,
    /// `true` makes it the default profile, `false` stops it being one, absent leaves
    /// that as it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub make_default: Option<bool>,
}

/// Never prints the key.
impl std::fmt::Debug for ProvidersSaveParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProvidersSaveParams")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("base_url", &self.base_url)
            .field("protocol", &self.protocol)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("models", &self.models)
            .field("make_default", &self.make_default)
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProvidersSaveResult {
    pub id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProvidersRemoveParams {
    pub id: String,
}

/// `providers.test`: lists an endpoint's models without saving anything.
#[derive(Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ProvidersTestParams {
    pub base_url: String,
    #[serde(default)]
    pub protocol: ProfileProtocol,
    /// The key to try; when absent or empty, the stored key of `id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// `bearer` sends an Anthropic-protocol key as a bearer token.
    #[serde(default)]
    pub bearer: bool,
}

/// Never prints the key.
impl std::fmt::Debug for ProvidersTestParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProvidersTestParams")
            .field("base_url", &self.base_url)
            .field("protocol", &self.protocol)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("id", &self.id)
            .field("bearer", &self.bearer)
            .finish()
    }
}

/// Result of `providers.test`. A failed test is a result, not an RPC error.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ProvidersTestResult {
    pub ok: bool,
    /// The models the endpoint listed, in its order.
    #[serde(default)]
    pub models: Vec<ModelEntry>,
    /// The protocol the endpoint would be spoken with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<ModelProtocol>,
    /// Why it failed; never contains the key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The account's default project, without its key.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AccountDefaultEnv {
    pub project_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
}

/// Result of `account.status`. Never carries a key.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AccountStatusResult {
    /// `null` when no default project is set.
    pub default_env: Option<AccountDefaultEnv>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hello_methods_are_optional_on_the_wire() {
        let old: HelloResult =
            serde_json::from_value(json!({"protocol": 1, "daemon_version": "0.1.0", "pid": 7}))
                .unwrap();
        assert_eq!(old.methods, None);
        assert_eq!(
            serde_json::to_value(&old).unwrap(),
            json!({"protocol": 1, "daemon_version": "0.1.0", "pid": 7})
        );
        let new: HelloResult = serde_json::from_value(json!({
            "protocol": 1, "daemon_version": "0.2.0", "pid": 7,
            "methods": ["hello", "sessions.list"]
        }))
        .unwrap();
        assert_eq!(
            new.methods.as_deref(),
            Some(&["hello".to_string(), "sessions.list".to_string()][..])
        );
    }
}

/// Another coding agent whose local conversations can be imported.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ImportSource {
    /// Claude Code: `~/.claude/projects/<folder>/<session>.jsonl`.
    ClaudeCode,
    /// Codex: `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl[.zst]`.
    Codex,
    /// OpenCode: the `session`, `message` and `part` tables of `opencode.db`.
    OpenCode,
    /// ZCode: the same tables in `~/.zcode/cli/db/db.sqlite`.
    ZCode,
    /// Pi: `~/.pi/agent/sessions/<folder>/*.jsonl`.
    Pi,
    /// Oh My Pi: `~/.omp/agent/sessions/<folder>/*.jsonl`.
    OhMyPi,
    /// Gemini CLI: `~/.gemini/tmp/<project>/chats/session-*.json[l]`.
    GeminiCli,
    /// GitHub Copilot CLI: `~/.copilot/session-state/<id>/events.jsonl`.
    CopilotCli,
}

impl ImportSource {
    /// Every source, in the order a client lists them.
    pub const ALL: [ImportSource; 8] = [
        Self::ClaudeCode,
        Self::Codex,
        Self::OpenCode,
        Self::GeminiCli,
        Self::CopilotCli,
        Self::Pi,
        Self::OhMyPi,
        Self::ZCode,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude_code",
            Self::Codex => "codex",
            Self::OpenCode => "open_code",
            Self::ZCode => "z_code",
            Self::Pi => "pi",
            Self::OhMyPi => "oh_my_pi",
            Self::GeminiCli => "gemini_cli",
            Self::CopilotCli => "copilot_cli",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex",
            Self::OpenCode => "OpenCode",
            Self::ZCode => "ZCode",
            Self::Pi => "Pi",
            Self::OhMyPi => "Oh My Pi",
            Self::GeminiCli => "Gemini CLI",
            Self::CopilotCli => "Copilot CLI",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ImportScanParams {
    pub source: ImportSource,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ImportScanResult {
    /// Most recently updated first.
    pub candidates: Vec<ImportCandidate>,
}

/// One conversation of the source.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ImportCandidate {
    pub source_id: String,
    pub title: String,
    /// The folder the conversation worked in, as the source recorded it.
    pub cwd: String,
    pub updated_at: crate::Millis,
    /// The D1V session it was imported into, while that session exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
    /// For an imported conversation: messages added at the source since, at most the
    /// import limit. 0 when nothing changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_messages: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionsImportParams {
    pub source: ImportSource,
    pub source_ids: Vec<String>,
    /// Model settings of the sessions created, as for `sessions.create`.
    #[serde(default)]
    pub preset: PermissionPreset,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionsImportResult {
    /// One per requested id, in order.
    pub results: Vec<ImportOutcome>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ImportStatus {
    /// A new D1V session.
    Created,
    /// New messages appended to the session of an earlier import.
    Updated,
    /// Imported before and nothing new since.
    Unchanged,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ImportOutcome {
    pub source_id: String,
    pub status: ImportStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
    /// Messages written to the session.
    #[serde(default)]
    pub messages: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A browser D1V knows how to connect.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChromeBrowser {
    pub id: String,
    pub name: String,
    /// It has been run on this machine.
    pub installed: bool,
    /// The native messaging host is registered with it and works.
    pub registered: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ChromeStatus {
    pub browsers: Vec<ChromeBrowser>,
    /// The browsers connected now, by name.
    pub connected: Vec<String>,
    /// The extension's Web Store page, once it is published.
    pub store_url: Option<String>,
    /// Until then: the folder to load unpacked, once `chrome.connect` has written it.
    pub extension_path: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ChromeConnectParams {
    /// A [`ChromeBrowser::id`]; absent or null means every installed browser.
    #[serde(default)]
    pub browser: Option<String>,
}

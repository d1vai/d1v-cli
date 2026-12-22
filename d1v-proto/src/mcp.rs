//! MCP servers: `mcp.*` requests. Definitions are shown as written in their file, with
//! `${VAR}` unexpanded and values that look like secrets replaced by `***`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{SessionId, TaskId};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct McpListParams {
    /// The folder whose project servers to include, an absolute path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Use this session's folder instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct McpListResult {
    pub servers: Vec<McpServerInfo>,
    /// Files that could not be read; their servers are not used.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum McpScope {
    /// The user's own `mcp.json` in the daemon's folder.
    User,
    /// `.mcp.json` of a project: untrusted until the user approves the definition.
    Project,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum McpServerState {
    /// A project server the user has not approved as it is defined now.
    PendingApproval,
    Disabled,
    /// A project server with the name of one of the user's: the user's is used.
    Shadowed,
    /// The definition cannot be used; see `error`.
    Invalid,
    /// Ready, not running: it starts when needed.
    Idle,
    Starting,
    Running,
    /// The last start failed or the server went away; see `error`.
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct McpServerInfo {
    pub name: String,
    pub scope: McpScope,
    pub state: McpServerState,
    /// `stdio` or `http`; absent when the definition is invalid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    pub definition: Value,
    /// Identifies the definition; `mcp.approve` takes it back.
    pub fingerprint: String,
    /// The file that defines it.
    pub source: String,
    /// The project an approval is for (project servers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<String>,
    /// Absent until the server was first asked for them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<McpToolInfo>>,
    /// Sessions that have the server running, each with a process or connection of its
    /// own, shown as a task.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connections: Vec<McpConnectionInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpToolInfo {
    /// The server's own name for it.
    pub name: String,
    /// Written by the server: data, not instructions.
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpConnectionInfo {
    pub session_id: SessionId,
    pub task_id: TaskId,
}

/// Adds one of the user's own servers.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct McpAddParams {
    pub name: String,
    /// `{command, args?, env?}` or `{type: "http", url, headers?}`, and `timeout?`.
    pub definition: Value,
    /// Replace a server of the same name instead of refusing.
    #[serde(default)]
    pub replace: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct McpServerRef {
    pub name: String,
    /// The folder whose project server is meant; absent for the user's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct McpSetEnabledParams {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct McpApproveParams {
    pub name: String,
    pub cwd: String,
    /// The definition the user saw; refused when the file has another one by now.
    pub fingerprint: String,
}

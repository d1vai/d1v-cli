//! D1V's own tools for an agent that runs whole turns with tools of its own (Claude Code,
//! Codex and the like): what it cannot do by itself. Files, commands and searches it has;
//! other sessions, tasks that outlive its process and the tools of connected clients (the
//! app's browser and simulator, Chrome) only D1V has.
//!
//! A call goes through the same checks as one of D1V's own agent. The agent records it.

use std::{path::PathBuf, sync::Arc};

use d1v_core::{Approver, CancellationToken, Services, ToolContext, ToolOutput};
use d1v_proto::{PermissionPreset, SessionInfo, ToolDescriptor};
use serde_json::{Value, json};

use crate::{
    agent::{Action, Agent, MAIN_AGENT, Planned},
    bus::{SESSION_READ_TOOL, SESSION_SEND_TOOL, SESSIONS_LIST_TOOL},
    connect_browser::CONNECT_BROWSER_TOOL,
};

/// `shell` in the background. A command the agent leaves running ends with its process,
/// which is the end of the turn; a task goes on and is shown in D1V.
pub const TASK_START_TOOL: &str = "task_start";

const TASK_TOOLS: [&str; 2] = ["task_output", "task_stop"];
const SESSION_TOOLS: [&str; 3] = [SESSIONS_LIST_TOOL, SESSION_SEND_TOOL, SESSION_READ_TOOL];
/// Leaves room for the prefix an agent adds: providers take names of 64 characters.
const MAX_NAME: usize = 48;

/// One call of a lent tool.
pub struct LentCall {
    pub turn_id: String,
    pub name: String,
    pub arguments: Value,
    pub approver: Arc<dyn Approver>,
    pub cancel: CancellationToken,
}

/// The tool a call of `name` is in D1V's own terms, with its arguments.
pub fn plain(name: &str, arguments: &Value) -> (String, Value) {
    let mut arguments = if arguments.is_object() {
        arguments.clone()
    } else {
        json!({})
    };
    if name != TASK_START_TOOL {
        return (name.into(), arguments);
    }
    if let Some(summary) = arguments
        .as_object_mut()
        .and_then(|all| all.remove("summary"))
    {
        arguments["description"] = summary;
    }
    arguments["run_in_background"] = json!(true);
    ("shell".into(), arguments)
}

/// `summary` is `shell`'s `description`: Copilot reports a call with an argument of that name
/// under its text instead of the tool's name.
fn task_start() -> ToolDescriptor {
    ToolDescriptor {
        name: TASK_START_TOOL.into(),
        description: "Start a shell command as a background task of D1V and return its task id. Use it for dev servers, watchers and long jobs that must go on after your turn: a command you start in the background with your own shell tool does not outlive you. The user sees the task in D1V, and you are told in a new message when it ends. Read its output with task_output, stop it with task_stop. Do not poll.".into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "Shell command string to execute"},
                "summary": {"type": "string", "description": "What the command does, 5-10 words (shown to the user)."},
                "workdir": {"type": "string", "description": "Working directory (default: the session directory)."}
            },
            "required": ["command"],
            "additionalProperties": false
        }),
        read_only: false,
    }
}

fn fits(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

impl Agent {
    /// What a session's agent can be given right now; empty when nothing would be of use.
    pub fn lent_tools(&self, session: &SessionInfo) -> Vec<ToolDescriptor> {
        let side = session.side_of.is_some();
        let only_looks = side || session.effective_preset() == PermissionPreset::ReadOnly;
        let own = self.tools_for(side);
        let mut names: Vec<&str> = Vec::new();
        let mut found = Vec::new();
        if !only_looks && own.get("shell").is_some() {
            found.push(task_start());
            names.extend(TASK_TOOLS);
        }
        if side {
            names.push(crate::bus::SEND_TO_PARENT_TOOL);
        } else if self
            .bus
            .others(&session.id)
            .is_ok_and(|all| !all.is_empty())
        {
            names.extend(SESSION_TOOLS);
        }
        if !self.services.external.browser_connected() {
            names.push(CONNECT_BROWSER_TOOL);
        }
        let known = names.into_iter().filter_map(|name| own.get(name));
        found.extend(known.map(|tool| tool.descriptor()));
        for tool in self.services.external.descriptors() {
            // As for D1V's own agent, a client cannot stand in for a built-in tool.
            let taken = own.get(&tool.name).is_some()
                || tool.name == TASK_START_TOOL
                || tool.name == crate::bus::SEND_TO_PARENT_TOOL;
            if !taken
                && !crate::deferred::is_mcp(&tool.name)
                && fits(&tool.name)
                && (tool.read_only || !only_looks)
            {
                found.push(tool);
            }
        }
        found
    }

    /// Runs a call of a lent tool: checked and approved like one of D1V's own agent, with
    /// the session's preset as it is now.
    pub async fn lend(&self, session: &SessionInfo, call: LentCall) -> ToolOutput {
        let offered = self.lent_tools(session);
        let Some(tool) = offered.iter().find(|tool| tool.name == call.name) else {
            return ToolOutput::error(format!(
                "The tool \"{}\" is not available in this session now.",
                call.name
            ));
        };
        let side = session.side_of.is_some();
        let (name, input) = plain(&call.name, &call.arguments);
        let planned = Planned {
            call_id: String::new(),
            action: match self.tools_for(side).get(&name) {
                Some(tool) => Action::Local(tool),
                None => Action::External {
                    read_only: tool.read_only,
                },
            },
            name,
            alias_of: None,
            arguments: input.clone(),
            input,
            exclusive: false,
        };
        let ctx = ToolContext {
            session_id: session.id.clone(),
            turn_id: call.turn_id,
            agent_path: vec![MAIN_AGENT.to_string()],
            cwd: PathBuf::from(&session.cwd),
            preset: session.effective_preset(),
            may_write: !side,
            cancel: call.cancel,
            services: Services {
                approver: call.approver,
                ..self.services.clone()
            },
        };
        let output = self.act(&ctx, &planned).await;
        self.cap_output(output)
    }
}

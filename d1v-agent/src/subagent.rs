//! The `subagent` tool (spec section 8): a child loop with a fresh context, its events in
//! the same session log under its own agent path, registered as a virtual task.

use std::sync::{Arc, Weak};

use async_trait::async_trait;
use d1v_core::{CancellationToken, Tool, ToolContext, ToolOutput, VirtualTask};
use d1v_proto::{
    EventBody, Lifetime, MessageSource, Origin, TaskKind, TaskState, ToolDescriptor, TurnOutcome,
    Wake,
};
use serde_json::{Value, json};

use crate::{
    agent::{Agent, ExternalAccess, Run, RunResult},
    prompt::{PromptRole, SubagentKind},
};

pub const SUBAGENT_TOOL: &str = "subagent";
/// OC's text for a child that ended without text.
pub const NO_TEXT: &str = "Subagent completed without a text response.";

pub struct SubagentTool {
    agent: Weak<Agent>,
}

impl SubagentTool {
    pub(crate) fn new(agent: Weak<Agent>) -> Self {
        Self { agent }
    }
}

struct Args {
    description: String,
    prompt: String,
    kind: SubagentKind,
    background: bool,
}

fn parse(arguments: &Value) -> Result<Args, String> {
    let text = |name: &str| {
        arguments
            .get(name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };
    let description =
        text("description").ok_or("invalid arguments: `description` must be a non-empty string")?;
    let prompt = text("prompt").ok_or("invalid arguments: `prompt` must be a non-empty string")?;
    let kind = match text("type") {
        None => SubagentKind::General,
        Some(name) => SubagentKind::parse(&name).ok_or_else(|| {
            format!("invalid arguments: `type` must be \"explore\", \"general\" or \"plan\", not \"{name}\"")
        })?,
    };
    let background = match arguments.get("background") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(flag)) if flag == "true" => true,
        Some(Value::String(flag)) if flag == "false" || flag.is_empty() => false,
        Some(_) => return Err("invalid arguments: `background` must be a boolean".into()),
    };
    Ok(Args {
        description,
        prompt,
        kind,
        background,
    })
}

#[async_trait]
impl Tool for SubagentTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: SUBAGENT_TOOL.into(),
            description: "Start a subagent with a fresh context to work on one self-contained task. `explore` searches and reads, `plan` designs an approach, both without changing anything; `general` can change files and run commands. Include all the context the subagent needs in `prompt`. By default the call waits and returns the subagent's final report. With `background: true` it returns a task id at once and the report arrives later as a system notification: do not poll or wait for it.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "description": {"type": "string", "description": "A short 3-5 word label for the task, shown to the user."},
                    "prompt": {"type": "string", "description": "The task for the subagent, with all the context it needs."},
                    "type": {"type": "string", "enum": ["explore", "general", "plan"], "description": "Which kind of subagent to start."},
                    "background": {"type": "boolean", "description": "Return immediately and deliver the report later as a notification."}
                },
                "required": ["description", "prompt", "type"],
                "additionalProperties": false
            }),
            read_only: false,
        }
    }

    async fn call(&self, ctx: &ToolContext, arguments: Value) -> ToolOutput {
        let Some(agent) = self.agent.upgrade() else {
            return ToolOutput::error("The agent is shutting down.");
        };
        if ctx.agent_path.len() > 1 {
            return ToolOutput::error(
                "Subagent depth limit reached (1): a subagent cannot start subagents.",
            );
        }
        let args = match parse(&arguments) {
            Ok(args) => args,
            Err(error) => return ToolOutput::error(error),
        };
        agent
            .spawn_subagent(
                ctx,
                args.kind,
                args.description,
                args.prompt,
                args.background,
            )
            .await
    }
}

impl Agent {
    async fn spawn_subagent(
        self: Arc<Self>,
        ctx: &ToolContext,
        kind: SubagentKind,
        description: String,
        prompt: String,
        background: bool,
    ) -> ToolOutput {
        let index = self.next_subagent_index(&ctx.session_id);
        let mut path = ctx.agent_path.clone();
        path.push(format!("{}#{index}", kind.name()));

        // A background subagent outlives the turn; a foreground one stops with it.
        let cancel = if background {
            CancellationToken::new()
        } else {
            ctx.cancel.child_token()
        };
        let task = VirtualTask {
            kind: TaskKind::Subagent,
            title: description.clone(),
            origin: Origin {
                session_id: ctx.session_id.clone(),
                turn_id: Some(ctx.turn_id.clone()),
                agent_path: path.clone(),
            },
            wake: if background { Wake::Origin } else { Wake::None },
            lifetime: if background {
                Lifetime::Session
            } else {
                Lifetime::Turn
            },
        };
        let info = match self
            .services
            .tasks
            .register_virtual(task, cancel.clone())
            .await
        {
            Ok(info) => info,
            Err(error) => {
                return ToolOutput::error(format!("could not start the subagent: {error}"));
            }
        };

        let may_write = kind.may_write() && ctx.may_write;
        let tools = if kind.may_write() {
            self.base_tools.clone()
        } else {
            self.base_tools.filtered(|tool| tool.read_only)
        };
        let run = Run {
            session_id: ctx.session_id.clone(),
            turn_id: ctx.turn_id.clone(),
            path: path.clone(),
            role: PromptRole::Subagent(kind),
            tools,
            external: if kind.may_write() {
                ExternalAccess::All
            } else {
                ExternalAccess::ReadOnly
            },
            may_write,
            cancel: cancel.clone(),
        };
        // The child's first message is the task; in its own log it is shown as is.
        self.append(
            &ctx.session_id,
            &path,
            EventBody::Message {
                source: MessageSource::System,
                text: prompt,
            },
        );

        let task_id = info.id.clone();
        let agent = self.clone();
        // Spawned so the task is always finished, even when the waiting tool call is
        // dropped by an interrupt (the child then sees its cancelled token).
        let handle = tokio::spawn(async move {
            let slots = agent.subagent_slots.clone();
            let permit = tokio::select! {
                permit = slots.acquire_owned() => permit.ok(),
                _ = run.cancel.cancelled() => None,
            };
            let result = match permit {
                Some(_permit) => agent.run_loop(run).await,
                None => RunResult {
                    outcome: TurnOutcome::Interrupted,
                    wrap_up: None,
                    usage: Default::default(),
                    final_text: String::new(),
                    error: None,
                },
            };
            let (state, note) = match result.outcome {
                TurnOutcome::Completed | TurnOutcome::StepLimit => (
                    TaskState::Succeeded,
                    if result.final_text.trim().is_empty() {
                        NO_TEXT.to_string()
                    } else {
                        result.final_text.clone()
                    },
                ),
                TurnOutcome::Failed => (
                    TaskState::Failed,
                    format!(
                        "Subagent failed before it finished: {}",
                        result.error.clone().unwrap_or_default()
                    ),
                ),
                TurnOutcome::Interrupted => (
                    TaskState::Stopped,
                    "Subagent was stopped before it finished.".to_string(),
                ),
            };
            if let Err(error) = agent
                .services
                .tasks
                .finish_virtual(&task_id, state, &note)
                .await
            {
                tracing::warn!(task_id, %error, "could not finish the subagent task");
            }
            (state, note)
        });

        let detail = json!({ "task_id": info.id, "agent_path": path });
        if background {
            return ToolOutput::ok(format!(
                "The subagent is working in the background (task id: {}). You will receive a system notification with its final report when it finishes.\nDO NOT sleep, poll, proactively check on its progress, or duplicate this subagent's work.\nWork on non-overlapping tasks, or briefly tell the user what you launched and end your response.",
                info.id
            ))
            .with_detail(detail);
        }
        match handle.await {
            Ok((TaskState::Succeeded, note)) => ToolOutput::ok(note).with_detail(detail),
            Ok((_, note)) => ToolOutput::error(note).with_detail(detail),
            Err(error) => {
                ToolOutput::error(format!("the subagent crashed: {error}")).with_detail(detail)
            }
        }
    }
}

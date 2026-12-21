//! The `subagent` tool (spec section 8): a child loop with a fresh context, its events in
//! the same session log under its own agent path.
//!
//! Subagents always run in the background (OC and DSH): each round of work is a virtual
//! task of the supervisor, so it shows on the background-tasks page tagged with its
//! origin, and the call returns at once. When a round ends, the parent session receives
//! a `<background-result kind="subagent">` notice and is woken for it. Calling the tool
//! again with the subagent's `id` sends a follow-up: it joins a running round at its
//! next step, or starts a new round of a finished subagent, which keeps its context.

use std::sync::{Arc, Weak};

use async_trait::async_trait;
use d1v_core::{CancellationToken, TaskFilter, Tool, ToolContext, ToolOutput, VirtualTask, new_id};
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

const DESCRIPTION: &str = "Start a subagent: another agent with a fresh context that works on one task in the background while you continue. Delegation is costly: the subagent knows only the brief you write, you see only its final report, and its mistakes come back sounding just as sure as its findings. Use it for independent work that can run in parallel, for a side task that should not block you, or for searching and reading widely when only the conclusion matters. Do the work yourself when it takes a handful of tool calls or is a lookup whose target you already know; when in doubt, do not spawn. `explore` searches and reads, `plan` designs an approach, both without changing anything; `general` can change files and run commands. Write `prompt` like a handover to a peer: the goal, what is already ruled out, the files worth reading, an explicit narrow scope, and what done looks like. The call returns the subagent's id at once; you receive a `<background-result kind=\"subagent\">` message when it finishes. Do not poll, sleep or wait for it, never predict or invent its result, and do not also do the delegated work yourself. To send a follow-up or more work to a running or finished subagent, call this tool again with its `id` and the message in `prompt` instead of starting a new one.";

/// One subagent of a session, by name (`explore#2`).
pub(crate) struct Child {
    kind: SubagentKind,
    description: String,
    /// The task of the round in progress; `None` while idle.
    running: Option<String>,
    /// The task of the latest round, so the model may name the child by it.
    last_task: String,
    /// Follow-ups waiting for the running round's next step.
    follow_ups: Vec<String>,
}

pub struct SubagentTool {
    agent: Weak<Agent>,
}

impl SubagentTool {
    pub(crate) fn new(agent: Weak<Agent>) -> Self {
        Self { agent }
    }
}

struct Args {
    description: Option<String>,
    prompt: String,
    kind: Option<SubagentKind>,
    id: Option<String>,
}

fn parse(arguments: &Value) -> Result<Args, String> {
    let text = |name: &str| {
        arguments
            .get(name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty() && *text != "undefined" && *text != "null")
            .map(str::to_string)
    };
    let id = text("id");
    let prompt = text("prompt").ok_or("invalid arguments: `prompt` must be a non-empty string")?;
    let description = text("description");
    if id.is_none() && description.is_none() {
        return Err("invalid arguments: `description` must be a non-empty string".into());
    }
    let kind = match text("type") {
        None => None,
        Some(name) => Some(SubagentKind::parse(&name).ok_or_else(|| {
            format!("invalid arguments: `type` must be \"explore\", \"general\" or \"plan\", not \"{name}\"")
        })?),
    };
    Ok(Args {
        description,
        prompt,
        kind,
        id,
    })
}

#[async_trait]
impl Tool for SubagentTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: SUBAGENT_TOOL.into(),
            description: DESCRIPTION.into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "description": {"type": "string", "description": "A short 3-5 word label for the task, shown to the user."},
                    "prompt": {"type": "string", "description": "The brief for a new subagent, with all the context it needs; or the follow-up message when `id` is given."},
                    "type": {"type": "string", "enum": ["explore", "general", "plan"], "description": "Which kind of subagent to start (default general)."},
                    "id": {"type": "string", "description": "Send a follow-up to an existing subagent of this session, running or finished, by the id its start returned. Omit to start a new one."}
                },
                "required": ["prompt"],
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
                "Subagent depth limit reached (1): a subagent cannot start subagents. Do the work directly.",
            );
        }
        let args = match parse(&arguments) {
            Ok(args) => args,
            Err(error) => return ToolOutput::error(error),
        };
        match args.id {
            Some(id) => agent.follow_up(ctx, &id, args.prompt).await,
            None => {
                agent
                    .spawn_subagent(
                        ctx,
                        args.kind.unwrap_or(SubagentKind::General),
                        args.description.unwrap_or_default(),
                        args.prompt,
                    )
                    .await
            }
        }
    }
}

/// `"` and `<` `>` `&` escaped for an XML attribute.
fn attribute(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\n', " ")
}

impl Agent {
    fn active_subagents(&self, session_id: &str) -> usize {
        self.children
            .lock()
            .unwrap()
            .iter()
            .filter(|((session, _), child)| session == session_id && child.running.is_some())
            .count()
    }

    pub(crate) fn limit_reached(&self, session_id: &str) -> Option<ToolOutput> {
        let limit = self.config.subagent_concurrency.max(1);
        (self.active_subagents(session_id) >= limit).then(|| {
            ToolOutput::error(format!(
                "Subagent limit reached: {limit} subagents of this session are already running. Wait for one to finish (its result arrives as a message), send more work to a running one by its id, or do this yourself."
            ))
        })
    }

    async fn spawn_subagent(
        self: Arc<Self>,
        ctx: &ToolContext,
        kind: SubagentKind,
        description: String,
        prompt: String,
    ) -> ToolOutput {
        if let Some(refusal) = self.limit_reached(&ctx.session_id) {
            return refusal;
        }
        let index = self.next_subagent_index(&ctx.session_id);
        let name = format!("{}#{index}", kind.name());
        self.children.lock().unwrap().insert(
            (ctx.session_id.clone(), name.clone()),
            Child {
                kind,
                description,
                running: None,
                last_task: String::new(),
                follow_ups: Vec::new(),
            },
        );
        self.start_round(ctx, &name, prompt, true).await
    }

    /// A follow-up by name (`explore#2`) or by the task id of one of its rounds.
    async fn follow_up(self: Arc<Self>, ctx: &ToolContext, id: &str, prompt: String) -> ToolOutput {
        let name = {
            let mut children = self.children.lock().unwrap();
            let by_task = children
                .iter()
                .find(|((session, _), child)| {
                    session == &ctx.session_id
                        && (child.last_task == id || child.running.as_deref() == Some(id))
                })
                .map(|((_, name), _)| name.clone());
            let name = by_task.unwrap_or_else(|| id.to_string());
            let key = (ctx.session_id.clone(), name.clone());
            if !children.contains_key(&key) {
                // Not seen since the daemon started: known if its events are in the log.
                let path = [ctx.agent_path.clone(), vec![name.clone()]].concat();
                let kind = name
                    .split_once('#')
                    .and_then(|(kind, _)| SubagentKind::parse(kind));
                // Not one a rewind undid: its context would be gone.
                let events = self
                    .services
                    .store
                    .events(&ctx.session_id, 0, 0)
                    .unwrap_or_default();
                let logged = !crate::rewind::visible_on(&events, &path).is_empty();
                match kind.filter(|_| logged) {
                    Some(kind) => {
                        children.insert(
                            key.clone(),
                            Child {
                                kind,
                                description: format!("Follow-up to {name}"),
                                running: None,
                                last_task: String::new(),
                                follow_ups: Vec::new(),
                            },
                        );
                    }
                    None => {
                        return ToolOutput::error(format!(
                            "No subagent \"{id}\" in this session. Use the id a subagent call returned, or omit `id` to start a new one."
                        ));
                    }
                }
            }
            let child = children.get_mut(&key).expect("inserted above");
            if let Some(task) = &child.running {
                // OC: a follow-up to a running child joins its current run.
                child.follow_ups.push(prompt);
                return ToolOutput::ok(format!(
                    "Sent to subagent {name}, which is still running (task id: {task}); it reads your message at its next step. You will receive a <background-result kind=\"subagent\" id=\"{name}\"> message when it finishes. Do not poll or wait for it."
                ))
                .with_detail(json!({ "task_id": task, "subagent_id": name }));
            }
            name
        };
        if let Some(refusal) = self.limit_reached(&ctx.session_id) {
            return refusal;
        }
        self.start_round(ctx, &name, prompt, false).await
    }

    /// Follow-ups waiting for this subagent's next step.
    pub(crate) fn take_follow_ups(&self, run: &Run) -> Vec<String> {
        let Some(name) = run.path.last() else {
            return Vec::new();
        };
        self.children
            .lock()
            .unwrap()
            .get_mut(&(run.session_id.clone(), name.clone()))
            .map(|child| std::mem::take(&mut child.follow_ups))
            .unwrap_or_default()
    }

    /// Starts one round of work of a subagent as a background task and returns at once.
    async fn start_round(
        self: Arc<Self>,
        ctx: &ToolContext,
        name: &str,
        message: String,
        first: bool,
    ) -> ToolOutput {
        let key = (ctx.session_id.clone(), name.to_string());
        let Some((kind, description)) = self
            .children
            .lock()
            .unwrap()
            .get(&key)
            .map(|child| (child.kind, child.description.clone()))
        else {
            return ToolOutput::error(format!("No subagent \"{name}\" in this session."));
        };
        let mut path = ctx.agent_path.clone();
        path.push(name.to_string());

        // Outlives the parent's turn; stopped by `tasks.stop` or when the session ends.
        let cancel = CancellationToken::new();
        let task = VirtualTask {
            kind: TaskKind::Subagent,
            title: description.clone(),
            origin: Origin {
                session_id: ctx.session_id.clone(),
                turn_id: Some(ctx.turn_id.clone()),
                agent_path: path.clone(),
            },
            wake: Wake::Origin,
            lifetime: Lifetime::Session,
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
        if let Some(child) = self.children.lock().unwrap().get_mut(&key) {
            child.running = Some(info.id.clone());
            child.last_task = info.id.clone();
        }

        let may_write = kind.may_write() && ctx.may_write;
        let tools = if kind.may_write() {
            self.base_tools.clone()
        } else {
            self.base_tools.filtered(|tool| tool.read_only)
        };
        // Each round has its own turn id: the tasks it starts end with the round, not
        // with the parent's turn.
        let round_turn = new_id("turn");
        let run = Run {
            route: None,
            session_id: ctx.session_id.clone(),
            turn_id: round_turn.clone(),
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
                text: message,
                attachments: Vec::new(),
                mentions: Vec::new(),
            },
        );

        let task_id = info.id.clone();
        let agent = self.clone();
        let child_name = name.to_string();
        let round_description = description.clone();
        tokio::spawn(async move {
            let result = loop {
                let result = agent.run_loop(run.clone()).await;
                // A follow-up that arrived after the last step starts another pass of
                // the same round; otherwise the child goes idle, atomically, so a later
                // follow-up starts a new round.
                let mut children = agent.children.lock().unwrap();
                let Some(child) = children.get_mut(&key) else {
                    break result;
                };
                if result.outcome == TurnOutcome::Completed
                    && !child.follow_ups.is_empty()
                    && !run.cancel.is_cancelled()
                {
                    continue;
                }
                child.running = None;
                break result;
            };
            if let Err(error) = agent
                .services
                .tasks
                .stop_turn(&run.session_id, &round_turn)
                .await
            {
                tracing::warn!(%error, "could not stop the subagent's tasks");
            }
            let (state, envelope) =
                agent.result_notice(&run, &child_name, &task_id, &round_description, &result);
            if let Err(error) = agent
                .services
                .tasks
                .finish_virtual(&task_id, state, &envelope)
                .await
            {
                tracing::warn!(task_id, %error, "could not finish the subagent task");
            }
        });

        let detail = json!({ "task_id": info.id, "agent_path": path, "subagent_id": name });
        let opening = if first {
            format!(
                "Subagent {name} is working in the background (task id: {}).",
                info.id
            )
        } else {
            format!(
                "Subagent {name} is working on your follow-up in the background (task id: {}).",
                info.id
            )
        };
        ToolOutput::ok(format!(
            "{opening} You will receive a <background-result kind=\"subagent\" id=\"{name}\"> message when it finishes.\nDO NOT sleep, poll, check on its progress, predict its result, or do its work yourself.\nWork on non-overlapping tasks, or briefly tell the user what you started and end your response; if asked before the result arrives, say it is still running.\nTo send it follow-ups or change its instructions, call subagent again with id \"{name}\"."
        ))
        .with_detail(detail)
    }

    /// The task state and the `<background-result>` notice for the parent (OC envelope,
    /// DSH first line by stop reason, then the child's final text).
    fn result_notice(
        &self,
        run: &Run,
        name: &str,
        task_id: &str,
        description: &str,
        result: &RunResult,
    ) -> (TaskState, String) {
        let (state, attr, first) = match result.outcome {
            TurnOutcome::Completed => (
                TaskState::Succeeded,
                "completed",
                format!(
                    "Background subagent {name} finished and will do no further work unless you send it more."
                ),
            ),
            TurnOutcome::StepLimit => (
                TaskState::Succeeded,
                "completed",
                format!("Background subagent {name} ran out of room before it finished."),
            ),
            TurnOutcome::Failed => (
                TaskState::Failed,
                "error",
                format!(
                    "Background subagent {name} failed before it finished: {}",
                    result.error.clone().unwrap_or_default()
                ),
            ),
            TurnOutcome::Interrupted => (
                TaskState::Stopped,
                "cancelled",
                format!("Background subagent {name} was stopped before it finished."),
            ),
        };
        let text = if result.final_text.trim().is_empty() {
            NO_TEXT.to_string()
        } else {
            result.final_text.trim().to_string()
        };
        let mut body = format!("{first}\n\n{text}");
        // OC: background work the child left running is listed after its text.
        let filter = TaskFilter {
            session_id: Some(run.session_id.clone()),
            ..TaskFilter::default()
        };
        let running: Vec<String> = self
            .services
            .tasks
            .list(&filter)
            .unwrap_or_default()
            .into_iter()
            .filter(|task| {
                task.id != task_id
                    && task.origin.agent_path == run.path
                    && !task.state.is_terminal()
            })
            .map(|task| format!("- {} ({})", task.title, task.id))
            .collect();
        if !running.is_empty() {
            body.push_str("\n\nStill running in the background:\n");
            body.push_str(&running.join("\n"));
        }
        (
            state,
            format!(
                "<background-result kind=\"subagent\" id=\"{}\" task_id=\"{task_id}\" state=\"{attr}\" description=\"{}\">\n{body}\n</background-result>",
                attribute(name),
                attribute(description)
            ),
        )
    }
}

#[cfg(test)]
impl Agent {
    fn test_context(&self, session_id: &str) -> ToolContext {
        ToolContext {
            session_id: session_id.into(),
            turn_id: "turn_test".into(),
            agent_path: vec!["main".into()],
            cwd: std::env::temp_dir(),
            preset: d1v_proto::PermissionPreset::Ask,
            may_write: true,
            cancel: CancellationToken::new(),
            services: self.services.clone(),
        }
    }

    pub(crate) async fn follow_up_for_tests(
        self: &Arc<Self>,
        session_id: &str,
        id: &str,
        prompt: &str,
    ) -> ToolOutput {
        let ctx = self.test_context(session_id);
        self.clone().follow_up(&ctx, id, prompt.into()).await
    }

    pub(crate) async fn spawn_for_tests(
        self: &Arc<Self>,
        session_id: &str,
        description: &str,
        prompt: &str,
    ) -> ToolOutput {
        let ctx = self.test_context(session_id);
        self.clone()
            .spawn_subagent(
                &ctx,
                SubagentKind::General,
                description.into(),
                prompt.into(),
            )
            .await
    }

    pub(crate) fn pretend_running_subagent(&self, session_id: &str, name: &str, task_id: &str) {
        self.children.lock().unwrap().insert(
            (session_id.into(), name.into()),
            Child {
                kind: SubagentKind::General,
                description: "test".into(),
                running: Some(task_id.into()),
                last_task: task_id.into(),
                follow_ups: Vec::new(),
            },
        );
    }

    pub(crate) fn queued_follow_ups(&self, session_id: &str, name: &str) -> Vec<String> {
        self.children
            .lock()
            .unwrap()
            .get(&(session_id.to_string(), name.to_string()))
            .map(|child| child.follow_ups.clone())
            .unwrap_or_default()
    }
}

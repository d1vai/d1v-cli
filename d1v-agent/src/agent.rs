//! The turn loop (spec section 1): model ⇄ tools until the model stops, with DSH-style
//! tool scheduling, OC-style finish-reason handling, retries and compaction.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use d1v_core::{
    ApprovalAnswer, Approver, CancellationToken, ChatMessage, ChatRequest, ChatResponse, CoreError,
    FinishReason, ImagePart, LlmError, ResolvedModel, Services, SessionPatch, SessionTools, Tool,
    ToolContext, ToolOutput, ToolRegistry, new_id,
};
use d1v_proto::{
    Approval, Decision, Event, EventBody, MessageSource, PermissionPreset, ProviderCall,
    SessionInfo, SessionState, StreamChannel, StreamDelta, ToolDescriptor, ToolStatus, TurnOutcome,
    Usage, WrapUp,
};
use futures_util::StreamExt;
use serde_json::Value;
use tokio::sync::Notify;

use crate::{
    bus::{
        SESSION_READ_TOOL, SESSION_SEND_TOOL, SESSIONS_LIST_TOOL, SessionBus, SessionReadTool,
        SessionSendTool, SessionsListTool,
    },
    catalog, compaction,
    connect_browser::{CONNECT_BROWSER_TOOL, ConnectBrowserTool},
    history::{self, History, NOT_DISPATCHED, SYSTEM_PREFIX},
    prompt::{self, Environment, PromptRole},
    repair,
    subagent::SubagentTool,
    transport,
    wrap_up::{self, WRAP_UP_TOOL, WrapUpTool},
};

pub const MAIN_AGENT: &str = "main";

/// OC `MAX_STEPS_PROMPT`.
pub const MAX_STEPS_PROMPT: &str = "CRITICAL - MAXIMUM STEPS REACHED

The maximum number of steps allowed for this task has been reached. Tools are disabled until next user input. Respond with text only.

STRICT REQUIREMENTS:
1. Do NOT make any tool calls (no reads, writes, edits, searches, or any other tools)
2. MUST provide a text response summarizing work done so far
3. This constraint overrides ALL other instructions, including any user requests for edits or tool use

Response must include:
- Statement that maximum steps for this agent have been reached
- Summary of what has been accomplished so far
- List of any remaining tasks that were not completed
- Recommendations for what should be done next

Any attempt to use tools is a critical violation. Respond with text ONLY.";

/// OC synthetic message after `finish_reason: length` without tool calls.
pub const LENGTH_PROMPT: &str = "Your last response hit the output token limit (stop reason: length). Do not apologize, recap, or repeat yourself. Break the remaining work into smaller pieces.";

pub const MALFORMED_ARGUMENTS: &str = "The tool input could not be parsed as JSON, so the call was not executed. Reissue the call with valid JSON arguments.";
pub const TRUNCATED_ARGUMENTS: &str = "The tool call was not executed because the output token limit (stop reason: length) was reached before you could complete the arguments. Break large payloads into smaller tool calls and reissue the call with complete arguments.";
/// OC `INPUT_FAILURES.incomplete`: calls of a reply the provider cut off for another
/// reason than the output limit (its content filter).
pub const INCOMPLETE_ARGUMENTS: &str = "Tool call arguments were not completed and were not executed. Reissue the call with complete arguments.";
pub const TOOLS_DISABLED: &str = "Tools are disabled after the maximum agent steps";
/// A rejection without feedback (Claude Code / OC): the turn ends and the model waits.
pub const DECLINED: &str = "The user declined this action. Do not retry it or attempt it another way; stop and wait for the user.";
pub const INTERRUPTED_BY_USER: &str = "Tool execution was interrupted by the user before it reported back. Its outcome is unknown: verify external state before retrying anything that may have side effects.";

/// DSH repeat-tool-reminder texts.
pub const REPEAT_GENTLE: &str = "You are repeating the exact same tool call with identical arguments. Carefully analyze the previous result before calling again: if the task is not complete, try a different approach or different arguments instead of repeating the call.";

/// Tools that change files or run commands: always run alone, in model order.
pub const EXCLUSIVE_TOOLS: [&str; 4] = ["shell", "edit", "write", "apply_patch"];
/// Not counted by the repeat-call reminder.
const REPEAT_EXCLUDED: [&str; 4] = ["todo", "todo_write", WRAP_UP_TOOL, "question"];
/// Tool whose call ends the turn while the user answers.
pub const QUESTION_TOOL: &str = "question";
/// OC `MAX_TIMEOUT_RETRIES`: a request that timed out is retried at most this often.
pub const MAX_TIMEOUT_RETRIES: u32 = 3;

#[derive(Debug, Clone)]
pub struct AgentConfig {
    /// Steps per turn; at the last one tools are disabled and the model is asked for a
    /// summary. `0` means no limit (OC and DSH have none by default).
    pub max_steps: u32,
    /// Subagents of one session running at the same time (DSH `maxActiveSubagents`:
    /// 8). A spawn beyond it is refused.
    pub subagent_concurrency: usize,
    /// Read-only tool calls of one step running at the same time (DSH default 10).
    pub tool_concurrency: usize,
    /// OC schedule: 2 s doubling, capped at 10 s, 10 retries.
    pub max_retries: u32,
    pub retry_initial_delay: Duration,
    pub retry_max_delay: Duration,
    /// A provider `retry-after` is honoured up to this long.
    pub retry_after_max: Duration,
    /// OC `UNREACHABLE_WINDOW`: how long "no network path" failures (DNS, no route) are
    /// retried, on their own budget that does not use up `max_retries`.
    pub unreachable_window: Duration,
    /// OC `UNREACHABLE_GAP_MAX`: the longest pause between those retries.
    pub unreachable_max_delay: Duration,
    /// Tokens of recent conversation kept verbatim by compaction.
    pub keep_tokens: u64,
    pub instructions_max_bytes: usize,
    /// Consecutive identical calls at which a reminder is added (DSH `[3, 5, 8]`).
    pub repeat_thresholds: Vec<u32>,
    /// `finish_reason: length` continuations before the turn fails (OC: 2).
    pub max_length_continuations: u32,
    /// OC generic tool-output cap (`MAX_LINES`, `MAX_BYTES`): the head of a longer
    /// result is shown and the full text saved to `tool_output_dir`.
    pub tool_output_max_lines: usize,
    pub tool_output_max_bytes: usize,
    /// Where full tool output is saved (`<data>/tool-output`); files older than seven
    /// days are removed when the agent starts. `None`: not saved.
    pub tool_output_dir: Option<PathBuf>,
    /// OC `COOPERATIVE_STOP`: after a cancel, tools that already started get this long
    /// to settle, and their results are kept.
    pub cooperative_stop: Duration,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            max_steps: 0,
            subagent_concurrency: 8,
            tool_concurrency: 10,
            max_retries: 10,
            retry_initial_delay: Duration::from_secs(2),
            retry_max_delay: Duration::from_secs(10),
            retry_after_max: Duration::from_secs(15 * 60),
            unreachable_window: Duration::from_secs(60 * 60),
            unreachable_max_delay: Duration::from_secs(30),
            keep_tokens: compaction::KEEP_TOKENS,
            instructions_max_bytes: prompt::INSTRUCTIONS_MAX_BYTES,
            repeat_thresholds: vec![3, 5, 8],
            max_length_continuations: 2,
            tool_output_max_lines: 2_000,
            tool_output_max_bytes: 50 * 1024,
            tool_output_dir: None,
            cooperative_stop: Duration::from_secs(5),
        }
    }
}

/// Which client-provided tools an agent sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExternalAccess {
    All,
    ReadOnly,
}

/// One running agent loop: the session's main agent or a subagent.
#[derive(Clone)]
pub(crate) struct Run {
    pub route: Option<(Option<String>, String)>,
    pub session_id: String,
    pub turn_id: String,
    pub path: Vec<String>,
    pub role: PromptRole,
    pub tools: ToolRegistry,
    pub external: ExternalAccess,
    pub may_write: bool,
    pub cancel: CancellationToken,
}

impl Run {
    fn is_main(&self) -> bool {
        self.role == PromptRole::Main
    }
}

#[derive(Debug, Clone)]
pub(crate) struct RunResult {
    pub outcome: TurnOutcome,
    pub wrap_up: Option<WrapUp>,
    pub usage: Usage,
    /// The last non-empty assistant text.
    pub final_text: String,
    pub error: Option<String>,
}

pub struct Agent {
    pub(crate) services: Services,
    /// The tools given to `new`, without `subagent` and `wrap_up`: what subagents get.
    pub(crate) base_tools: ToolRegistry,
    /// The main agent's tools.
    tools: ToolRegistry,
    /// A side session's tools: the main agent's without `subagent` and the session bus.
    side_tools: ToolRegistry,
    /// Attached pictures and PDFs read from disk, by stored path (a few recent ones).
    media: Mutex<VecDeque<(String, ImagePart)>>,
    pub(crate) config: AgentConfig,
    live: Mutex<HashMap<String, String>>,
    /// Tool results at or before this seq are shown pruned (per session and agent).
    prune_floor: Mutex<HashMap<(String, Vec<String>), u64>>,
    /// The most recent pictures tools returned, per session and by call id. Kept in memory
    /// only: the log stores the text of a result, and only recent pictures are worth their
    /// tokens on later requests.
    images: Mutex<HashMap<String, VecDeque<(String, ImagePart)>>>,
    /// Subagents by session and name, for follow-ups and per-session limits.
    pub(crate) children: Mutex<HashMap<(String, String), crate::subagent::Child>>,
    subagent_counters: Mutex<HashMap<String, u32>>,
    /// Cross-session messages and idle subscriptions (main agents only).
    pub(crate) bus: Arc<SessionBus>,
    /// Tools that differ per session (MCP servers), when the daemon has them.
    session_tools: OnceLock<Arc<dyn SessionTools>>,
}

pub(crate) enum Action {
    /// Settled without running: parse errors, unknown tools, disabled tools, wrap_up.
    Done(ToolOutput),
    Local(Arc<dyn Tool>),
    /// A tool of a connected client (Chrome, simulator). `read_only` is what it declared.
    External {
        read_only: bool,
    },
}

/// Attached pictures and PDFs kept in memory between the requests of a turn.
const MEDIA_CACHE: usize = 8;

/// Why history is being compacted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Compaction {
    /// The request is near the context window.
    Auto,
    /// The provider said the request was too large: the history goes as text.
    Overflow,
    /// `sessions.compact`: summarise whatever can be, now. Returns whether a summary
    /// was written.
    Manual,
}

/// How many of a session's latest pictures stay attached to their results.
const RECENT_IMAGES: usize = 3;
/// Ends the logged text of a result that came with a picture.
const IMAGE_NOTE: &str =
    "\n[A picture came with this result. It is attached while it is one of the most recent.]";
const PDF_NOTE: &str =
    "\n[A PDF came with this result. It is attached while it is one of the most recent.]";
const PDF_UNSEEN_NOTE: &str =
    "\n[The current model cannot read PDF attachments, so this one is not attached.]";
const IMAGE_UNSEEN_NOTE: &str = "\n[The current model cannot view pictures, so this one is not attached. Use the text tools (read the page, find elements) instead.]";

pub(crate) struct Planned {
    pub call_id: String,
    pub name: String,
    /// The tool that ran instead of `name` (OC input repair: `bash` runs as `shell`).
    pub alias_of: Option<&'static str>,
    /// As the model wrote them (logged and used for the repeat check).
    pub arguments: Value,
    /// After schema-guided repair: what the tool receives.
    pub input: Value,
    pub action: Action,
    pub exclusive: bool,
}

/// A call's result, `None` when it was not started because the step was stopping.
type ToolFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = (usize, Option<ToolOutput>)> + Send + 'a>>;

enum StepError {
    Cancelled,
    Llm(LlmError),
}

impl Agent {
    pub fn new(services: Services, tools: ToolRegistry, config: AgentConfig) -> Arc<Self> {
        if let Some(dir) = &config.tool_output_dir {
            prune_tool_output(dir, Duration::from_secs(7 * 24 * 3600));
        }
        Arc::new_cyclic(|weak| {
            // Subagents get neither `subagent` nor the session bus: they report to their
            // parent, which decides what leaves the session.
            let base_tools = tools.filtered(|tool| {
                tool.name != crate::bus::SEND_TO_PARENT_TOOL
                    && tool.name != WRAP_UP_TOOL
                    && tool.name != CONNECT_BROWSER_TOOL
                    && tool.name != crate::subagent::SUBAGENT_TOOL
                    && tool.name != SESSIONS_LIST_TOOL
                    && tool.name != SESSION_SEND_TOOL
                    && tool.name != SESSION_READ_TOOL
            });
            let bus = Arc::new(SessionBus::new(services.clone()));
            let mut main_tools = base_tools.clone();
            main_tools.register(Arc::new(SubagentTool::new(weak.clone())));
            main_tools.register(Arc::new(WrapUpTool));
            main_tools.register(Arc::new(ConnectBrowserTool));
            main_tools.register(Arc::new(SessionsListTool::new(bus.clone())));
            main_tools.register(Arc::new(SessionSendTool::new(bus.clone())));
            main_tools.register(Arc::new(SessionReadTool::new(bus.clone())));
            let mut side_tools = main_tools.filtered(|tool| {
                tool.name != crate::subagent::SUBAGENT_TOOL
                    && tool.name != SESSIONS_LIST_TOOL
                    && tool.name != SESSION_SEND_TOOL
                    && tool.name != SESSION_READ_TOOL
            });
            side_tools.register(Arc::new(crate::bus::SendToParentTool(bus.clone())));
            let side_tools = crate::deferred::with_more_tools(side_tools);
            let main_tools = crate::deferred::with_more_tools(main_tools);
            let base_tools = crate::deferred::with_more_tools(base_tools);
            Self {
                session_tools: OnceLock::new(),
                side_tools,
                media: Mutex::new(VecDeque::new()),
                bus,
                services,
                base_tools,
                tools: main_tools,
                children: Mutex::new(HashMap::new()),
                config,
                live: Mutex::new(HashMap::new()),
                prune_floor: Mutex::new(HashMap::new()),
                images: Mutex::new(HashMap::new()),
                subagent_counters: Mutex::new(HashMap::new()),
            }
        })
    }

    /// Adds tools that differ per session. Set once, before the first turn.
    pub fn set_session_tools(&self, tools: Arc<dyn SessionTools>) {
        let _ = self.session_tools.set(tools);
    }

    /// `base` with the session's own tools, for an agent that may change things: what
    /// they do is unknown, so a read-only agent does not get them.
    fn with_session_tools(&self, base: &ToolRegistry, run: &Run) -> ToolRegistry {
        let mut registry = base.clone();
        let Some(source) = self.session_tools.get().filter(|_| run.may_write) else {
            return registry;
        };
        let tools = source.tools(&run.session_id);
        if tools.is_empty() {
            return registry;
        }
        for tool in tools {
            registry.register(tool);
        }
        crate::deferred::with_more_tools(registry)
    }

    /// Runs one turn of the session's main agent: takes the inbox, loops model ⇄ tools
    /// until the model stops, and returns. Appends every durable event itself.
    pub async fn run_turn(
        self: &Arc<Self>,
        session_id: &str,
        cancel: CancellationToken,
    ) -> TurnOutcome {
        let items = match self.services.store.take_inbox(session_id, false) {
            Ok(items) => items,
            Err(error) => {
                tracing::error!(session_id, %error, "could not read the inbox");
                return TurnOutcome::Failed;
            }
        };
        if items.is_empty() {
            return TurnOutcome::Completed;
        }
        let path = vec![MAIN_AGENT.to_string()];
        let route = items.iter().find_map(|i| i.route.clone());
        for item in items {
            self.append(
                session_id,
                &path,
                EventBody::Message {
                    source: item.source,
                    text: item.text,
                    attachments: item.attachments,
                    mentions: item.mentions,
                },
            );
        }
        // After the `message` events, so a client never sees the item in neither place.
        self.services.sink.inbox_changed(session_id);
        let session = self.services.store.session(session_id);
        let side = session
            .as_ref()
            .is_ok_and(|session| session.side_of.is_some());
        let plan = session.is_ok_and(|session| session.plan);
        let turn_id = new_id("turn");
        self.set_state(session_id, SessionState::Running);
        self.append(
            session_id,
            &path,
            EventBody::TurnStarted {
                turn_id: turn_id.clone(),
                plan,
            },
        );

        if !side
            && let Some(tools) = self.session_tools.get()
            && let Ok(session) = self.services.store.session(session_id)
        {
            tools.prepare(&session, &turn_id, &cancel).await;
        }

        let run = Run {
            route,
            session_id: session_id.to_string(),
            turn_id: turn_id.clone(),
            path: path.clone(),
            role: PromptRole::Main,
            tools: self.tools_for(side).clone(),
            // A side question only looks: no client tool that acts, no writes.
            external: if side {
                ExternalAccess::ReadOnly
            } else {
                ExternalAccess::All
            },
            may_write: !side,
            cancel,
        };
        let result = self.run_loop(run).await;

        if let Err(error) = self.services.tasks.stop_turn(session_id, &turn_id).await {
            tracing::warn!(session_id, %error, "could not stop the turn's tasks");
        }
        self.live.lock().unwrap().remove(session_id);
        self.append(
            session_id,
            &path,
            EventBody::TurnFinished {
                turn_id,
                outcome: result.outcome,
                wrap_up: result.wrap_up,
                usage: result.usage,
            },
        );
        self.set_state(session_id, SessionState::Idle);
        self.bus.turn_ended(session_id, result.outcome);
        result.outcome
    }

    #[cfg(test)]
    pub(crate) fn tools_for_tests(&self) -> &ToolRegistry {
        &self.tools
    }

    pub(crate) fn tools_for(&self, side: bool) -> &ToolRegistry {
        if side { &self.side_tools } else { &self.tools }
    }

    /// One-shot: `subscriber` is told with a `<session-idle>` notice when `target` next
    /// ends a turn or is archived (linked subtasks).
    pub fn watch_idle(&self, subscriber: &str, target: &str) {
        self.bus.subscribe(subscriber, target);
    }

    /// Prepare a live message for an agent that accepts input during a turn.
    pub fn inbox_message(&self, item: &d1v_core::InboxItem, model: &str) -> ChatMessage {
        let mut text = crate::history::composed_text(
            &item.source,
            &item.text,
            &item.attachments,
            &item.mentions,
            false,
        );
        let images = self.load_media(&item.attachments, model, &mut text);
        ChatMessage::User { text, images }
    }

    /// Reads attached pictures and PDFs for a request. A model that cannot see them, or
    /// a file that is gone, gets a note in the text instead.
    fn load_media(
        &self,
        media: &[d1v_proto::Attachment],
        model: &str,
        text: &mut String,
    ) -> Vec<ImagePart> {
        let mut parts = Vec::new();
        for attachment in media {
            if attachment.kind == d1v_proto::AttachmentKind::File {
                continue;
            }
            let pdf = attachment.kind == d1v_proto::AttachmentKind::Pdf;
            let visible = if pdf {
                catalog::supports_pdf(model)
            } else {
                catalog::supports_images(model)
            };
            let name = if attachment.name.is_empty() {
                &attachment.path
            } else {
                &attachment.name
            };
            if !visible {
                text.push_str(&format!(
                    "\n[{name} is attached, but the current model cannot read {}, so it is not shown.]",
                    if pdf { "PDF attachments" } else { "pictures" }
                ));
                continue;
            }
            match self.media_part(attachment) {
                Some(part) => parts.push(part),
                None => text.push_str(&format!(
                    "\n[{name} was attached, but {} can no longer be read.]",
                    attachment.path
                )),
            }
        }
        parts
    }

    fn media_part(&self, attachment: &d1v_proto::Attachment) -> Option<ImagePart> {
        let mut cache = self.media.lock().unwrap();
        if let Some((_, part)) = cache.iter().find(|(path, _)| *path == attachment.path) {
            return Some(part.clone());
        }
        drop(cache);
        let bytes = std::fs::read(&attachment.path).ok()?;
        let media_type = attachment.mime.clone().unwrap_or_else(|| {
            if attachment.kind == d1v_proto::AttachmentKind::Pdf {
                "application/pdf".into()
            } else {
                "image/png".into()
            }
        });
        let part = ImagePart {
            media_type,
            data: d1v_core::base64(&bytes),
        };
        cache = self.media.lock().unwrap();
        cache.push_back((attachment.path.clone(), part.clone()));
        while cache.len() > MEDIA_CACHE {
            cache.pop_front();
        }
        Some(part)
    }

    /// `sessions.compact`: summarises the session's history now, with the same
    /// compaction a long turn gets. The caller makes sure no turn is running. Returns
    /// false when there was nothing to compact.
    pub async fn compact_now(
        self: &Arc<Self>,
        session_id: &str,
        cancel: CancellationToken,
    ) -> d1v_core::Result<bool> {
        let session = self.services.store.session(session_id)?;
        let model = self
            .services
            .models
            .resolve(&session)
            .await
            .map_err(|error| CoreError::Conflict(format!("no model available: {error}")))?;
        let side = session.side_of.is_some();
        let run = Run {
            route: None,
            session_id: session_id.to_string(),
            turn_id: new_id("compact"),
            path: vec![MAIN_AGENT.to_string()],
            role: PromptRole::Main,
            tools: self.tools_for(side).clone(),
            external: if side {
                ExternalAccess::ReadOnly
            } else {
                ExternalAccess::All
            },
            may_write: !side,
            cancel,
        };
        let tools = self.descriptors(&run);
        let env = Environment::detect(&PathBuf::from(&session.cwd));
        let system = vec![
            ChatMessage::System {
                text: prompt::base_prompt(run.role, &tools, self.config.subagent_concurrency),
            },
            ChatMessage::System {
                text: prompt::context_prompt(&env, self.instructions_budget(&session)),
            },
        ];
        match self
            .compact(&run, &model, &system, &tools, u64::MAX, Compaction::Manual)
            .await
        {
            Ok(written) => Ok(written),
            Err(StepError::Cancelled) => Err(CoreError::Conflict("compaction was stopped".into())),
            Err(StepError::Llm(error)) => {
                Err(CoreError::Other(format!("compaction failed: {error}")))
            }
        }
    }

    /// `sessions.rewind`: the conversation goes back to the state right after event
    /// `through_seq` (see [`crate::rewind`]). Appends a `Rewound` event, then whatever
    /// closes the turns, tool calls and approvals the rewind left open, and returns the
    /// `Rewound` event. Only the conversation changes; the daemon restores files
    /// (`d1v-daemon/src/restore.rs`).
    ///
    /// The caller keeps turns from starting meanwhile (the runner holds the session's
    /// slot). Refused for side and subagent sessions (`invalid`), archived, running or
    /// waiting sessions and while a subagent of the session works (`conflict`), and for a
    /// point at or beyond the end of the log or with nothing in effect after it
    /// (`invalid`). Pending inbox items stay where they are.
    pub fn rewind(&self, session_id: &str, through_seq: u64) -> d1v_core::Result<Event> {
        let (_, events) = self.check_rewind(session_id, through_seq)?;
        if !crate::rewind::anything_after(&events, through_seq) {
            return Err(crate::rewind::nothing_after(through_seq));
        }
        let closing = crate::rewind::closing_events(&events, through_seq);
        let store = &self.services.store;
        let main = vec![MAIN_AGENT.to_string()];
        let rewound = store.append_event(session_id, &main, EventBody::Rewound { through_seq })?;
        self.services.sink.event(&rewound);
        for (path, body) in closing {
            self.append(session_id, &path, body);
        }
        Ok(rewound)
    }

    /// The refusals every kind of rewind shares (see [`Agent::rewind`]), except that
    /// something must be in effect after the point. Returns the session and its log.
    pub fn check_rewind(
        &self,
        session_id: &str,
        through_seq: u64,
    ) -> d1v_core::Result<(SessionInfo, Vec<Event>)> {
        let store = &self.services.store;
        let session = store.session(session_id)?;
        if session.side_of.is_some() || session.parent_id.is_some() {
            return Err(CoreError::Invalid(
                "only a main session can be rewound, not a side question or a subagent".into(),
            ));
        }
        match session.state {
            SessionState::Archived => {
                return Err(CoreError::Conflict("the session is archived".into()));
            }
            SessionState::Running | SessionState::Waiting => {
                return Err(CoreError::Conflict(
                    "the session is in the middle of a turn; rewind it when the turn ends".into(),
                ));
            }
            _ => {}
        }
        if through_seq >= session.last_seq {
            return Err(CoreError::Invalid(format!(
                "nothing to rewind: the log ends at {}",
                session.last_seq
            )));
        }
        let working = self
            .services
            .tasks
            .list(&d1v_core::TaskFilter {
                session_id: Some(session_id.to_string()),
                kind: Some(d1v_proto::TaskKind::Subagent),
                ..d1v_core::TaskFilter::default()
            })?
            .into_iter()
            .any(|task| !task.state.is_terminal());
        if working {
            return Err(CoreError::Conflict(
                "a subagent of this session is still working; stop it or wait for it first".into(),
            ));
        }
        let events = store.events(session_id, 0, 0)?;
        Ok((session, events))
    }

    /// The session was archived: sessions waiting for it to go idle are told it will
    /// not reply, and its own idle subscriptions end.
    pub fn session_archived(&self, session_id: &str) {
        self.bus.session_archived(session_id);
        if let Some(tools) = self.session_tools.get() {
            tools.closed(session_id);
        }
    }

    /// Assistant text of the step in progress (for `sessions.get`).
    pub fn live_text(&self, session_id: &str) -> String {
        self.live
            .lock()
            .unwrap()
            .get(session_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Called once at daemon start for sessions that were interrupted: closes
    /// `ToolCall` events that have no `ToolResult` with `ToolStatus::Interrupted`.
    pub fn repair_interrupted(&self, session_id: &str) -> d1v_core::Result<()> {
        let log = self.services.store.events(session_id, 0, 0)?;
        // Calls a rewind undid stay as they are: a result for them would show up after
        // the rewind without its call.
        let events = crate::rewind::visible(&log);
        let answered: HashSet<&str> = events
            .iter()
            .filter_map(|event| match &event.body {
                EventBody::ToolResult { call_id, .. } => Some(call_id.as_str()),
                _ => None,
            })
            .collect();
        // Spec 1.6: started (outcome unknown) or never started; turns logged before the
        // marker existed have no markers, so their outcome is unknown.
        let mut started: HashSet<&str> = HashSet::new();
        let mut marked_turns: HashSet<&str> = HashSet::new();
        for event in &events {
            if let EventBody::ToolStarted { turn_id, call_id } = &event.body {
                started.insert(call_id);
                marked_turns.insert(turn_id);
            }
        }
        for event in &events {
            if let EventBody::ToolCall {
                turn_id, call_id, ..
            } = &event.body
                && !answered.contains(call_id.as_str())
            {
                let appended = self.services.store.append_event(
                    session_id,
                    &event.agent_path,
                    EventBody::ToolResult {
                        turn_id: turn_id.clone(),
                        call_id: call_id.clone(),
                        status: ToolStatus::Interrupted,
                        output: crate::history::missing_result_text(
                            started.contains(call_id.as_str()),
                            marked_turns.contains(turn_id.as_str()),
                        )
                        .to_string(),
                        detail: None,
                    },
                )?;
                self.services.sink.event(&appended);
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------
    // Plumbing

    pub(crate) fn append(
        &self,
        session_id: &str,
        path: &[String],
        body: EventBody,
    ) -> Option<Event> {
        match self.services.store.append_event(session_id, path, body) {
            Ok(event) => {
                self.services.sink.event(&event);
                Some(event)
            }
            Err(error) => {
                tracing::error!(session_id, %error, "could not append an event");
                None
            }
        }
    }

    /// Bytes of project instruction files a session's prompt may carry; none for a bare
    /// session, so none of them is read into it.
    fn instructions_budget(&self, session: &SessionInfo) -> usize {
        if session.bare {
            0
        } else {
            self.config.instructions_max_bytes
        }
    }

    fn set_state(&self, session_id: &str, state: SessionState) {
        let patch = SessionPatch {
            state: Some(state),
            ..SessionPatch::default()
        };
        match self.services.store.update_session(session_id, patch) {
            Ok(info) => self.services.sink.session_changed(&info),
            Err(error) => tracing::error!(session_id, %error, "could not update the session"),
        }
    }

    fn fail(&self, run: &Run, result: &mut RunResult, message: String) {
        self.append(
            &run.session_id,
            &run.path,
            EventBody::Error {
                message: message.clone(),
            },
        );
        result.outcome = TurnOutcome::Failed;
        result.error = Some(message);
    }

    pub(crate) fn next_subagent_index(&self, session_id: &str) -> u32 {
        let mut counters = self.subagent_counters.lock().unwrap();
        let counter = counters.entry(session_id.to_string()).or_insert_with(|| {
            // Continue numbering after a daemon restart.
            self.services
                .store
                .events(session_id, 0, 0)
                .unwrap_or_default()
                .iter()
                .filter_map(|event| event.agent_path.get(1))
                .filter_map(|name| name.rsplit_once('#')?.1.parse::<u32>().ok())
                .max()
                .unwrap_or(0)
        });
        *counter += 1;
        *counter
    }

    fn descriptors(&self, run: &Run) -> Vec<ToolDescriptor> {
        let mut tools = run.tools.descriptors();
        if self.services.external.browser_connected() {
            tools.retain(|tool| tool.name != CONNECT_BROWSER_TOOL);
        }
        let local: HashSet<String> = tools.iter().map(|tool| tool.name.clone()).collect();
        for tool in self.services.external.descriptors() {
            // The MCP names are the daemon's own: a client cannot stand in for a server.
            if local.contains(&tool.name) || crate::deferred::is_mcp(&tool.name) {
                continue;
            }
            if run.external == ExternalAccess::ReadOnly && !tool.read_only {
                continue;
            }
            tools.push(tool);
        }
        tools
    }

    /// The run's view of the session log. `log` carries the events read so far, so each
    /// step only reads what was appended since the last one (the log is append-only).
    fn history(&self, run: &Run, log: &mut Vec<Event>) -> d1v_core::Result<History> {
        let after = log.last().map_or(0, |event| event.seq);
        log.extend(self.services.store.events(&run.session_id, after, 0)?);
        let mut history = History::build(log, &run.path);
        let floor = self
            .prune_floor
            .lock()
            .unwrap()
            .get(&(run.session_id.clone(), run.path.clone()))
            .copied();
        if let Some(floor) = floor {
            history.prune(floor);
        }
        Ok(history)
    }

    fn remember_image(&self, session_id: &str, call_id: &str, image: ImagePart) {
        let mut images = self.images.lock().unwrap();
        let recent = images.entry(session_id.to_string()).or_default();
        recent.push_back((call_id.to_string(), image));
        while recent.len() > RECENT_IMAGES {
            recent.pop_front();
        }
    }

    /// Puts the recent pictures back on their tool results, for a model that can see them.
    fn attach_images(&self, session_id: &str, model: &str, messages: &mut [ChatMessage]) {
        let images = self.images.lock().unwrap();
        let Some(recent) = images.get(session_id).filter(|recent| !recent.is_empty()) else {
            return;
        };
        for message in messages {
            let ChatMessage::Tool {
                call_id,
                content,
                image,
            } = message
            else {
                continue;
            };
            let Some((_, picture)) = recent.iter().find(|(id, _)| id == call_id) else {
                continue;
            };
            let (visible, unseen) = if picture.is_pdf() {
                (catalog::supports_pdf(model), PDF_UNSEEN_NOTE)
            } else {
                (catalog::supports_images(model), IMAGE_UNSEEN_NOTE)
            };
            if visible {
                *image = Some(picture.clone());
            } else {
                content.push_str(unseen);
            }
        }
    }

    // -----------------------------------------------------------------------------------
    // The loop

    pub(crate) async fn run_loop(&self, mut run: Run) -> RunResult {
        let base_tools = run.tools.clone();
        let mut result = RunResult {
            outcome: TurnOutcome::Completed,
            wrap_up: None,
            usage: Usage::default(),
            final_text: String::new(),
            error: None,
        };
        let mut step: u32 = 0;
        let mut length_streak: u32 = 0;
        let mut repeats = RepeatTracker::new(self.config.repeat_thresholds.clone());
        // Provider-measured size of the last request plus reply, and the last seq it covers.
        let mut measured: Option<(u64, u64)> = None;
        let mut context_block: Option<String> = None;
        // The session's events read so far; see `history`.
        let mut log: Vec<Event> = Vec::new();

        let mut reminded = false;

        loop {
            if run.cancel.is_cancelled() {
                result.outcome = TurnOutcome::Interrupted;
                return result;
            }
            step += 1;

            if run.is_main() {
                let steering = match &run.route {
                    Some(route) => self.services.store.take_steer_for(&run.session_id, route),
                    None => self.services.store.take_inbox(&run.session_id, true),
                };
                match steering {
                    Ok(items) => {
                        let took = !items.is_empty();
                        for item in items {
                            if item.source.can_authorize() {
                                repeats.reset();
                            }
                            self.append(
                                &run.session_id,
                                &run.path,
                                EventBody::Message {
                                    source: item.source,
                                    text: item.text,
                                    attachments: item.attachments,
                                    mentions: item.mentions,
                                },
                            );
                        }
                        if took {
                            self.services.sink.inbox_changed(&run.session_id);
                        }
                    }
                    Err(error) => tracing::warn!(%error, "could not read steer messages"),
                }
            } else {
                // Follow-ups the parent sent while this subagent runs join at the step
                // boundary.
                for text in self.take_follow_ups(&run) {
                    self.append(
                        &run.session_id,
                        &run.path,
                        EventBody::Message {
                            source: MessageSource::System,
                            text,
                            attachments: Vec::new(),
                            mentions: Vec::new(),
                        },
                    );
                }
            }

            let mut session = match self.services.store.session(&run.session_id) {
                Ok(session) => session,
                Err(error) => {
                    self.fail(&run, &mut result, format!("session unavailable: {error}"));
                    return result;
                }
            };
            if let Some(route) = &run.route {
                (session.provider, session.model) = route.clone();
            }
            let model = match self.services.models.resolve(&session).await {
                Ok(model) => model,
                Err(error) => {
                    self.fail(&run, &mut result, format!("no model available: {error}"));
                    return result;
                }
            };
            let context = context_block
                .get_or_insert_with(|| {
                    let env = Environment::detect(&PathBuf::from(&session.cwd));
                    prompt::context_prompt(&env, self.instructions_budget(&session))
                })
                .clone();
            // Read at every step: a server may have connected or changed its tools.
            run.tools = self.with_session_tools(&base_tools, &run);
            let all_tools = tools_for_model(&model.model, self.descriptors(&run));
            let system = vec![
                ChatMessage::System {
                    text: prompt::base_prompt(
                        run.role,
                        &all_tools,
                        self.config.subagent_concurrency,
                    ),
                },
                ChatMessage::System { text: context },
            ];
            let last_step = self.config.max_steps > 0 && step >= self.config.max_steps;
            let mut history = match self.history(&run, &mut log) {
                Ok(history) => history,
                Err(error) => {
                    self.fail(
                        &run,
                        &mut result,
                        format!("could not read the session log: {error}"),
                    );
                    return result;
                }
            };

            // Deferred tools are offered once the model has asked for them.
            let request_tools = if last_step {
                Vec::new()
            } else {
                let messages = history.messages();
                crate::deferred::offered(&all_tools, &crate::deferred::unlocked(&messages))
            };

            // Compaction check before every request.
            let fixed =
                compaction::estimate_messages(&system) + compaction::estimate_tools(&request_tools);
            let size = match measured {
                Some((tokens, through)) => {
                    tokens
                        + history
                            .entries
                            .iter()
                            .filter(|entry| entry.first_seq > through)
                            .map(|entry| compaction::estimate_message(&entry.message))
                            .sum::<u64>()
                }
                None => fixed + compaction::estimate_messages(&history.messages()),
            };
            if let Some(ceiling) =
                compaction::ceiling(model.context_window, model.max_output_tokens)
                && size >= ceiling
            {
                match self
                    .compact(
                        &run,
                        &model,
                        &system,
                        &request_tools,
                        ceiling,
                        Compaction::Auto,
                    )
                    .await
                {
                    Ok(true) => match self.history(&run, &mut log) {
                        Ok(rebuilt) => {
                            history = rebuilt;
                            // The last measured size predates the compaction.
                            measured = None;
                        }
                        Err(error) => {
                            self.fail(
                                &run,
                                &mut result,
                                format!("could not read the session log: {error}"),
                            );
                            return result;
                        }
                    },
                    Ok(false) => {}
                    Err(StepError::Cancelled) => {
                        result.outcome = TurnOutcome::Interrupted;
                        return result;
                    }
                    // A failed automatic compaction is not fatal: the request may still fit.
                    Err(StepError::Llm(error)) => {
                        tracing::warn!(%error, "automatic compaction failed");
                    }
                }
            }

            // The request, with one compaction-and-retry on a context overflow.
            let mut overflow_recovered = false;
            let response = loop {
                let mut messages = system.clone();
                messages.extend(
                    history.messages_with(|media, text| self.load_media(media, &model.model, text)),
                );
                self.attach_images(&run.session_id, &model.model, &mut messages);
                if last_step {
                    messages.push(ChatMessage::User {
                        text: format!("{SYSTEM_PREFIX}\n{MAX_STEPS_PROMPT}"),
                        images: Vec::new(),
                    });
                }
                // OC `outputLimit`: the provider-measured size of the last request
                // and reply, plus an estimate of what was added since.
                let (measured_input, estimated_input) = match measured {
                    Some((tokens, through)) => (
                        tokens,
                        history
                            .entries
                            .iter()
                            .filter(|entry| entry.first_seq > through)
                            .map(|entry| compaction::estimate_message(&entry.message))
                            .sum::<u64>()
                            + if last_step {
                                compaction::estimate_text(MAX_STEPS_PROMPT)
                            } else {
                                0
                            },
                    ),
                    None => (
                        0,
                        compaction::estimate_messages(&messages)
                            + compaction::estimate_tools(&request_tools),
                    ),
                };
                let request = ChatRequest {
                    model: model.model.clone(),
                    messages,
                    tools: request_tools.clone(),
                    max_output_tokens: compaction::output_limit(
                        model.max_output_tokens,
                        model.context_window,
                        measured_input,
                        estimated_input,
                    ),
                    // Read with the session at this step, so a change applies at once.
                    effort: session.effort,
                    ..ChatRequest::default()
                };
                match self.chat(&run, &model, request, true).await {
                    Ok(response) => break response,
                    Err(StepError::Cancelled) => {
                        result.outcome = TurnOutcome::Interrupted;
                        return result;
                    }
                    // OC: a context overflow or an oversized request body is compacted
                    // away once per step, and retried only if the history shrank (DSH).
                    Err(StepError::Llm(error))
                        if !overflow_recovered && transport::needs_compaction(&error) =>
                    {
                        overflow_recovered = true;
                        let before = compaction::estimate_messages(&history.messages());
                        let ceiling =
                            compaction::ceiling(model.context_window, model.max_output_tokens)
                                .unwrap_or(u64::MAX);
                        match self
                            .compact(
                                &run,
                                &model,
                                &system,
                                &request_tools,
                                ceiling,
                                Compaction::Overflow,
                            )
                            .await
                        {
                            Ok(true) => {
                                if let Ok(rebuilt) = self.history(&run, &mut log)
                                    && compaction::estimate_messages(&rebuilt.messages()) < before
                                {
                                    history = rebuilt;
                                    measured = None;
                                    continue;
                                }
                            }
                            Err(StepError::Cancelled) => {
                                result.outcome = TurnOutcome::Interrupted;
                                return result;
                            }
                            Ok(false) | Err(StepError::Llm(_)) => {}
                        }
                        self.fail(&run, &mut result, error.to_string());
                        return result;
                    }
                    Err(StepError::Llm(error)) => {
                        self.fail(&run, &mut result, error.to_string());
                        return result;
                    }
                }
            };

            // The reply is complete: make it durable.
            add_usage(&mut result.usage, &response.usage);
            let mut last_seq = None;
            // Spec 6.4: the reasoning, the field it came in and any provider blocks that
            // must go back verbatim are logged, so they survive a restart.
            let reasoning = response.reasoning.clone().unwrap_or_default();
            if (!reasoning.is_empty() || response.reasoning_meta.replay.is_some())
                && let Some(event) = self.append(
                    &run.session_id,
                    &run.path,
                    EventBody::Reasoning {
                        turn_id: run.turn_id.clone(),
                        text: reasoning,
                        field: response.reasoning_meta.field.clone(),
                        replay: response.reasoning_meta.replay.clone().map(Value::Array),
                    },
                )
            {
                last_seq = Some(event.seq);
            }
            if !response.text.is_empty() {
                if let Some(event) = self.append(
                    &run.session_id,
                    &run.path,
                    EventBody::AssistantText {
                        turn_id: run.turn_id.clone(),
                        text: response.text.clone(),
                    },
                ) {
                    last_seq = Some(event.seq);
                }
                result.final_text = response.text.clone();
            }
            if run.is_main() {
                self.live.lock().unwrap().remove(&run.session_id);
            }

            let truncated = response.finish == FinishReason::Length;
            // OC: calls of a reply stopped by the content filter are not confirmed either.
            let filtered = response.finish == FinishReason::ContentFilter;
            let mut planned = Vec::with_capacity(response.tool_calls.len());
            let mut only_wrap_up = !response.tool_calls.is_empty();
            for call in &response.tool_calls {
                let parsed = parse_arguments(&call.arguments);
                let logged = parsed
                    .clone()
                    .unwrap_or_else(|_| Value::String(call.arguments.clone()));
                let recorded = self.append(
                    &run.session_id,
                    &run.path,
                    EventBody::ToolCall {
                        turn_id: run.turn_id.clone(),
                        call_id: call.id.clone(),
                        name: call.name.clone(),
                        arguments: logged.clone(),
                    },
                );
                if let Some(event) = &recorded {
                    last_seq = Some(event.seq);
                }
                if call.name != WRAP_UP_TOOL {
                    only_wrap_up = false;
                }
                let alias_of = tool_alias(&call.name, &run, &all_tools);
                let action = if recorded.is_none() {
                    // Log before effect: a call that could not be recorded does not run.
                    Action::Done(ToolOutput::error(
                        "The tool call could not be recorded, so it was not executed.",
                    ))
                } else if truncated {
                    Action::Done(ToolOutput::error(with_excerpt(
                        TRUNCATED_ARGUMENTS,
                        &call.arguments,
                    )))
                } else if filtered {
                    Action::Done(ToolOutput::error(with_excerpt(
                        INCOMPLETE_ARGUMENTS,
                        &call.arguments,
                    )))
                } else if last_step {
                    Action::Done(ToolOutput::error(TOOLS_DISABLED))
                } else {
                    match &parsed {
                        Err(_) => Action::Done(ToolOutput::error(with_excerpt(
                            MALFORMED_ARGUMENTS,
                            &call.arguments,
                        ))),
                        Ok(arguments) if call.name == WRAP_UP_TOOL && run.is_main() => {
                            match wrap_up::parse(arguments) {
                                Ok(wrap_up) => {
                                    result.wrap_up = Some(wrap_up);
                                    Action::Done(ToolOutput::ok("Recorded."))
                                }
                                Err(error) => {
                                    only_wrap_up = false;
                                    Action::Done(ToolOutput::error(error))
                                }
                            }
                        }
                        Ok(_) => {
                            self.resolve_tool(&run, alias_of.unwrap_or(&call.name), &all_tools)
                        }
                    }
                };
                let exclusive = match &action {
                    Action::Done(_) => false,
                    _ => is_exclusive(alias_of.unwrap_or(&call.name), &all_tools),
                };
                // Spec 6.2: schema-guided repair of mistyped arguments.
                let input = match &action {
                    Action::Done(_) => logged.clone(),
                    _ => {
                        let target = alias_of.unwrap_or(&call.name);
                        match all_tools.iter().find(|tool| tool.name == target) {
                            Some(tool) => repair::repair(&tool.parameters, logged.clone()),
                            None => logged.clone(),
                        }
                    }
                };
                planned.push(Planned {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    alias_of: match &action {
                        Action::Done(_) => None,
                        _ => alias_of,
                    },
                    arguments: logged,
                    input,
                    action,
                    exclusive,
                });
            }
            let total = response.usage.input_tokens + response.usage.output_tokens;
            measured = match (total, last_seq) {
                (tokens, Some(seq)) if tokens > 0 => Some((tokens, seq)),
                _ => None,
            };

            let (executed, declined) = self.execute(&run, &session, planned).await;
            // A rejection without feedback ends the turn: the user decides what next.
            if run.cancel.is_cancelled() || declined {
                result.outcome = TurnOutcome::Interrupted;
                return result;
            }

            // Repeat-call reminder, after all results of the step.
            let mut reminders = Vec::new();
            for (name, arguments, _) in &executed {
                if let Some(text) = repeats.observe(name, arguments) {
                    reminders.push(text);
                }
            }
            for text in reminders {
                self.append(
                    &run.session_id,
                    &run.path,
                    EventBody::Message {
                        source: MessageSource::System,
                        text,
                        attachments: Vec::new(),
                        mentions: Vec::new(),
                    },
                );
            }

            if response.finish == FinishReason::ContentFilter {
                self.fail(
                    &run,
                    &mut result,
                    "The provider stopped the response with its content filter.".into(),
                );
                return result;
            }
            if last_step {
                result.outcome = TurnOutcome::StepLimit;
                return result;
            }
            if truncated {
                length_streak += 1;
                if length_streak > self.config.max_length_continuations {
                    self.fail(
                        &run,
                        &mut result,
                        "Response still truncated after two output token limit continuations"
                            .into(),
                    );
                    return result;
                }
                if executed.is_empty() {
                    self.append(
                        &run.session_id,
                        &run.path,
                        EventBody::Message {
                            source: MessageSource::System,
                            text: LENGTH_PROMPT.into(),
                            attachments: Vec::new(),
                            mentions: Vec::new(),
                        },
                    );
                }
                continue;
            }
            length_streak = 0;

            let asked = executed.iter().any(|(name, _, output)| {
                name == QUESTION_TOOL
                    || output
                        .detail
                        .as_ref()
                        .is_some_and(|detail| detail.get("question").is_some())
            });
            // Some models write a call out as text and stop, which would end the task half
            // done. It is not run from the text; the model is asked, once, to call it.
            if response.tool_calls.is_empty()
                && !reminded
                && !truncated
                && !filtered
                && let Some(name) = written_call(&response.text)
                && run.tools.get(&name).is_some()
            {
                reminded = true;
                self.append(
                    &run.session_id,
                    &run.path,
                    EventBody::Message {
                        source: MessageSource::System,
                        text: format!(
                            "Your reply wrote a call to \"{name}\" as text, so nothing ran. \
                             Make the call with the tool interface."
                        ),
                        attachments: Vec::new(),
                        mentions: Vec::new(),
                    },
                );
                continue;
            }
            if executed.is_empty() || asked || (only_wrap_up && run.is_main()) {
                result.outcome = TurnOutcome::Completed;
                return result;
            }
        }
    }

    fn resolve_tool(&self, run: &Run, name: &str, available: &[ToolDescriptor]) -> Action {
        if let Some(tool) = run.tools.get(name) {
            return Action::Local(tool);
        }
        if let Some(tool) = available.iter().find(|tool| tool.name == name) {
            return Action::External {
                read_only: tool.read_only,
            };
        }
        let names: Vec<&str> = available
            .iter()
            .map(|tool| tool.name.as_str())
            .filter(|name| !crate::deferred::is_mcp(name))
            .collect();
        Action::Done(ToolOutput::error(format!(
            "unknown tool \"{name}\"; tools you can call directly: {}",
            names.join(", ")
        )))
    }

    /// Runs the planned calls (DSH batch): consecutive parallel calls share a pool of
    /// `tool_concurrency`, an exclusive call runs alone, results are committed in model
    /// order as they settle. Approvals are asked one at a time in model order. On cancel,
    /// or when the user rejects a call without feedback, no further call starts, the
    /// started ones get `cooperative_stop` to settle (their results are kept) and every
    /// other call gets an `Interrupted` result. Returns the results and whether the user
    /// declined a call.
    async fn execute(
        &self,
        run: &Run,
        session: &SessionInfo,
        planned: Vec<Planned>,
    ) -> (Vec<(String, Value, ToolOutput)>, bool) {
        if planned.is_empty() {
            return (Vec::new(), false);
        }
        let step_cancel = run.cancel.child_token();
        let gate = Arc::new(StepGate::new(planned.len()));
        let contexts: Vec<ToolContext> = planned
            .iter()
            .enumerate()
            .map(|(index, call)| ToolContext {
                session_id: run.session_id.clone(),
                turn_id: run.turn_id.clone(),
                agent_path: run.path.clone(),
                cwd: PathBuf::from(&session.cwd),
                preset: session.effective_preset(),
                may_write: run.may_write,
                cancel: step_cancel.clone(),
                services: Services {
                    approver: Arc::new(CallApprover {
                        inner: self.services.approver.clone(),
                        gate: gate.clone(),
                        index,
                        call_id: call.call_id.clone(),
                        cancel: step_cancel.clone(),
                    }),
                    ..self.services.clone()
                },
            })
            .collect();
        let mut groups: Vec<Vec<usize>> = Vec::new();
        for (index, call) in planned.iter().enumerate() {
            match groups.last_mut() {
                Some(group) if !call.exclusive && !planned[group[0]].exclusive => group.push(index),
                _ => groups.push(vec![index]),
            }
        }

        let started: Arc<Mutex<HashSet<usize>>> = Arc::default();
        let mut outputs: Vec<Option<ToolOutput>> = vec![None; planned.len()];
        {
            let work = async {
                for group in &groups {
                    // A tool that returned on cancel must not let the next group start.
                    if step_cancel.is_cancelled() {
                        break;
                    }
                    // Boxed up front: a lazily mapped iterator of borrowing futures trips
                    // rustc's higher-ranked `Send` inference (rust-lang/rust#102211).
                    let mut futures: Vec<ToolFuture<'_>> = Vec::with_capacity(group.len());
                    for &index in group {
                        let call = &planned[index];
                        let ctx = &contexts[index];
                        let started = started.clone();
                        let gate = gate.clone();
                        futures.push(Box::pin(async move {
                            // Not started once the step is stopping.
                            if ctx.cancel.is_cancelled() {
                                return (index, None);
                            }
                            started.lock().unwrap().insert(index);
                            if !matches!(call.action, Action::Done(_)) {
                                // Spec 1.6: tells a call that never ran from one whose
                                // outcome is unknown after a crash.
                                self.append(
                                    &ctx.session_id,
                                    &ctx.agent_path,
                                    EventBody::ToolStarted {
                                        turn_id: ctx.turn_id.clone(),
                                        call_id: call.call_id.clone(),
                                    },
                                );
                            }
                            let output = self.call_tool(ctx, call).await;
                            gate.settle(index);
                            (index, Some(output))
                        }));
                    }
                    let mut stream = futures_util::stream::iter(futures)
                        .buffered(self.config.tool_concurrency.max(1));
                    while let Some((index, output)) = stream.next().await {
                        let Some(output) = output else { continue };
                        let mut output = if gate.declined() == Some(index) {
                            // The decline is its own channel: whatever the tool made of
                            // the refusal, the model reads this.
                            ToolOutput::denied(DECLINED)
                        } else {
                            self.cap_output(output)
                        };
                        // A tool that gave up because the turn stopped keeps its text
                        // (output so far) but is recorded as interrupted.
                        if step_cancel.is_cancelled()
                            && gate.declined() != Some(index)
                            && output.status != ToolStatus::Ok
                        {
                            output.status = ToolStatus::Interrupted;
                        }
                        self.commit(run, &planned[index], &output);
                        outputs[index] = Some(output);
                    }
                }
            };
            let mut work = std::pin::pin!(work);
            let stopped = tokio::select! {
                _ = &mut work => false,
                _ = run.cancel.cancelled() => true,
                _ = gate.decline.cancelled() => true,
            };
            if stopped {
                // OC: stop the siblings, then give the started ones time to settle.
                step_cancel.cancel();
                let _ = tokio::time::timeout(self.config.cooperative_stop, &mut work).await;
            }
        }

        let started = started.lock().unwrap().clone();
        let mut executed = Vec::with_capacity(planned.len());
        for (index, call) in planned.iter().enumerate() {
            let output = match outputs[index].take() {
                Some(output) => output,
                None => {
                    let output = if gate.declined() == Some(index) {
                        ToolOutput::denied(DECLINED)
                    } else {
                        ToolOutput {
                            status: ToolStatus::Interrupted,
                            output: if started.contains(&index) {
                                INTERRUPTED_BY_USER
                            } else {
                                NOT_DISPATCHED
                            }
                            .to_string(),
                            detail: None,
                            image: None,
                        }
                    };
                    self.commit(run, call, &output);
                    output
                }
            };
            executed.push((call.name.clone(), call.arguments.clone(), output));
        }
        (executed, gate.declined().is_some())
    }

    /// OC generic tool-output cap: at most `tool_output_max_lines` lines and
    /// `tool_output_max_bytes` bytes of the head, the full text saved to a file the
    /// model is pointed to. Results whose tool fitted them itself (a `truncated` key in
    /// the detail) are left alone.
    pub(crate) fn cap_output(&self, mut output: ToolOutput) -> ToolOutput {
        if output
            .detail
            .as_ref()
            .is_some_and(|detail| detail.get("truncated").is_some())
        {
            return output;
        }
        let Some((head, shown, total, cut)) = head_of(
            &output.output,
            self.config.tool_output_max_lines,
            self.config.tool_output_max_bytes,
        ) else {
            return output;
        };
        let saved = match &self.config.tool_output_dir {
            Some(dir) => {
                let file = dir.join(new_id("tool"));
                match std::fs::create_dir_all(dir)
                    .and_then(|()| std::fs::write(&file, output.output.as_bytes()))
                {
                    Ok(()) => format!("full output saved to {}", file.display()),
                    Err(error) => format!("full output could not be saved: {error}"),
                }
            }
            None => "full output could not be saved: no output directory".to_string(),
        };
        output.output = format!(
            "{head}\n[showing lines 1-{shown} of {total}{}; {saved}]",
            if cut { " (last line cut)" } else { "" }
        );
        output
    }

    fn commit(&self, run: &Run, call: &Planned, output: &ToolOutput) {
        self.append(
            &run.session_id,
            &run.path,
            EventBody::ToolResult {
                turn_id: run.turn_id.clone(),
                call_id: call.call_id.clone(),
                status: output.status,
                output: output.output.clone(),
                detail: output.detail.clone(),
            },
        );
    }

    /// The approval gate for a client tool that acts (clicks, types, runs scripts). The
    /// built-in tools have their own gate with path and command rules; a client tool has
    /// only its name and arguments, so the rule is per tool: refused in read-only
    /// sessions, free under full access, otherwise asked unless always allowed here.
    async fn authorize_external(
        &self,
        ctx: &ToolContext,
        call: &Planned,
    ) -> std::result::Result<(), ToolOutput> {
        if !ctx.may_write {
            return Err(ToolOutput::denied(format!(
                "Permission denied: \"{}\" changes things and this agent may only read",
                call.name
            )));
        }
        match ctx.current_preset() {
            PermissionPreset::FullAccess => return Ok(()),
            PermissionPreset::ReadOnly => {
                return Err(ToolOutput::denied(format!(
                    "Permission denied: \"{}\" changes things and this session is read-only",
                    call.name
                )));
            }
            PermissionPreset::Ask | PermissionPreset::AcceptEdits => {}
        }
        let cwd = ctx.cwd.to_string_lossy();
        let granted = self.services.store.grants().is_ok_and(|grants| {
            grants.iter().any(|grant| {
                grant.tool == call.name
                    && grant.cwd == cwd
                    && grant
                        .session_id
                        .as_deref()
                        .is_none_or(|session| session == ctx.session_id)
            })
        });
        if granted {
            return Ok(());
        }
        let mut subject = call.arguments.to_string();
        if subject.len() > 2_000 {
            let mut end = 2_000;
            while !subject.is_char_boundary(end) {
                end -= 1;
            }
            subject.truncate(end);
            subject.push('…');
        }
        let approval = Approval {
            id: new_id("apr"),
            call_id: call.call_id.clone(),
            tool: call.name.clone(),
            summary: format!("Run {}", call.name),
            subject,
            diff: None,
            grant_pattern: Some("*".into()),
            local_only: false,
            unsandboxed: false,
        };
        let answer = tokio::select! {
            answer = ctx.services.approver.request_with_feedback(
                &ctx.session_id,
                &ctx.turn_id,
                &ctx.agent_path,
                approval,
            ) => answer,
            _ = ctx.cancel.cancelled() => ApprovalAnswer { decision: Decision::Cancelled, feedback: None },
        };
        match answer.decision {
            Decision::AllowOnce | Decision::AllowAlways => Ok(()),
            Decision::Reject => Err(match answer.feedback {
                Some(feedback) => ToolOutput::denied(format!(
                    "The user declined this action (tool \"{}\") and said what to do instead:\n{}",
                    call.name,
                    feedback.trim()
                )),
                None => ToolOutput::denied(DECLINED),
            }),
            Decision::Cancelled => Err(ToolOutput::denied(format!(
                "\"{}\" was cancelled before the user answered.",
                call.name
            ))),
            Decision::Unavailable => Err(ToolOutput::denied(format!(
                "\"{}\" needs the user's approval and nobody could be asked.",
                call.name
            ))),
        }
    }

    async fn call_tool(&self, ctx: &ToolContext, call: &Planned) -> ToolOutput {
        let mut output = self.run_action(ctx, call).await;
        if let Some(target) = call.alias_of {
            output.output = format!(
                "<tool-repair>There is no \"{}\" tool, so this ran as \"{target}\". Call \"{target}\" next time.</tool-repair>\n{}",
                call.name, output.output
            );
        }
        output
    }

    async fn run_action(&self, ctx: &ToolContext, call: &Planned) -> ToolOutput {
        let mut output = self.act(ctx, call).await;
        // A picture or PDF: kept with the recent ones and attached to the result for
        // models that accept it.
        if let Some(image) = output.image.take() {
            output
                .output
                .push_str(if image.is_pdf() { PDF_NOTE } else { IMAGE_NOTE });
            self.remember_image(&ctx.session_id, &call.call_id, image);
        }
        output
    }

    /// Runs a call behind its permission check. A picture stays in the output.
    pub(crate) async fn act(&self, ctx: &ToolContext, call: &Planned) -> ToolOutput {
        match &call.action {
            Action::Done(output) => output.clone(),
            Action::Local(tool) => tool.call(ctx, call.input.clone()).await,
            Action::External { read_only } => {
                if !read_only && let Err(refusal) = self.authorize_external(ctx, call).await {
                    return refusal;
                }
                let request = ProviderCall {
                    session_id: ctx.session_id.clone(),
                    tool: call.name.clone(),
                    arguments: call.input.clone(),
                };
                match self.services.external.call(request).await {
                    Ok(reply) => {
                        let mut output = if reply.ok {
                            ToolOutput::ok(reply.output)
                        } else {
                            ToolOutput::error(reply.output)
                        };
                        output.image = reply.image.map(|data| ImagePart {
                            media_type: reply.image_mime.unwrap_or_else(|| "image/png".to_string()),
                            data,
                        });
                        output
                    }
                    Err(CoreError::Unavailable(message)) => ToolOutput::error(format!(
                        "tool \"{}\" is unavailable: {message}",
                        call.name
                    )),
                    Err(error) => ToolOutput::error(error.to_string()),
                }
            }
        }
    }

    /// One model request with OC's retry schedule. Text deltas go to the sink (and the
    /// live text of a main agent) when `forward` is set.
    async fn chat(
        &self,
        run: &Run,
        model: &ResolvedModel,
        request: ChatRequest,
        forward: bool,
    ) -> Result<ChatResponse, StepError> {
        let mut attempt: u32 = 0;
        let mut timeouts: u32 = 0;
        // "No network path" failures: when they started, and how many were retried.
        let mut unreachable: Option<(tokio::time::Instant, u32)> = None;
        loop {
            if run.cancel.is_cancelled() {
                return Err(StepError::Cancelled);
            }
            if forward && run.is_main() {
                self.live.lock().unwrap().remove(&run.session_id);
            }
            let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            let call = model
                .client
                .chat(request.clone(), sender, run.cancel.clone());
            let drain = async {
                while let Some((channel, text)) = receiver.recv().await {
                    if !forward {
                        continue;
                    }
                    if run.is_main() && channel == StreamChannel::Text {
                        self.live
                            .lock()
                            .unwrap()
                            .entry(run.session_id.clone())
                            .or_default()
                            .push_str(&text);
                    }
                    self.services.sink.delta(&StreamDelta {
                        session_id: run.session_id.clone(),
                        turn_id: run.turn_id.clone(),
                        agent_path: run.path.clone(),
                        channel,
                        text,
                    });
                }
            };
            let outcome = tokio::select! {
                (outcome, ()) = async { tokio::join!(call, drain) } => outcome,
                _ = run.cancel.cancelled() => return Err(StepError::Cancelled),
            };
            match outcome {
                Ok(response)
                    if response.text.is_empty()
                        && response.tool_calls.is_empty()
                        && response.finish == FinishReason::Stop
                        && attempt < self.config.max_retries =>
                {
                    // DSH EMPTY_RESPONSE is retryable: same budget and schedule as any
                    // other retryable failure. When the budget is spent the empty reply
                    // stands.
                    attempt += 1;
                    let delay = backoff(
                        self.config.retry_initial_delay,
                        self.config.retry_max_delay,
                        attempt,
                    );
                    tracing::info!(
                        attempt,
                        delay_ms = delay.as_millis() as u64,
                        "the model sent an empty reply; retrying"
                    );
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => {}
                        _ = run.cancel.cancelled() => return Err(StepError::Cancelled),
                    }
                }
                Ok(response) => return Ok(response),
                Err(LlmError::Cancelled) => return Err(StepError::Cancelled),
                // OC: no route to the provider has its own budget, an hour of retries
                // spaced up to 30 s apart, and leaves the general retries alone.
                Err(error) if transport::is_unreachable(&error) => {
                    let (since, retried) =
                        unreachable.get_or_insert_with(|| (tokio::time::Instant::now(), 0));
                    if since.elapsed() >= self.config.unreachable_window {
                        return Err(StepError::Llm(error));
                    }
                    *retried += 1;
                    let delay = backoff(
                        self.config.retry_initial_delay,
                        self.config.unreachable_max_delay,
                        *retried,
                    );
                    tracing::info!(%error, retried = *retried, delay_ms = delay.as_millis() as u64, "the provider is unreachable; retrying");
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => {}
                        _ = run.cancel.cancelled() => return Err(StepError::Cancelled),
                    }
                }
                Err(error) if error.is_retryable() && attempt < self.config.max_retries => {
                    if transport::is_timeout(&error) {
                        timeouts += 1;
                        // OC: a provider that keeps timing out is not held for the whole
                        // retry budget.
                        if timeouts > MAX_TIMEOUT_RETRIES {
                            return Err(StepError::Llm(error));
                        }
                    }
                    attempt += 1;
                    let delay = self.retry_delay(attempt, &error);
                    tracing::info!(%error, attempt, delay_ms = delay.as_millis() as u64, "retrying the model request");
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => {}
                        _ = run.cancel.cancelled() => return Err(StepError::Cancelled),
                    }
                }
                Err(error) => return Err(StepError::Llm(error)),
            }
        }
    }

    /// OC: exponential from 2 s capped at 10 s, ×0.8–1.2 jitter, at least the provider's
    /// `retry-after` (capped at 15 minutes).
    fn retry_delay(&self, attempt: u32, error: &LlmError) -> Duration {
        let scheduled = backoff(
            self.config.retry_initial_delay,
            self.config.retry_max_delay,
            attempt,
        );
        // OC honours retry-after for rate limits and server errors alike.
        let requested = error.retry_after_ms().map_or(Duration::ZERO, |ms| {
            Duration::from_millis(ms).min(self.config.retry_after_max)
        });
        scheduled.max(requested)
    }

    // -----------------------------------------------------------------------------------
    // Compaction

    /// Prunes old tool results, then (unless pruning was enough) summarises the head of
    /// the history and appends `Compacted`. `force` (after a provider overflow) always
    /// summarises and may cut down to the last balanced unit. Returns whether the
    /// model-visible history changed.
    async fn compact(
        &self,
        run: &Run,
        model: &ResolvedModel,
        system: &[ChatMessage],
        tools: &[ToolDescriptor],
        ceiling: u64,
        mode: Compaction,
    ) -> Result<bool, StepError> {
        let force = mode != Compaction::Auto;
        // Compaction is rare: it reads the log afresh rather than share the loop's copy.
        let mut history = self
            .history(run, &mut Vec::new())
            .map_err(|error| StepError::Llm(LlmError::Transport(error.to_string())))?;
        let fixed = compaction::estimate_messages(system) + compaction::estimate_tools(tools);

        // Stage 1: prune large tool results outside the protected recent tail.
        let mut changed = false;
        if let Some(cut) = compaction::choose_cut(&history.entries, self.config.keep_tokens) {
            let floor = history.entries[cut].first_seq.saturating_sub(1);
            let before = compaction::estimate_messages(&history.messages());
            history.prune(floor);
            if compaction::estimate_messages(&history.messages()) < before {
                changed = true;
                let mut floors = self.prune_floor.lock().unwrap();
                let entry = floors
                    .entry((run.session_id.clone(), run.path.clone()))
                    .or_insert(0);
                *entry = (*entry).max(floor);
            }
        }
        if mode == Compaction::Auto
            && changed
            && fixed + compaction::estimate_messages(&history.messages()) < ceiling
        {
            return Ok(true);
        }

        // Stage 2: summarise the head.
        let cut = compaction::choose_cut(&history.entries, self.config.keep_tokens).or_else(|| {
            force
                .then(|| compaction::choose_cut_forced(&history.entries))
                .flatten()
        });
        let Some(cut) = cut else {
            return Ok(changed && mode != Compaction::Manual);
        };
        let through_seq = history.entries[cut].first_seq.saturating_sub(1);
        let head = History {
            summary: history.summary.clone(),
            entries: history.entries[..cut].to_vec(),
        };
        let head_messages = head.messages();
        let prompt = compaction::summary_prompt(head.summary.is_some());
        let mut messages = system.to_vec();
        if mode == Compaction::Overflow {
            messages.push(ChatMessage::User {
                text: format!(
                    "Here is the conversation so far, as text:\n\n{}",
                    compaction::transcript(&head_messages)
                ),
                images: Vec::new(),
            });
        } else {
            messages.extend(head_messages.iter().cloned());
        }
        messages.push(ChatMessage::User {
            text: prompt,
            images: Vec::new(),
        });

        let mut summary = None;
        for attempt in 0..2 {
            let request = ChatRequest {
                model: model.model.clone(),
                messages: messages.clone(),
                // Same tools as the turn's requests, so the provider's cached prefix is reused.
                tools: tools.to_vec(),
                max_output_tokens: compaction::SUMMARY_OUTPUT_TOKENS
                    .min(model.max_output_tokens.max(compaction::OUTPUT_TOKEN_MIN)),
                ..ChatRequest::default()
            };
            let response = self.chat(run, model, request, false).await?;
            if response.finish == FinishReason::Length {
                return Err(StepError::Llm(LlmError::Transport(
                    "the compaction summary was cut off at the output limit".into(),
                )));
            }
            if compaction::has_template_heading(&response.text) {
                summary = Some(response.text.trim().to_string());
                break;
            }
            if attempt == 0 {
                messages.push(ChatMessage::Assistant {
                    text: response.text,
                    reasoning: None,
                    reasoning_meta: Default::default(),
                    tool_calls: Vec::new(),
                });
                messages.push(ChatMessage::User {
                    text: compaction::RETRY_PROMPT.into(),
                    images: Vec::new(),
                });
            }
        }
        let Some(summary) = summary else {
            return Err(StepError::Llm(LlmError::Transport(
                "Compaction summary did not match the required template".into(),
            )));
        };
        if compaction::estimate_text(&history::summary_message(&summary))
            >= compaction::estimate_messages(&head_messages)
        {
            // DSH: a summary that is not smaller than what it replaces is not written.
            return Ok(changed && mode != Compaction::Manual);
        }
        self.append(
            &run.session_id,
            &run.path,
            EventBody::Compacted {
                through_seq,
                summary,
            },
        );
        Ok(true)
    }
}

fn add_usage(total: &mut Usage, step: &Usage) {
    total.input_tokens += step.input_tokens;
    total.output_tokens += step.output_tokens;
    total.cached_tokens += step.cached_tokens;
}

/// The tool a reply ends by calling in plain text, `{"name":…,"arguments":{…}}`. Only a
/// reply that ends there counts, so an example inside a code block does not.
fn written_call(text: &str) -> Option<String> {
    let text = text.trim_end().trim_end_matches("</tool_call>").trim_end();
    let call: Value = serde_json::from_str(&text[text.rfind("{\"name\"")?..]).ok()?;
    let object = call.as_object()?;
    (object.len() == 2 && object.get("arguments")?.is_object())
        .then(|| object.get("name")?.as_str().map(str::to_string))?
}

/// OC: empty arguments are `{}`; otherwise strict JSON, and it must be an object.
pub(crate) fn parse_arguments(raw: &str) -> Result<Value, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(Value::Object(Default::default()));
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(map)) => Ok(Value::Object(map)),
        Ok(Value::Null) => Ok(Value::Object(Default::default())),
        // A stringified object (`"{\"a\":1}"`).
        Ok(Value::String(inner)) => match serde_json::from_str::<Value>(&inner) {
            Ok(Value::Object(map)) => Ok(Value::Object(map)),
            _ => Err("tool arguments must be a JSON object".into()),
        },
        Ok(_) => Err("tool arguments must be a JSON object".into()),
        Err(error) => Err(error.to_string()),
    }
}

fn with_excerpt(message: &str, raw: &str) -> String {
    const EXCERPT: usize = 500;
    let total = raw.chars().count();
    if total == 0 {
        return message.to_string();
    }
    let shown: String = raw.chars().take(EXCERPT).collect();
    let cut = if total > EXCERPT { "\n[truncated]" } else { "" };
    format!(
        "{message}\n\nInput excerpt (first {} of {total} characters):\n{shown}{cut}",
        total.min(EXCERPT)
    )
}

/// Whether a model is OpenAI's family (GPT, o-series, Codex), which is trained on
/// `apply_patch`. Other models get `edit`. Names may carry a `provider/` prefix.
fn prefers_apply_patch(model: &str) -> bool {
    let name = model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase();
    name.starts_with("gpt-")
        || name.starts_with("o1")
        || name.starts_with("o3")
        || name.starts_with("o4")
        || name.contains("codex")
}

/// Offers the model one file-editing tool, the one it is used to. Both would cost
/// tokens and blur the choice. A call to the other still runs: the tool stays registered.
fn tools_for_model(model: &str, tools: Vec<ToolDescriptor>) -> Vec<ToolDescriptor> {
    let dropped = if prefers_apply_patch(model) {
        "edit"
    } else {
        "apply_patch"
    };
    tools
        .into_iter()
        .filter(|tool| tool.name != dropped)
        .collect()
}

fn is_exclusive(name: &str, tools: &[ToolDescriptor]) -> bool {
    if EXCLUSIVE_TOOLS.contains(&name) {
        return true;
    }
    // Subagents are capped by their own semaphore and may run side by side.
    if name == crate::subagent::SUBAGENT_TOOL {
        return false;
    }
    tools
        .iter()
        .find(|tool| tool.name == name)
        .is_none_or(|tool| !tool.read_only)
}

/// The head of `text` within `max_lines` lines and `max_bytes` bytes, never cut
/// inside a character and not ending on a line break: `(head, lines shown, total lines,
/// last line cut)`. `None` when the whole text fits.
fn head_of(text: &str, max_lines: usize, max_bytes: usize) -> Option<(&str, usize, usize, bool)> {
    let total = text.lines().count();
    if total <= max_lines && text.len() <= max_bytes {
        return None;
    }
    let mut end = 0;
    let mut shown = 0;
    let mut cut = false;
    for line in text.split_inclusive('\n') {
        if shown == max_lines {
            break;
        }
        if end + line.len() > max_bytes {
            // Part of this line fits: show it, cut.
            let mut room = max_bytes - end;
            while !line.is_char_boundary(room) {
                room -= 1;
            }
            if room > 0 {
                end += room;
                shown += 1;
                cut = true;
            }
            break;
        }
        end += line.len();
        shown += 1;
    }
    let head = text[..end].trim_end_matches('\n');
    Some((head, shown, total, cut))
}

#[cfg(test)]
pub(crate) fn head_of_for_tests(
    text: &str,
    max_lines: usize,
    max_bytes: usize,
) -> Option<(&str, usize, usize, bool)> {
    head_of(text, max_lines, max_bytes)
}

/// Removes saved tool output older than `max_age`.
fn prune_tool_output(dir: &std::path::Path, max_age: Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > max_age);
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// One step's approvals, asked one at a time in model order, and the user's decline.
pub(crate) struct StepGate {
    /// Calls past their approval point (asked and answered, or finished).
    settled: Mutex<Vec<bool>>,
    changed: Notify,
    declined: Mutex<Option<usize>>,
    /// Fires when the user rejects a call without feedback.
    decline: CancellationToken,
}

impl StepGate {
    fn new(calls: usize) -> Self {
        Self {
            settled: Mutex::new(vec![false; calls]),
            changed: Notify::new(),
            declined: Mutex::new(None),
            decline: CancellationToken::new(),
        }
    }

    fn settle(&self, index: usize) {
        if let Some(flag) = self.settled.lock().unwrap().get_mut(index) {
            *flag = true;
        }
        self.changed.notify_waiters();
    }

    /// Resolves once every earlier call is past its approval point.
    async fn wait_turn(&self, index: usize) {
        loop {
            let notified = self.changed.notified();
            let mut notified = std::pin::pin!(notified);
            notified.as_mut().enable();
            if self.settled.lock().unwrap()[..index]
                .iter()
                .all(|done| *done)
            {
                return;
            }
            notified.await;
        }
    }

    fn decline(&self, index: usize) {
        self.declined.lock().unwrap().get_or_insert(index);
        self.decline.cancel();
    }

    fn declined(&self) -> Option<usize> {
        *self.declined.lock().unwrap()
    }
}

/// The approver one call sees: fills in the call id, waits for the earlier calls'
/// approvals, and reports a rejection without feedback to the step on its own channel
/// (spec section 9 item 5), so no tool's error mapping can turn it into ordinary output.
struct CallApprover {
    inner: Arc<dyn Approver>,
    gate: Arc<StepGate>,
    index: usize,
    call_id: String,
    cancel: CancellationToken,
}

#[async_trait::async_trait]
impl Approver for CallApprover {
    async fn request(
        &self,
        session_id: &str,
        turn_id: &str,
        agent_path: &[String],
        approval: d1v_proto::Approval,
    ) -> Decision {
        self.request_with_feedback(session_id, turn_id, agent_path, approval)
            .await
            .decision
    }

    async fn request_with_feedback(
        &self,
        session_id: &str,
        turn_id: &str,
        agent_path: &[String],
        mut approval: d1v_proto::Approval,
    ) -> ApprovalAnswer {
        if approval.call_id.is_empty() {
            approval.call_id = self.call_id.clone();
        }
        let cancelled = ApprovalAnswer {
            decision: Decision::Cancelled,
            feedback: None,
        };
        tokio::select! {
            () = self.gate.wait_turn(self.index) => {}
            () = self.cancel.cancelled() => return cancelled,
        }
        // An earlier call was declined: the step is ending, ask nothing more.
        if self.gate.declined().is_some() {
            return cancelled;
        }
        let answer = tokio::select! {
            answer = self.inner.request_with_feedback(session_id, turn_id, agent_path, approval) => answer,
            () = self.cancel.cancelled() => cancelled,
        };
        let feedback = answer
            .feedback
            .clone()
            .filter(|text| !text.trim().is_empty());
        if answer.decision == Decision::Reject && feedback.is_none() {
            self.gate.decline(self.index);
        }
        self.gate.settle(self.index);
        ApprovalAnswer {
            decision: answer.decision,
            feedback,
        }
    }
}

/// Exponential from `initial`, doubling per attempt (1-based), capped at `max`, with
/// OC's ×0.8–1.2 jitter.
fn backoff(initial: Duration, max: Duration, attempt: u32) -> Duration {
    let base = initial.as_millis() as f64 * 2f64.powi(attempt.saturating_sub(1).min(20) as i32);
    let base = base.min(max.as_millis() as f64);
    let jitter = 0.8 + 0.4 * pseudo_random();
    Duration::from_millis((base * jitter) as u64)
}

/// OC input repair: a call to `bash` / `Bash` runs as `shell` when this agent has a
/// `shell` tool and no tool of the called name.
fn tool_alias(name: &str, run: &Run, available: &[ToolDescriptor]) -> Option<&'static str> {
    let aliased = matches!(name, "bash" | "Bash")
        && !available.iter().any(|tool| tool.name == name)
        && run.tools.get("shell").is_some();
    aliased.then_some("shell")
}

/// Cheap jitter source; no cryptographic use.
fn pseudo_random() -> f64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos())
        .unwrap_or(0);
    (nanos % 1_000_000) as f64 / 1_000_000.0
}

/// DSH repeat-tool-reminder: one chain per agent, reset by real user input.
struct RepeatTracker {
    key: Option<String>,
    count: u32,
    thresholds: Vec<u32>,
}

impl RepeatTracker {
    fn new(thresholds: Vec<u32>) -> Self {
        Self {
            key: None,
            count: 0,
            thresholds,
        }
    }

    fn reset(&mut self) {
        self.key = None;
        self.count = 0;
    }

    fn observe(&mut self, name: &str, arguments: &Value) -> Option<String> {
        if REPEAT_EXCLUDED.contains(&name) {
            return None;
        }
        let canonical = canonical_json(arguments);
        let key = format!("{name}\u{0}{canonical}");
        if self.key.as_deref() == Some(key.as_str()) {
            self.count += 1;
        } else {
            self.key = Some(key);
            self.count = 1;
        }
        let first = *self.thresholds.first()?;
        if self.count == first {
            Some(REPEAT_GENTLE.to_string())
        } else if self.thresholds[1..].contains(&self.count) {
            let preview: String = canonical.chars().take(500).collect();
            Some(format!(
                "Repeated tool call detected:\n- tool: {name}\n- consecutive_calls: {}\n- arguments: {preview}\nThe repeated calls are not making progress. Do not call this tool with these exact arguments again. Inspect the latest result and choose a different action, different arguments, or finish the task if enough evidence has been gathered.",
                self.count
            ))
        } else {
            None
        }
    }
}

/// JSON with object keys sorted recursively.
fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let fields: Vec<String> = keys
                .into_iter()
                .map(|key| {
                    format!(
                        "{}:{}",
                        Value::String(key.clone()),
                        canonical_json(&map[key])
                    )
                })
                .collect();
            format!("{{{}}}", fields.join(","))
        }
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(canonical_json)
                .collect::<Vec<_>>()
                .join(",")
        ),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn one_file_editing_tool_per_model_family() {
        for model in ["gpt-5.5", "openai/gpt-4.1", "o3", "o4-mini", "gpt-5-codex"] {
            assert!(prefers_apply_patch(model), "{model}");
        }
        for model in [
            "claude-sonnet-5-5",
            "fake-model",
            "kimi-k2.6",
            "gemini-2.5-pro",
        ] {
            assert!(!prefers_apply_patch(model), "{model}");
        }
        let tool = |name: &str| ToolDescriptor {
            name: name.into(),
            description: String::new(),
            parameters: json!({}),
            read_only: false,
        };
        let names = |model: &str| -> Vec<String> {
            let tools = vec![tool("read"), tool("edit"), tool("apply_patch")];
            tools_for_model(model, tools)
                .into_iter()
                .map(|t| t.name)
                .collect()
        };
        assert_eq!(names("gpt-5.5"), ["read", "apply_patch"]);
        assert_eq!(names("claude-sonnet-5-5"), ["read", "edit"]);
    }

    #[test]
    fn argument_parsing() {
        assert_eq!(parse_arguments("").unwrap(), json!({}));
        assert_eq!(parse_arguments("  ").unwrap(), json!({}));
        assert_eq!(parse_arguments("{\"a\":1}").unwrap(), json!({"a":1}));
        assert_eq!(
            parse_arguments("\"{\\\"a\\\":1}\"").unwrap(),
            json!({"a":1})
        );
        assert!(parse_arguments("{bad").is_err());
        assert!(parse_arguments("[1]").is_err());
    }

    #[test]
    fn defaults_follow_the_spec() {
        let config = AgentConfig::default();
        // DSH `maxActiveSubagents`.
        assert_eq!(config.subagent_concurrency, 8);
        // OC schedule.
        assert_eq!(config.max_retries, 10);
        assert_eq!(config.retry_initial_delay, Duration::from_secs(2));
        assert_eq!(config.retry_max_delay, Duration::from_secs(10));
        assert_eq!(config.retry_after_max, Duration::from_secs(15 * 60));
        assert_eq!(config.unreachable_window, Duration::from_secs(3_600));
        assert_eq!(config.unreachable_max_delay, Duration::from_secs(30));
        // OC retries 409 and 5xx, not other 4xx.
        assert!(
            LlmError::Http {
                status: 409,
                body: String::new()
            }
            .is_retryable()
        );
        assert!(
            !LlmError::Http {
                status: 404,
                body: String::new()
            }
            .is_retryable()
        );
    }

    #[test]
    fn backoff_doubles_up_to_the_cap() {
        let second = Duration::from_secs(1);
        for (attempt, expected) in [(1, 2), (2, 4), (3, 8), (4, 10), (9, 10)] {
            let delay = backoff(2 * second, 10 * second, attempt);
            let expected = Duration::from_secs(expected);
            assert!(delay >= expected.mul_f64(0.8) && delay <= expected.mul_f64(1.2));
        }
        let delay = backoff(2 * second, 30 * second, 9);
        assert!(delay >= Duration::from_secs(24) && delay <= Duration::from_secs(36));
    }

    #[test]
    fn repeat_thresholds() {
        let mut tracker = RepeatTracker::new(vec![3, 5, 8]);
        let args = json!({"b": 1, "a": 2});
        let same = json!({"a": 2, "b": 1});
        let texts: Vec<Option<String>> = (0..8)
            .map(|index| tracker.observe("read", if index % 2 == 0 { &args } else { &same }))
            .collect();
        assert!(texts[0].is_none() && texts[1].is_none());
        assert_eq!(texts[2].as_deref(), Some(REPEAT_GENTLE));
        assert!(texts[4].as_ref().unwrap().contains("consecutive_calls: 5"));
        assert!(texts[7].as_ref().unwrap().contains("consecutive_calls: 8"));
        assert!(tracker.observe("grep", &args).is_none());
        assert!(tracker.observe(WRAP_UP_TOOL, &args).is_none());
    }
}

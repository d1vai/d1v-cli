//! The session bus: agent sessions on one daemon talking to each other, modelled on how
//! Claude Code desktop sessions do it (ListAgents, SendMessage with `notify_when_idle`).
//!
//! - `sessions_list` shows the other top-level sessions: id, title, folder, state and
//!   when each last changed.
//! - `session_send` puts a message into another session's inbox as
//!   [`MessageSource::Session`] with [`Delivery::Queue`] and wakes it: an idle session
//!   starts a turn at once, a busy one reads the message when its current turn ends.
//!   The receiver's model sees it inside a `<session-message from="…">` envelope
//!   (`history::session_envelope`): a teammate's request, never the user's authority.
//!   `MessageSource::Session` cannot authorize anything.
//! - `notify_when_idle` (with or without a message) is a one-shot subscription: when
//!   the target next ends a turn, or is archived, the subscriber receives a
//!   `<session-idle …>` system notice and is woken. Subscriptions live in memory and do
//!   not survive a daemon restart.
//!
//! Only a session's main agent gets these tools. Subagents report to their parent
//! through their `<background-result>`; letting them message other sessions would let
//! work leave the session without the parent seeing it.
//!
//! Ping-pong is bounded by two rules, both enforced by `session_send`:
//! 1. Rate: at most [`SEND_RATE_LIMIT`] messages per sender in any
//!    [`SEND_RATE_WINDOW`].
//! 2. Unattended sends: a turn that no person started (it was started by another
//!    session's message or a system notice) counts its delivered messages; once a
//!    session has sent [`MAX_UNATTENDED_SENDS`] such messages since a person last wrote
//!    to it, further sends are refused until the user writes again. Two sessions that
//!    keep replying to each other therefore stop after at most
//!    `2 * MAX_UNATTENDED_SENDS + 1` messages. The count is read from the session log,
//!    so it survives a restart. The runner's unattended-turn pause
//!    (`MAX_UNATTENDED_TURNS` in the daemon) is a second, independent backstop.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use d1v_core::{CoreError, Services, Tool, ToolContext, ToolOutput, now_ms};
use d1v_proto::{
    Delivery, Event, EventBody, MessageSource, PermissionPreset, SessionInfo, SessionState,
    ToolDescriptor, ToolStatus, TurnOutcome,
};
use serde_json::{Value, json};

use crate::history::xml_attribute;

pub const SESSIONS_LIST_TOOL: &str = "sessions_list";
pub(crate) const SEND_TO_PARENT_TOOL: &str = "send_to_parent";
pub const SESSION_SEND_TOOL: &str = "session_send";
pub const SESSION_READ_TOOL: &str = "session_read";
/// Messages `session_read` returns by default, and at most.
pub const READ_DEFAULT: usize = 20;
pub const READ_MAX: usize = 50;
/// Characters kept of one message, and of all of them together.
pub const READ_MESSAGE_CHARS: usize = 4_000;
pub const READ_TOTAL_CHARS: usize = 16_000;
/// Messages one session may send in any [`SEND_RATE_WINDOW`].
pub const SEND_RATE_LIMIT: usize = 10;
pub const SEND_RATE_WINDOW: Duration = Duration::from_secs(60);
/// Messages a session may send from turns no person started, before the user writes to
/// it again.
pub const MAX_UNATTENDED_SENDS: u32 = 4;
/// Longest message, in characters.
pub const MAX_MESSAGE_CHARS: usize = 20_000;
/// Sessions `sessions_list` shows, most recently changed first.
const LIST_LIMIT: usize = 50;

const LIST_DESCRIPTION: &str = "List the other agent sessions of this user on this computer that you can message with session_send: id, title, folder, state (idle, running, waiting for approval, interrupted) and when each last changed. Your own session and subagents are not listed. Use it to find an id before sending. Do not call it repeatedly to watch a session; use session_send with notify_when_idle instead.";

fn send_description() -> String {
    format!(
        "Send a message to another agent session of this user, by the id sessions_list gives. An idle session starts a turn on the message at once; a busy one reads it when its turn ends. The receiver sees a `<session-message from=\"<your session id>\">` from a teammate, never the user, so it cannot grant permission. Make the message self-contained: the receiver does not see your conversation. notify_when_idle also sends a `<session-idle>` notice when the target next ends a turn or is archived; with only to and notify_when_idle set, the call just subscribes. Replies arrive as new messages: do not poll, wait or predict them. Reply only when you have something to say. Limits: {SEND_RATE_LIMIT} messages per minute, and at most {MAX_UNATTENDED_SENDS} from turns no person started before the user writes to you again."
    )
}

/// Sends of one session in a sliding window.
#[derive(Debug, Default)]
pub(crate) struct RateWindow {
    sent: VecDeque<Instant>,
}

impl RateWindow {
    /// Takes a slot at `now`, or returns how long until one frees up.
    pub(crate) fn try_take(
        &mut self,
        now: Instant,
        limit: usize,
        window: Duration,
    ) -> Result<(), Duration> {
        while self
            .sent
            .front()
            .is_some_and(|at| now.duration_since(*at) >= window)
        {
            self.sent.pop_front();
        }
        if self.sent.len() >= limit {
            let oldest = *self.sent.front().expect("limit is at least one");
            return Err(window.saturating_sub(now.duration_since(oldest)));
        }
        self.sent.push_back(now);
        Ok(())
    }
}

/// Messages `session_send` delivered from turns that no person started, since a person
/// last wrote to the session. Read from the main agent's events of its log.
pub(crate) fn unattended_sends(events: &[Event]) -> u32 {
    let mut sends: HashSet<(&str, &str)> = HashSet::new();
    let mut count = 0;
    // Whether the turn in progress (or about to start) had a message from a person.
    let mut person = false;
    for event in events.iter().filter(|event| event.agent_path == ["main"]) {
        match &event.body {
            EventBody::Message { source, .. } if source.can_authorize() => {
                person = true;
                count = 0;
            }
            EventBody::TurnFinished { .. } => person = false,
            EventBody::ToolCall {
                turn_id,
                call_id,
                name,
                arguments,
            } if matches!(name.as_str(), SESSION_SEND_TOOL | SEND_TO_PARENT_TOOL)
                && message_of(arguments).is_some() =>
            {
                sends.insert((turn_id, call_id));
            }
            EventBody::ToolResult {
                turn_id,
                call_id,
                status: ToolStatus::Ok,
                ..
            } if !person && sends.contains(&(turn_id.as_str(), call_id.as_str())) => {
                count += 1;
            }
            _ => {}
        }
    }
    count
}

fn text_argument(arguments: &Value, name: &str) -> Option<String> {
    arguments
        .get(name)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty() && *text != "undefined" && *text != "null")
        .map(str::to_string)
}

fn message_of(arguments: &Value) -> Option<String> {
    text_argument(arguments, "message")
}

fn flag(arguments: &Value, name: &str) -> bool {
    match arguments.get(name) {
        Some(Value::Bool(value)) => *value,
        Some(Value::String(text)) => text == "true",
        _ => false,
    }
}

/// The word for a session's state in tool output.
pub fn state_word(state: SessionState) -> &'static str {
    match state {
        SessionState::Idle => "idle",
        SessionState::Running => "running",
        SessionState::Waiting => "waiting for approval",
        SessionState::Interrupted => "interrupted",
        SessionState::Archived => "archived",
    }
}

fn ago(ms: i64) -> String {
    let seconds = (ms / 1000).max(0);
    match seconds {
        0..60 => "just now".into(),
        60..3_600 => format!("{} min ago", seconds / 60),
        3_600..86_400 => format!("{} h ago", seconds / 3_600),
        _ => format!("{} d ago", seconds / 86_400),
    }
}

fn outcome_word(outcome: TurnOutcome) -> &'static str {
    match outcome {
        TurnOutcome::Completed => "completed",
        TurnOutcome::Interrupted => "interrupted",
        TurnOutcome::Failed => "failed",
        TurnOutcome::StepLimit => "step_limit",
    }
}

/// The `<session-idle>` notice for a subscriber.
pub fn idle_notice(target: &SessionInfo, outcome: Option<TurnOutcome>) -> String {
    let title = xml_attribute(&target.title);
    let id = xml_attribute(&target.id);
    match outcome {
        Some(outcome) => format!(
            "<session-idle session=\"{id}\" title=\"{title}\" state=\"idle\" outcome=\"{}\">\nSession {id} (\"{title}\") ended its turn and is idle. A reply, if it sent one, arrives as its own <session-message>.\n</session-idle>",
            outcome_word(outcome)
        ),
        None => format!(
            "<session-idle session=\"{id}\" title=\"{title}\" state=\"deleted\">\nSession {id} (\"{title}\") was archived and will not reply.\n</session-idle>"
        ),
    }
}

/// Shared by the two tools and told by the agent when a turn ends or a session goes.
pub struct SessionBus {
    services: Services,
    rate_limit: usize,
    rate_window: Duration,
    sent: Mutex<HashMap<String, RateWindow>>,
    /// Target → sessions waiting for it to go idle, in subscription order.
    watchers: Mutex<HashMap<String, Vec<String>>>,
}

impl SessionBus {
    pub fn new(services: Services) -> Self {
        Self {
            services,
            rate_limit: SEND_RATE_LIMIT,
            rate_window: SEND_RATE_WINDOW,
            sent: Mutex::default(),
            watchers: Mutex::default(),
        }
    }

    /// Sessions waiting for `target` to go idle.
    pub fn watchers_of(&self, target: &str) -> Vec<String> {
        self.watchers
            .lock()
            .unwrap()
            .get(target)
            .cloned()
            .unwrap_or_default()
    }

    /// One-shot: `subscriber` gets a `<session-idle>` notice when `target` next ends a
    /// turn or is archived. Used by `session_send` and by linked subtasks
    /// (`sessions.create` with `report_to`).
    pub fn subscribe(&self, subscriber: &str, target: &str) {
        let mut watchers = self.watchers.lock().unwrap();
        let list = watchers.entry(target.to_string()).or_default();
        if !list.iter().any(|id| id == subscriber) {
            list.push(subscriber.to_string());
        }
    }

    /// A session's turn ended: its watchers are told once and woken.
    pub fn turn_ended(&self, session_id: &str, outcome: TurnOutcome) {
        let Some(subscribers) = self.watchers.lock().unwrap().remove(session_id) else {
            return;
        };
        let Ok(target) = self.services.store.session(session_id) else {
            return;
        };
        self.notify(&subscribers, &idle_notice(&target, Some(outcome)));
    }

    /// A session was archived: its watchers are told it will not reply, and its own
    /// subscriptions are dropped.
    pub fn session_archived(&self, session_id: &str) {
        let subscribers = {
            let mut watchers = self.watchers.lock().unwrap();
            for list in watchers.values_mut() {
                list.retain(|id| id != session_id);
            }
            watchers.retain(|_, list| !list.is_empty());
            watchers.remove(session_id)
        };
        let Some(subscribers) = subscribers else {
            return;
        };
        let Ok(target) = self.services.store.session(session_id) else {
            return;
        };
        self.notify(&subscribers, &idle_notice(&target, None));
    }

    fn notify(&self, subscribers: &[String], notice: &str) {
        for subscriber in subscribers {
            match self.services.store.session(subscriber) {
                Ok(session) if session.state != SessionState::Archived => {}
                _ => continue,
            }
            match self.services.store.push_inbox(
                subscriber,
                MessageSource::System,
                notice,
                Delivery::Queue,
            ) {
                Ok(_) => {
                    self.services.sink.inbox_changed(subscriber);
                    self.services.waker.wake(subscriber);
                }
                Err(error) => {
                    tracing::warn!(subscriber, %error, "could not deliver a session-idle notice")
                }
            }
        }
    }

    /// The sessions the one with `id` can write to.
    pub(crate) fn others(&self, id: &str) -> d1v_core::Result<Vec<SessionInfo>> {
        let mut sessions = self.services.store.sessions(false)?;
        sessions.retain(|session| {
            session.id != id
                && session.parent_id.is_none()
                && session.side_of.is_none()
                && session.state != SessionState::Archived
        });
        Ok(sessions)
    }

    fn list(&self, ctx: &ToolContext) -> ToolOutput {
        let mut others = match self.others(&ctx.session_id) {
            Ok(others) => others,
            Err(error) => return ToolOutput::error(format!("could not list sessions: {error}")),
        };
        others.sort_by_key(|session| std::cmp::Reverse(session.updated_at));
        let total = others.len();
        others.truncate(LIST_LIMIT);
        let detail = json!({
            "sessions": others.iter().map(|session| json!({
                "id": session.id,
                "title": session.title,
                "emoji": session.emoji,
                "cwd": session.cwd,
                "state": session.state,
                "updated_at": session.updated_at,
            })).collect::<Vec<_>>(),
        });
        if others.is_empty() {
            return ToolOutput::ok("No other sessions.").with_detail(detail);
        }
        let now = now_ms();
        let mut lines = vec![format!(
            "{total} other session{}:",
            if total == 1 { "" } else { "s" }
        )];
        for session in &others {
            lines.push(format!(
                "- {} \"{}\" — {} — {} — updated {}",
                session.id,
                session.title,
                state_word(session.state),
                session.cwd,
                ago(now - session.updated_at)
            ));
        }
        if total > others.len() {
            lines.push(format!(
                "({} older sessions not shown)",
                total - others.len()
            ));
        }
        ToolOutput::ok(lines.join("\n")).with_detail(detail)
    }

    /// `session_read`: the latest user and assistant messages of another session.
    fn read(&self, ctx: &ToolContext, arguments: &Value) -> ToolOutput {
        if ctx.agent_path.len() > 1 {
            return ToolOutput::error("Only a session's main agent can read other sessions.");
        }
        let Some(id) = text_argument(arguments, "id") else {
            return ToolOutput::error("invalid arguments: `id` must be a session id");
        };
        if id == ctx.session_id {
            return ToolOutput::error(
                "That is your own session; its conversation is already in front of you.",
            );
        }
        let last = match arguments.get("last") {
            None | Some(Value::Null) => READ_DEFAULT,
            Some(value) => match value
                .as_u64()
                .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
            {
                Some(last) if last >= 1 => (last as usize).min(READ_MAX),
                _ => {
                    return ToolOutput::error(format!(
                        "invalid arguments: `last` must be a number from 1 to {READ_MAX}"
                    ));
                }
            },
        };
        let target = match self.services.store.session(&id) {
            Ok(target) => target,
            Err(CoreError::NotFound(_)) => {
                return ToolOutput::error(format!(
                    "No session \"{id}\". Call sessions_list for the ids of the other sessions."
                ));
            }
            Err(error) => {
                return ToolOutput::error(format!("could not read session {id}: {error}"));
            }
        };
        if target.side_of.is_some() || target.parent_id.is_some() {
            return ToolOutput::error(format!(
                "Session {id} is a side conversation or a subagent and cannot be read."
            ));
        }
        let events = match self.services.store.events(&id, 0, 0) {
            Ok(events) => events,
            Err(error) => {
                return ToolOutput::error(format!("could not read session {id}: {error}"));
            }
        };
        let messages = readable_messages(&events, last);
        let detail = json!({
            "id": target.id,
            "title": target.title,
            "state": target.state,
            "messages": messages.len(),
        });
        let mut out = format!(
            "Session {} (\"{}\"), {} — {}:",
            target.id,
            target.title,
            state_word(target.state),
            target.cwd
        );
        if messages.is_empty() {
            out.push_str("\nNo messages yet.");
        }
        for (role, text) in &messages {
            out.push_str(&format!("\n\n[{role}]\n{text}"));
        }
        ToolOutput::ok(out).with_detail(detail)
    }

    /// True when what the session works on now goes back to a message from another device,
    /// through other sessions too. A device that may not use Full Access sessions must not
    /// reach one by asking a session it may use. A Full Access session on the way ends the
    /// search: only a device with Full Control can have written to it.
    fn led_from_another_device(&self, session_id: &str) -> bool {
        let mut id = session_id.to_string();
        let mut seen = HashSet::new();
        while seen.insert(id.clone()) {
            // What cannot be read is not trusted.
            let Ok(events) = self.services.store.events(&id, 0, 0) else {
                return true;
            };
            let source = events.iter().rev().find_map(|event| match &event.body {
                EventBody::Message { source, .. }
                    if event.agent_path == ["main"] && *source != MessageSource::System =>
                {
                    Some(source.clone())
                }
                _ => None,
            });
            match source {
                Some(MessageSource::RemoteUser) => return true,
                Some(MessageSource::Session { session_id, .. }) => {
                    match self.services.store.session(&session_id) {
                        Ok(sender) if sender.preset == PermissionPreset::FullAccess => {
                            return false;
                        }
                        _ => id = session_id,
                    }
                }
                _ => return false,
            }
        }
        false
    }

    fn send(&self, ctx: &ToolContext, arguments: &Value, to_parent: bool) -> ToolOutput {
        if ctx.agent_path.len() > 1 {
            return ToolOutput::error(
                "Only a session's main agent can message other sessions; report to your parent instead.",
            );
        }
        let Some(to) = text_argument(arguments, "to") else {
            return ToolOutput::error(
                "invalid arguments: `to` must be a session id from sessions_list",
            );
        };
        let message = message_of(arguments);
        let notify = flag(arguments, "notify_when_idle");
        if message.is_none() && !notify {
            return ToolOutput::error(
                "invalid arguments: give `message`, or set `notify_when_idle` to be told when the session goes idle",
            );
        }
        if to == ctx.session_id {
            return ToolOutput::error(
                "You cannot send a message to your own session. `to` must be another session's id from sessions_list.",
            );
        }
        let target = match self.services.store.session(&to) {
            Ok(target) => target,
            Err(CoreError::NotFound(_)) => {
                return ToolOutput::error(format!(
                    "No session \"{to}\". Call sessions_list for the ids of the other sessions."
                ));
            }
            Err(error) => {
                return ToolOutput::error(format!("could not read session {to}: {error}"));
            }
        };
        if target.state == SessionState::Archived {
            return ToolOutput::error(format!(
                "Session {to} (\"{}\") is archived and cannot receive messages.",
                target.title
            ));
        }
        let title = target.title.clone();
        let mut detail = json!({
            "to": to,
            "to_title": title,
            "notify_when_idle": notify,
        });

        let Some(message) = message else {
            self.subscribe(&ctx.session_id, &to);
            detail["delivery"] = json!("subscribed");
            return ToolOutput::ok(format!(
                "You will receive a <session-idle session=\"{to}\"> notice when session {to} (\"{title}\", now {}) next ends a turn or is archived. Do not poll or wait for it.",
                state_word(target.state)
            ))
            .with_detail(detail);
        };
        if message.chars().count() > MAX_MESSAGE_CHARS {
            return ToolOutput::error(format!(
                "The message is longer than {MAX_MESSAGE_CHARS} characters. Shorten it, or write the details to a file and send its path."
            ));
        }
        if target.preset == PermissionPreset::FullAccess
            && ctx.current_preset() != PermissionPreset::FullAccess
            && self.led_from_another_device(&ctx.session_id)
        {
            return ToolOutput::error(format!(
                "Not sent: session {to} (\"{title}\") works without asking for permission, and this turn was started from another device. The user can write to that session on the computer itself."
            ));
        }
        let events = self
            .services
            .store
            .events(&ctx.session_id, 0, 0)
            .unwrap_or_default();
        if unattended_sends(&events) >= MAX_UNATTENDED_SENDS {
            return ToolOutput::error(format!(
                "Not sent: this session has already sent {MAX_UNATTENDED_SENDS} messages to other sessions from turns no person started. Stop messaging, finish your turn, and tell the user where things stand; sending resumes after the user writes to you."
            ));
        }
        let allowed = self
            .sent
            .lock()
            .unwrap()
            .entry(ctx.session_id.clone())
            .or_default()
            .try_take(Instant::now(), self.rate_limit, self.rate_window);
        if let Err(wait) = allowed {
            return ToolOutput::error(format!(
                "Not sent: at most {} messages per minute. Try again in {} s, or combine what you have to say into one message.",
                self.rate_limit,
                wait.as_secs().max(1)
            ));
        }
        // The side title is derived from the private first question.
        let sender_title = if to_parent {
            Some("Side Chat".into())
        } else {
            self.services
                .store
                .session(&ctx.session_id)
                .ok()
                .map(|session| session.title)
        };
        let source = MessageSource::Session {
            session_id: ctx.session_id.clone(),
            title: sender_title,
        };
        if let Err(error) = self
            .services
            .store
            .push_inbox(&to, source, &message, Delivery::Queue)
        {
            return ToolOutput::error(format!("could not deliver the message: {error}"));
        }
        self.services.sink.inbox_changed(&to);
        // Subscribe before the wake, so even a very short turn is noticed.
        if notify {
            self.subscribe(&ctx.session_id, &to);
        }
        self.services.waker.wake(&to);

        let (delivery, opening) = match target.state {
            SessionState::Idle => (
                "delivered",
                format!(
                    "Delivered to session {to} (\"{title}\"). It was idle and starts a turn on your message now."
                ),
            ),
            SessionState::Interrupted => (
                "queued",
                format!(
                    "Queued for session {to} (\"{title}\"). It was interrupted and reads your message when the user resumes it."
                ),
            ),
            state => (
                "queued",
                format!(
                    "Queued for session {to} (\"{title}\"). It is {} and reads your message when its current turn ends.",
                    state_word(state)
                ),
            ),
        };
        detail["delivery"] = json!(delivery);
        if to_parent {
            return ToolOutput::ok(opening).with_detail(detail);
        }
        let follow = if notify {
            format!(
                " You will receive a <session-idle session=\"{to}\"> notice when it next ends a turn."
            )
        } else {
            // Without this, models say they will report back when the other one is done.
            " You will not be told when it finishes unless it writes back: if the user expects that from you, call again with only `to` and `notify_when_idle`.".into()
        };
        ToolOutput::ok(format!(
            "{opening}{follow} A reply, if it sends one, arrives as a <session-message from=\"{to}\"> message. Do not poll, sleep or wait for it; continue with other work or end your turn."
        ))
        .with_detail(detail)
    }
}

/// The last `last` user and assistant texts of a session's main agent, oldest first:
/// each cut to [`READ_MESSAGE_CHARS`], all of them to about [`READ_TOTAL_CHARS`] (older
/// ones are dropped first).
const MAIN_AGENT_PATH: &str = "main";

pub(crate) fn readable_messages(events: &[Event], last: usize) -> Vec<(&'static str, String)> {
    let mut out: Vec<(&'static str, String)> = Vec::new();
    let mut total = 0;
    let main = [MAIN_AGENT_PATH.to_string()];
    for event in crate::rewind::visible_on(events, &main).into_iter().rev() {
        if out.len() >= last {
            break;
        }
        let (role, text) = match &event.body {
            EventBody::Message { source, text, .. } => {
                let role = match source {
                    MessageSource::User | MessageSource::RemoteUser => "user",
                    MessageSource::Session { .. } => "session message",
                    MessageSource::System => continue,
                };
                (role, text)
            }
            EventBody::AssistantText { text, .. } => ("assistant", text),
            _ => continue,
        };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let mut text = clip(text, READ_MESSAGE_CHARS);
        let room = READ_TOTAL_CHARS.saturating_sub(total);
        if room == 0 {
            break;
        }
        if text.chars().count() > room {
            text = clip(&text, room);
        }
        total += text.chars().count();
        out.push((role, text));
    }
    out.reverse();
    out
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let head: String = text.chars().take(max.saturating_sub(1)).collect();
    format!("{head}…")
}

pub struct SessionReadTool {
    bus: Arc<SessionBus>,
}

impl SessionReadTool {
    pub fn new(bus: Arc<SessionBus>) -> Self {
        Self { bus }
    }
}

#[async_trait]
impl Tool for SessionReadTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: SESSION_READ_TOOL.into(),
            description: format!(
                "Read the latest messages of another agent session of this user, by the id sessions_list gives, or one the user mentioned: its title and state, then its last user and assistant messages, oldest first, each trimmed. Use it to catch up on what another session found or decided before you message it or build on its work. Default {READ_DEFAULT} messages, at most {READ_MAX}. It shows no tool calls or subagents."
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "The id of the session to read."},
                    "last": {"type": "integer", "description": "How many of its latest messages to read (default 20, at most 50)."}
                },
                "required": ["id"],
                "additionalProperties": false
            }),
            read_only: true,
        }
    }

    async fn call(&self, ctx: &ToolContext, arguments: Value) -> ToolOutput {
        self.bus.read(ctx, &arguments)
    }
}

pub struct SessionsListTool {
    bus: Arc<SessionBus>,
}

impl SessionsListTool {
    pub fn new(bus: Arc<SessionBus>) -> Self {
        Self { bus }
    }
}

#[async_trait]
impl Tool for SessionsListTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: SESSIONS_LIST_TOOL.into(),
            description: LIST_DESCRIPTION.into(),
            parameters: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            read_only: true,
        }
    }

    async fn call(&self, ctx: &ToolContext, _arguments: Value) -> ToolOutput {
        self.bus.list(ctx)
    }
}

/// The only way a side conversation can initiate a message. The model never
/// supplies a destination and a grant cannot carry over to another message.
pub(crate) struct SendToParentTool(pub(crate) Arc<SessionBus>);

#[async_trait]
impl Tool for SendToParentTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: SEND_TO_PARENT_TOOL.into(),
            description: "When the user explicitly asks to forward something from this side chat to its main session, submit a short standalone message for one-time review. Only the approved text is sent. A busy main session queues it.".into(),
            parameters: json!({
                "type":"object", "properties":{"message":{"type":"string","minLength":1,"maxLength":1500}},
                "required":["message"],"additionalProperties":false
            }),
            read_only: false,
        }
    }

    async fn call(&self, ctx: &ToolContext, arguments: Value) -> ToolOutput {
        use d1v_proto::{Approval, Decision};
        let Some(message) = message_of(&arguments).filter(|s| {
            s.chars().count() <= 1500 && arguments.as_object().is_some_and(|o| o.len() == 1)
        }) else {
            return ToolOutput::error("Provide only message (1–1500 characters).");
        };
        let store = &ctx.services.store;
        let Ok(side) = store.session(&ctx.session_id) else {
            return ToolOutput::error("Side chat unavailable.");
        };
        if ctx.agent_path != [MAIN_AGENT_PATH]
            || side.parent_id.is_some()
            || side.state == SessionState::Archived
        {
            return ToolOutput::denied("Only an active side chat can forward a message.");
        }
        let Some(parent) = side
            .side_of
            .and_then(|id| store.session(&id).ok())
            .filter(|p| {
                p.side_of.is_none() && p.parent_id.is_none() && p.state != SessionState::Archived
            })
        else {
            return ToolOutput::error("No active main session for this side chat.");
        };
        let approval = Approval {
            id: d1v_core::new_id("apr"),
            call_id: String::new(),
            tool: SEND_TO_PARENT_TOOL.into(),
            summary: format!("Send to main session “{}”?", parent.title),
            subject: message.clone(),
            diff: None,
            grant_pattern: None,
            local_only: true,
            unsandboxed: false,
        };
        let answer = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return ToolOutput::denied("Cancelled. Nothing sent."),
            answer = ctx.services.approver.request_with_feedback(&ctx.session_id, &ctx.turn_id, &ctx.agent_path, approval) => answer,
        };
        if answer.decision != Decision::AllowOnce || ctx.cancel.is_cancelled() {
            return ToolOutput::denied(format!(
                "Not approved. Nothing sent. {}",
                answer.feedback.unwrap_or_default()
            ));
        }
        self.0
            .send(ctx, &json!({"to":parent.id,"message":message}), true)
    }
}

pub struct SessionSendTool {
    bus: Arc<SessionBus>,
}

impl SessionSendTool {
    pub fn new(bus: Arc<SessionBus>) -> Self {
        Self { bus }
    }
}

#[async_trait]
impl Tool for SessionSendTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: SESSION_SEND_TOOL.into(),
            description: send_description(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "to": {"type": "string", "description": "The id of the session to message, from sessions_list."},
                    "message": {"type": "string", "description": "What to send; it must stand on its own. Omit to only subscribe with notify_when_idle."},
                    "notify_when_idle": {"type": "boolean", "description": "Also get one <session-idle> notice when it next ends a turn (default false)."}
                },
                "required": ["to"],
                "additionalProperties": false
            }),
            read_only: false,
        }
    }

    async fn call(&self, ctx: &ToolContext, arguments: Value) -> ToolOutput {
        self.bus.send(ctx, &arguments, false)
    }
}

#[cfg(test)]
impl SessionBus {
    pub(crate) fn with_rate(services: Services, limit: usize, window: Duration) -> Self {
        Self {
            rate_limit: limit,
            rate_window: window,
            ..Self::new(services)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use d1v_core::{
        CancellationToken, EventLog, Inbox, NewSession, SessionPatch, SessionStore, SessionWaker,
        ToolContext,
    };
    use d1v_proto::PermissionPreset;

    use super::*;
    use crate::testing::{Harness, ScriptedLlm};

    #[derive(Default)]
    struct RecordingWaker(Mutex<Vec<String>>);

    impl SessionWaker for RecordingWaker {
        fn wake(&self, session_id: &str) {
            self.0.lock().unwrap().push(session_id.to_string());
        }
    }

    struct Bed {
        harness: Harness,
        waker: Arc<RecordingWaker>,
        bus: Arc<SessionBus>,
    }

    impl Bed {
        fn new() -> Self {
            Self::with_rate(SEND_RATE_LIMIT)
        }

        fn with_rate(limit: usize) -> Self {
            let harness = Harness::new(ScriptedLlm::new(vec![]));
            let waker = Arc::new(RecordingWaker::default());
            let services = Services {
                waker: waker.clone(),
                ..harness.services.clone()
            };
            let bus = Arc::new(SessionBus::with_rate(services, limit, SEND_RATE_WINDOW));
            Self {
                harness,
                waker,
                bus,
            }
        }

        fn me(&self) -> String {
            self.harness.session.id.clone()
        }

        fn session(&self, title: &str, state: SessionState) -> String {
            self.child(title, state, None)
        }

        fn child(&self, title: &str, state: SessionState, parent: Option<&str>) -> String {
            let store = &self.harness.store;
            let session = store
                .create_session(NewSession {
                    title: title.into(),
                    cwd: format!("/work/{title}"),
                    parent_id: parent.map(str::to_string),
                    model: "m".into(),
                    ..NewSession::default()
                })
                .unwrap();
            store
                .update_session(
                    &session.id,
                    SessionPatch {
                        state: Some(state),
                        ..SessionPatch::default()
                    },
                )
                .unwrap();
            session.id
        }

        fn ctx(&self, session_id: &str) -> ToolContext {
            ToolContext {
                session_id: session_id.into(),
                turn_id: "turn_1".into(),
                agent_path: vec!["main".into()],
                cwd: std::env::temp_dir(),
                preset: PermissionPreset::Ask,
                may_write: true,
                cancel: CancellationToken::new(),
                services: self.harness.services.clone(),
            }
        }

        async fn send(&self, from: &str, arguments: Value) -> ToolOutput {
            SessionSendTool::new(self.bus.clone())
                .call(&self.ctx(from), arguments)
                .await
        }

        fn inbox(&self, session_id: &str) -> Vec<d1v_core::InboxItem> {
            self.harness.store.take_inbox(session_id, false).unwrap()
        }

        fn wakes(&self) -> Vec<String> {
            std::mem::take(&mut *self.waker.0.lock().unwrap())
        }

        /// Logs one turn of `session_id` started by `source` that called session_send
        /// with a message and got an ok result.
        fn log_turn_with_send(&self, session_id: &str, source: MessageSource, turn: &str) {
            let path = vec!["main".to_string()];
            let store = &self.harness.store;
            for body in [
                EventBody::Message {
                    source,
                    text: "hi".into(),
                    attachments: Vec::new(),
                    mentions: Vec::new(),
                },
                EventBody::TurnStarted {
                    turn_id: turn.into(),
                    plan: false,
                },
                EventBody::ToolCall {
                    turn_id: turn.into(),
                    call_id: "call_1".into(),
                    name: SESSION_SEND_TOOL.into(),
                    arguments: json!({"to": "ses_x", "message": "hello"}),
                },
                EventBody::ToolResult {
                    turn_id: turn.into(),
                    call_id: "call_1".into(),
                    status: ToolStatus::Ok,
                    output: "Delivered".into(),
                    detail: None,
                },
                EventBody::TurnFinished {
                    turn_id: turn.into(),
                    outcome: TurnOutcome::Completed,
                    wrap_up: None,
                    usage: Default::default(),
                },
            ] {
                store.append_event(session_id, &path, body).unwrap();
            }
        }
    }

    #[tokio::test]
    async fn sessions_list_shows_the_other_top_level_sessions() {
        let bed = Bed::new();
        let idle = bed.session("Idle one", SessionState::Idle);
        let busy = bed.session("Busy one", SessionState::Running);
        let waiting = bed.session("Waiting one", SessionState::Waiting);
        bed.session("Gone", SessionState::Archived);
        bed.child("Child", SessionState::Idle, Some(&idle));

        let output = SessionsListTool::new(bed.bus.clone())
            .call(&bed.ctx(&bed.me()), json!({}))
            .await;
        assert_eq!(output.status, ToolStatus::Ok);
        let text = &output.output;
        assert!(text.starts_with("3 other sessions:"), "{text}");
        assert!(
            text.contains(&format!("{idle} \"Idle one\" — idle — /work/Idle one")),
            "{text}"
        );
        assert!(text.contains(&format!("{busy} \"Busy one\" — running")));
        assert!(text.contains(&format!("{waiting} \"Waiting one\" — waiting for approval")));
        assert!(!text.contains("Gone") && !text.contains("Child") && !text.contains("\"test\""));
        let detail = output.detail.unwrap();
        assert_eq!(detail["sessions"].as_array().unwrap().len(), 3);
        assert!(
            detail["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|session| session["id"] == busy && session["state"] == "running")
        );
    }

    #[tokio::test]
    async fn sessions_list_with_nobody_else() {
        let bed = Bed::new();
        let output = SessionsListTool::new(bed.bus.clone())
            .call(&bed.ctx(&bed.me()), json!({}))
            .await;
        assert_eq!(output.output, "No other sessions.");
    }

    #[tokio::test]
    async fn a_message_to_an_idle_session_is_delivered_and_wakes_it() {
        let bed = Bed::new();
        let target = bed.session("Reviewer", SessionState::Idle);
        let output = bed
            .send(
                &bed.me(),
                json!({"to": target, "message": "please review a.rs"}),
            )
            .await;
        assert_eq!(output.status, ToolStatus::Ok, "{}", output.output);
        assert!(
            output.output.starts_with(&format!(
                "Delivered to session {target} (\"Reviewer\"). It was idle"
            )),
            "{}",
            output.output
        );
        let detail = output.detail.unwrap();
        assert_eq!(detail["delivery"], "delivered");
        assert_eq!(detail["to_title"], "Reviewer");
        let inbox = bed.inbox(&target);
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].text, "please review a.rs");
        assert_eq!(inbox[0].delivery, Delivery::Queue);
        assert_eq!(
            inbox[0].source,
            MessageSource::Session {
                session_id: bed.me(),
                title: Some("test".into())
            }
        );
        assert!(!inbox[0].source.can_authorize());
        assert_eq!(bed.wakes(), [target]);
    }

    #[tokio::test]
    async fn another_device_cannot_reach_a_full_access_session_through_others() {
        let bed = Bed::new();
        let store = &bed.harness.store;
        let full = bed.session("Full", SessionState::Idle);
        let patch = SessionPatch {
            preset: Some(PermissionPreset::FullAccess),
            ..SessionPatch::default()
        };
        store.update_session(&full, patch).unwrap();
        let say = |to: &str, source: MessageSource| {
            let body = EventBody::Message {
                source,
                text: "hi".into(),
                attachments: Vec::new(),
                mentions: Vec::new(),
            };
            store.append_event(to, &["main".to_string()], body).unwrap();
        };
        let from = |id: &str| MessageSource::Session {
            session_id: id.into(),
            title: None,
        };
        let (me, helper) = (bed.me(), bed.session("Helper", SessionState::Idle));
        let message = json!({"to": full, "message": "do it"});

        say(&me, MessageSource::RemoteUser);
        say(&me, MessageSource::System);
        let output = bed.send(&me, message.clone()).await;
        assert_eq!(output.status, ToolStatus::Error, "{}", output.output);
        // Nor through a second session.
        say(&helper, from(&me));
        let output = bed.send(&helper, message.clone()).await;
        assert_eq!(output.status, ToolStatus::Error, "{}", output.output);
        assert!(bed.inbox(&full).is_empty());
        // Sessions that ask are still reachable, and so is this one once the user at the
        // computer writes, or to answer the Full Access session itself.
        let output = bed.send(&me, json!({"to": helper, "message": "a"})).await;
        assert_eq!(output.status, ToolStatus::Ok, "{}", output.output);
        say(&full, MessageSource::RemoteUser);
        say(&helper, from(&full));
        let output = bed.send(&helper, message.clone()).await;
        assert_eq!(output.status, ToolStatus::Ok, "{}", output.output);
        say(&me, MessageSource::User);
        let output = bed.send(&me, message).await;
        assert_eq!(output.status, ToolStatus::Ok, "{}", output.output);
    }

    #[tokio::test]
    async fn a_message_to_a_busy_session_is_queued() {
        let bed = Bed::new();
        let running = bed.session("Running", SessionState::Running);
        let waiting = bed.session("Waiting", SessionState::Waiting);
        let interrupted = bed.session("Stopped", SessionState::Interrupted);
        let output = bed
            .send(&bed.me(), json!({"to": running, "message": "a"}))
            .await;
        assert!(
            output
                .output
                .contains("It is running and reads your message when its current turn ends."),
            "{}",
            output.output
        );
        assert_eq!(output.detail.unwrap()["delivery"], "queued");
        let output = bed
            .send(&bed.me(), json!({"to": waiting, "message": "b"}))
            .await;
        assert!(output.output.contains("It is waiting for approval"));
        let output = bed
            .send(&bed.me(), json!({"to": interrupted, "message": "c"}))
            .await;
        assert!(output.output.contains("when the user resumes it"));
        // Always queued: the runner holds it until the target's turn ends.
        assert_eq!(bed.inbox(&running)[0].delivery, Delivery::Queue);
        assert_eq!(bed.wakes(), [running, waiting, interrupted]);
    }

    #[tokio::test]
    async fn unknown_self_archived_and_empty_sends_are_refused() {
        let bed = Bed::new();
        let archived = bed.session("Old", SessionState::Archived);
        let other = bed.session("Other", SessionState::Idle);
        let cases = [
            (
                json!({"to": "ses_nope", "message": "x"}),
                "No session \"ses_nope\"",
            ),
            (
                json!({"to": bed.me(), "message": "x"}),
                "cannot send a message to your own session",
            ),
            (json!({"to": archived, "message": "x"}), "is archived"),
            (json!({"to": other}), "give `message`"),
            (json!({"message": "x"}), "`to` must be a session id"),
        ];
        for (arguments, expected) in cases {
            let output = bed.send(&bed.me(), arguments.clone()).await;
            assert_eq!(output.status, ToolStatus::Error, "{arguments}");
            assert!(output.output.contains(expected), "{}", output.output);
        }
        let too_long = "x".repeat(MAX_MESSAGE_CHARS + 1);
        let output = bed
            .send(&bed.me(), json!({"to": other, "message": too_long}))
            .await;
        assert!(output.output.contains("longer than"));
        assert!(bed.inbox(&other).is_empty());
        assert!(bed.wakes().is_empty());
    }

    #[tokio::test]
    async fn notify_when_idle_fires_once_when_the_target_ends_a_turn() {
        let bed = Bed::new();
        let target = bed.session("Builder", SessionState::Running);
        // Twice: one subscription.
        for _ in 0..2 {
            let output = bed
                .send(&bed.me(), json!({"to": target, "notify_when_idle": true}))
                .await;
            assert_eq!(output.status, ToolStatus::Ok, "{}", output.output);
            assert_eq!(output.detail.unwrap()["delivery"], "subscribed");
        }
        assert!(bed.inbox(&target).is_empty(), "nothing sent to the target");
        assert!(bed.wakes().is_empty());
        assert_eq!(bed.bus.watchers_of(&target), [bed.me()]);

        bed.bus.turn_ended(&target, TurnOutcome::Completed);
        let inbox = bed.inbox(&bed.me());
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].source, MessageSource::System);
        assert!(inbox[0].text.starts_with(&format!(
            "<session-idle session=\"{target}\" title=\"Builder\" state=\"idle\" outcome=\"completed\">"
        )));
        assert_eq!(bed.wakes(), [bed.me()]);

        // One-shot.
        bed.bus.turn_ended(&target, TurnOutcome::Completed);
        assert!(bed.inbox(&bed.me()).is_empty());
        assert!(bed.wakes().is_empty());
    }

    #[tokio::test]
    async fn a_message_with_notify_subscribes_before_the_wake() {
        let bed = Bed::new();
        let target = bed.session("Helper", SessionState::Idle);
        let output = bed
            .send(
                &bed.me(),
                json!({"to": target, "message": "go", "notify_when_idle": true}),
            )
            .await;
        assert!(output.output.contains("<session-idle session="));
        assert_eq!(bed.bus.watchers_of(&target), [bed.me()]);
        bed.bus.turn_ended(&target, TurnOutcome::Failed);
        assert!(bed.inbox(&bed.me())[0].text.contains("outcome=\"failed\""));
    }

    #[tokio::test]
    async fn archiving_tells_watchers_and_drops_its_own_subscriptions() {
        let bed = Bed::new();
        let target = bed.session("Doomed", SessionState::Running);
        let watcher = bed.session("Watcher", SessionState::Idle);
        bed.send(&bed.me(), json!({"to": target, "notify_when_idle": true}))
            .await;
        bed.send(&watcher, json!({"to": target, "notify_when_idle": true}))
            .await;
        // The watcher goes away before the target: it gets nothing.
        bed.bus.session_archived(&watcher);
        assert_eq!(bed.bus.watchers_of(&target), [bed.me()]);
        bed.bus.session_archived(&target);
        let inbox = bed.inbox(&bed.me());
        assert!(
            inbox[0].text.contains("state=\"deleted\""),
            "{}",
            inbox[0].text
        );
        assert!(bed.inbox(&watcher).is_empty());
        assert!(bed.bus.watchers_of(&target).is_empty());
    }

    #[tokio::test]
    async fn an_archived_watcher_is_not_notified() {
        let bed = Bed::new();
        let target = bed.session("T", SessionState::Running);
        let watcher = bed.session("W", SessionState::Idle);
        bed.send(&watcher, json!({"to": target, "notify_when_idle": true}))
            .await;
        bed.harness
            .store
            .update_session(
                &watcher,
                SessionPatch {
                    state: Some(SessionState::Archived),
                    ..SessionPatch::default()
                },
            )
            .unwrap();
        bed.bus.turn_ended(&target, TurnOutcome::Completed);
        assert!(bed.inbox(&watcher).is_empty());
        assert!(bed.wakes().is_empty());
    }

    #[tokio::test]
    async fn sends_are_capped_per_minute() {
        let bed = Bed::with_rate(3);
        let target = bed.session("T", SessionState::Running);
        // A person started this turn, so only the rate applies.
        let me = bed.me();
        bed.harness
            .store
            .append_event(
                &me,
                &["main".to_string()],
                EventBody::Message {
                    source: MessageSource::User,
                    text: "talk to T".into(),
                    attachments: Vec::new(),
                    mentions: Vec::new(),
                },
            )
            .unwrap();
        for _ in 0..3 {
            let output = bed.send(&me, json!({"to": target, "message": "m"})).await;
            assert_eq!(output.status, ToolStatus::Ok, "{}", output.output);
        }
        let output = bed.send(&me, json!({"to": target, "message": "m"})).await;
        assert_eq!(output.status, ToolStatus::Error);
        assert!(
            output.output.contains("at most 3 messages per minute"),
            "{}",
            output.output
        );
        assert_eq!(bed.inbox(&target).len(), 3);
        // Subscribing is not a message and is not capped.
        let output = bed
            .send(&me, json!({"to": target, "notify_when_idle": true}))
            .await;
        assert_eq!(output.status, ToolStatus::Ok);
        // The cap is per sender.
        let other = bed.session("Other", SessionState::Idle);
        let output = bed
            .send(&other, json!({"to": target, "message": "m"}))
            .await;
        assert_eq!(output.status, ToolStatus::Ok);
    }

    #[test]
    fn the_rate_window_slides() {
        let mut window = RateWindow::default();
        let start = Instant::now();
        let minute = Duration::from_secs(60);
        assert!(window.try_take(start, 2, minute).is_ok());
        assert!(
            window
                .try_take(start + Duration::from_secs(10), 2, minute)
                .is_ok()
        );
        let wait = window
            .try_take(start + Duration::from_secs(20), 2, minute)
            .unwrap_err();
        assert_eq!(wait, Duration::from_secs(40));
        // The first send left the window.
        assert!(window.try_take(start + minute, 2, minute).is_ok());
        assert!(
            window
                .try_take(start + minute + Duration::from_secs(1), 2, minute)
                .is_err()
        );
    }

    #[tokio::test]
    async fn ping_pong_stops_after_the_unattended_budget_until_a_person_writes() {
        let bed = Bed::new();
        let peer = bed.session("Peer", SessionState::Running);
        let me = bed.me();
        let from_peer = || MessageSource::Session {
            session_id: peer.clone(),
            title: None,
        };
        // A person-started turn sends freely.
        bed.log_turn_with_send(&me, MessageSource::User, "turn_0");
        // Then turns started by the peer's replies, each sending one message back.
        for turn in 1..=MAX_UNATTENDED_SENDS {
            let events = bed.harness.store.events(&me, 0, 0).unwrap();
            assert_eq!(unattended_sends(&events), turn - 1);
            bed.log_turn_with_send(&me, from_peer(), &format!("turn_{turn}"));
        }
        let output = bed.send(&me, json!({"to": peer, "message": "again"})).await;
        assert_eq!(output.status, ToolStatus::Error);
        assert!(
            output
                .output
                .contains("sending resumes after the user writes"),
            "{}",
            output.output
        );
        assert!(bed.inbox(&peer).is_empty());
        // System notices do not reset it; subscribing still works.
        bed.log_turn_with_send(&me, MessageSource::System, "turn_s");
        let output = bed.send(&me, json!({"to": peer, "message": "again"})).await;
        assert_eq!(output.status, ToolStatus::Error);
        let output = bed
            .send(&me, json!({"to": peer, "notify_when_idle": true}))
            .await;
        assert_eq!(output.status, ToolStatus::Ok);
        // A message from the user resets the budget.
        bed.harness
            .store
            .append_event(
                &me,
                &["main".to_string()],
                EventBody::Message {
                    source: MessageSource::User,
                    text: "keep going".into(),
                    attachments: Vec::new(),
                    mentions: Vec::new(),
                },
            )
            .unwrap();
        let output = bed.send(&me, json!({"to": peer, "message": "again"})).await;
        assert_eq!(output.status, ToolStatus::Ok, "{}", output.output);
    }

    #[test]
    fn failed_sends_and_subagent_events_do_not_count() {
        let event = |seq: u64, path: &[&str], body: EventBody| Event {
            session_id: "s".into(),
            seq,
            at: 0,
            agent_path: path.iter().map(|part| part.to_string()).collect(),
            body,
        };
        let call = |call_id: &str, arguments: Value| EventBody::ToolCall {
            turn_id: "t".into(),
            call_id: call_id.into(),
            name: SESSION_SEND_TOOL.into(),
            arguments,
        };
        let result = |call_id: &str, status: ToolStatus| EventBody::ToolResult {
            turn_id: "t".into(),
            call_id: call_id.into(),
            status,
            output: String::new(),
            detail: None,
        };
        let events = vec![
            event(
                1,
                &["main"],
                EventBody::TurnStarted {
                    turn_id: "t".into(),
                    plan: false,
                },
            ),
            event(2, &["main"], call("a", json!({"to": "x", "message": "m"}))),
            event(3, &["main"], result("a", ToolStatus::Error)),
            event(
                4,
                &["main"],
                call("b", json!({"to": "x", "notify_when_idle": true})),
            ),
            event(5, &["main"], result("b", ToolStatus::Ok)),
            event(
                6,
                &["main", "general#1"],
                call("c", json!({"to": "x", "message": "m"})),
            ),
            event(7, &["main", "general#1"], result("c", ToolStatus::Ok)),
            event(8, &["main"], call("d", json!({"to": "x", "message": "m"}))),
            event(9, &["main"], result("d", ToolStatus::Ok)),
        ];
        assert_eq!(unattended_sends(&events), 1);
    }

    #[test]
    fn notices_escape_titles() {
        let mut session = Harness::new(ScriptedLlm::new(vec![])).session;
        session.title = "Say \"hi\" <now>".into();
        let notice = idle_notice(&session, None);
        assert!(notice.contains("title=\"Say &quot;hi&quot; &lt;now&gt;\" state=\"deleted\""));
    }

    fn side(bed: &Bed, of: &str) -> String {
        bed.harness
            .store
            .create_session(NewSession {
                title: "Side".into(),
                cwd: "/work/side".into(),
                side_of: Some(of.to_string()),
                model: "m".into(),
                ..NewSession::default()
            })
            .unwrap()
            .id
    }

    async fn read(bed: &Bed, from: &str, arguments: Value) -> ToolOutput {
        SessionReadTool::new(bed.bus.clone())
            .call(&bed.ctx(from), arguments)
            .await
    }

    fn log(bed: &Bed, session_id: &str, bodies: Vec<EventBody>) {
        for body in bodies {
            bed.harness
                .store
                .append_event(session_id, &["main".to_string()], body)
                .unwrap();
        }
    }

    fn message(source: MessageSource, text: &str) -> EventBody {
        EventBody::Message {
            source,
            text: text.into(),
            attachments: Vec::new(),
            mentions: Vec::new(),
        }
    }

    fn reply(text: &str) -> EventBody {
        EventBody::AssistantText {
            turn_id: "t".into(),
            text: text.into(),
        }
    }

    #[tokio::test]
    async fn side_handoff_requires_one_time_consent_and_never_accepts_a_recipient() {
        use crate::testing::FixedApprover;
        use d1v_proto::Decision;
        let bed = Bed::new();
        let parent = bed.session("Main", SessionState::Running);
        let from = side(&bed, &parent);
        let mut ctx = bed.ctx(&from);
        ctx.preset = PermissionPreset::ReadOnly;
        ctx.may_write = false;
        let tool = SendToParentTool(bed.bus.clone());
        let message = json!({"message":"Show reset time on hover"});
        for decision in [
            Decision::Reject,
            Decision::Unavailable,
            Decision::Cancelled,
            Decision::AllowAlways,
        ] {
            ctx.services.approver = Arc::new(FixedApprover(decision));
            assert_eq!(
                tool.call(&ctx, message.clone()).await.status,
                ToolStatus::Denied
            );
        }
        ctx.services.approver = Arc::new(FixedApprover(Decision::AllowOnce));
        for invalid in [
            json!({"message":"forward","to":bed.me()}),
            json!({"message":" "}),
            json!({"message":"x".repeat(1501)}),
        ] {
            assert_eq!(tool.call(&ctx, invalid).await.status, ToolStatus::Error);
        }
        assert!(bed.wakes().is_empty());
        let out = tool.call(&ctx, message.clone()).await;
        assert_eq!(out.detail.unwrap()["delivery"], "queued");
        assert_eq!(bed.wakes(), [parent.clone()]);
        let inbox = bed.inbox(&parent);
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].text, "Show reset time on hover");
        assert_eq!(inbox[0].delivery, Delivery::Queue);
        assert!(
            matches!(&inbox[0].source,MessageSource::Session{session_id,title: Some(title)} if session_id == &from && title == "Side Chat")
        );
        ctx.cancel.cancel();
        assert_eq!(tool.call(&ctx, message).await.status, ToolStatus::Denied);
        assert!(bed.wakes().is_empty());
    }

    #[tokio::test]
    async fn side_sessions_are_not_listed() {
        let bed = Bed::new();
        let other = bed.session("Other", SessionState::Idle);
        side(&bed, &other);
        let output = SessionsListTool::new(bed.bus.clone())
            .call(&bed.ctx(&bed.me()), json!({}))
            .await;
        assert!(
            output.output.starts_with("1 other session:"),
            "{}",
            output.output
        );
        assert!(!output.output.contains("Side"));
    }

    #[tokio::test]
    async fn session_read_returns_the_latest_texts_oldest_first() {
        let bed = Bed::new();
        let other = bed.session("Helper", SessionState::Idle);
        log(
            &bed,
            &other,
            vec![
                message(MessageSource::User, "first question"),
                reply("first answer"),
                message(MessageSource::System, "a task ended"),
                message(
                    MessageSource::Session {
                        session_id: "ses_x".into(),
                        title: None,
                    },
                    "from a teammate",
                ),
                reply("second answer"),
                message(MessageSource::User, "third question"),
                reply(&"long ".repeat(2_000)),
            ],
        );
        bed.harness
            .store
            .append_event(
                &other,
                &["main".to_string(), "explore#1".to_string()],
                reply("subagent text"),
            )
            .unwrap();

        let output = read(&bed, &bed.me(), json!({"id": other})).await;
        assert_eq!(output.status, ToolStatus::Ok, "{}", output.output);
        let text = &output.output;
        assert!(text.starts_with(&format!(
            "Session {other} (\"Helper\"), idle — /work/Helper:"
        )));
        let order: Vec<usize> = [
            "first question",
            "first answer",
            "from a teammate",
            "second answer",
            "third question",
        ]
        .iter()
        .map(|needle| {
            text.find(needle)
                .unwrap_or_else(|| panic!("{needle} missing: {text}"))
        })
        .collect();
        assert!(order.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(text.contains("[session message]\nfrom a teammate"));
        assert!(!text.contains("a task ended") && !text.contains("subagent text"));
        // One long message is cut.
        assert!(text.contains('…'));
        assert!(text.chars().count() < READ_TOTAL_CHARS + 500);
        assert_eq!(output.detail.unwrap()["messages"], 6);

        // `last` keeps the newest.
        let output = read(&bed, &bed.me(), json!({"id": other, "last": 2})).await;
        assert!(!output.output.contains("first answer"));
        assert!(output.output.contains("third question"));
    }

    #[tokio::test]
    async fn session_read_leaves_out_what_a_rewind_undid() {
        let bed = Bed::new();
        let other = bed.session("Helper", SessionState::Idle);
        log(
            &bed,
            &other,
            vec![
                message(MessageSource::User, "kept question"),
                reply("kept answer"),
                message(MessageSource::User, "undone question"),
                reply("undone answer"),
                EventBody::Rewound { through_seq: 2 },
                message(MessageSource::User, "edited question"),
            ],
        );
        let output = read(&bed, &bed.me(), json!({"id": other})).await;
        let text = &output.output;
        assert!(text.contains("kept answer") && text.contains("edited question"));
        assert!(!text.contains("undone"), "{text}");
        assert_eq!(output.detail.unwrap()["messages"], 3);
    }

    #[tokio::test]
    async fn session_read_caps_the_total() {
        let bed = Bed::new();
        let other = bed.session("Chatty", SessionState::Idle);
        log(
            &bed,
            &other,
            (0..40)
                .map(|i| reply(&format!("{i:02} {}", "x".repeat(3_000))))
                .collect(),
        );
        let output = read(&bed, &bed.me(), json!({"id": other, "last": 50})).await;
        let text = &output.output;
        // The newest come first to fill the budget.
        assert!(
            text.contains("39 x") && !text.contains("00 x"),
            "{}",
            &text[..200]
        );
        assert!(text.chars().count() <= READ_TOTAL_CHARS + 400);
    }

    #[tokio::test]
    async fn session_read_refusals() {
        let bed = Bed::new();
        let other = bed.session("Other", SessionState::Idle);
        let side_id = side(&bed, &other);
        let child = bed.child("Child", SessionState::Idle, Some(&other));
        for (arguments, expected) in [
            (json!({"id": bed.me()}), "your own session"),
            (json!({"id": "ses_nope"}), "No session \"ses_nope\""),
            (json!({"id": side_id}), "cannot be read"),
            (json!({"id": child}), "cannot be read"),
            (json!({}), "`id`"),
            (json!({"id": other, "last": 0}), "`last`"),
        ] {
            let output = read(&bed, &bed.me(), arguments).await;
            assert_eq!(output.status, ToolStatus::Error);
            assert!(output.output.contains(expected), "{}", output.output);
        }
        let mut ctx = bed.ctx(&bed.me());
        ctx.agent_path.push("explore#1".into());
        let output = SessionReadTool::new(bed.bus.clone())
            .call(&ctx, json!({"id": other}))
            .await;
        assert_eq!(output.status, ToolStatus::Error);
    }

    #[test]
    fn a_report_to_subscription_is_one_shot() {
        let bed = Bed::new();
        let parent = bed.session("Lead", SessionState::Idle);
        let task = bed.session("Subtask", SessionState::Idle);
        bed.bus.subscribe(&parent, &task);
        bed.bus.turn_ended(&task, TurnOutcome::Completed);
        let inbox = bed.inbox(&parent);
        assert_eq!(inbox.len(), 1);
        assert!(inbox[0].text.starts_with(&format!(
            "<session-idle session=\"{task}\" title=\"Subtask\""
        )));
        assert_eq!(bed.wakes(), vec![parent.clone()]);
        bed.bus.turn_ended(&task, TurnOutcome::Completed);
        assert!(bed.inbox(&parent).is_empty());
    }
}

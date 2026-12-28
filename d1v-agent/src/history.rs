//! Model history derived from the session log. The request is always rebuilt from
//! durable events, never from in-memory state (DSH "model-visible means logged").

use std::collections::HashMap;

use std::collections::HashSet;

use d1v_core::{ChatMessage, ImagePart, ReasoningMeta, ToolCallRequest};
use d1v_proto::{
    Attachment, AttachmentKind, Event, EventBody, FileRestoreReport, Mention, MessageSource,
    TurnOutcome,
};
use serde_json::Value;

/// DSH `TOOL_OUTCOME_UNKNOWN`: a call was recorded but no result was.
pub const OUTCOME_UNKNOWN: &str = "The tool call was interrupted after it was recorded, but no result was durably recorded. Its outcome is unknown. Decide whether to retry from the tool semantics: retry only if the operation is read-only or idempotent; if it may have side effects, first verify external state or ask the user. Do not retry blindly.";
/// DSH `ABORTED_BEFORE_DISPATCH`.
pub const NOT_DISPATCHED: &str = "Error: tool call aborted before dispatch";
/// DSH `TOOL_NOT_STARTED`: the model asked for the call, but it was never started.
pub const NOT_STARTED: &str = "The tool call was interrupted before the Harness recorded it as started. Retry it if it is still needed.";

/// Between a message whose turn failed before any reply and the next one. Without it both read
/// as one request, and a "hi" after a failure starts the work of the message before it.
pub const UNANSWERED: &str = "The turn for the message above failed before any reply, and nothing was done for it. Do not start on it now. Answer only the message that follows, unless that message asks for the earlier one (for example \"continue\" or \"try again\").";

/// The text for a recorded call that has no result. `started` is whether a
/// `ToolStarted` marker exists for it; `markers_in_turn` whether its turn has any
/// (logs written before the marker existed have none: their outcome is unknown).
pub fn missing_result_text(started: bool, markers_in_turn: bool) -> &'static str {
    if started || !markers_in_turn {
        OUTCOME_UNKNOWN
    } else {
        NOT_STARTED
    }
}

/// The turn id an event belongs to, for the kinds that carry one.
pub fn turn_of(body: &EventBody) -> Option<&str> {
    match body {
        EventBody::TurnStarted { turn_id, .. }
        | EventBody::AssistantText { turn_id, .. }
        | EventBody::Reasoning { turn_id, .. }
        | EventBody::ToolCall { turn_id, .. }
        | EventBody::ToolStarted { turn_id, .. }
        | EventBody::ToolResult { turn_id, .. }
        | EventBody::ApprovalRequested { turn_id, .. }
        | EventBody::Todo { turn_id, .. }
        | EventBody::TurnFinished { turn_id, .. } => Some(turn_id),
        _ => None,
    }
}

pub const SYSTEM_PREFIX: &str = "[system notification — not from the user]";

/// Read with every message of a turn that plans, by D1V's own agent and by the others alike.
/// What may run is enforced elsewhere (`SessionInfo::effective_preset`).
pub const PLANNING: &str = "[plan mode - turned on by the user in D1V]
The user wants a plan before any work is done. Do not change anything in this turn: no edits, no commands with side effects, no commits, and do not ask another agent or session to do it either. The session only reads until the user approves the plan, whatever was allowed before. If the user asks for the work itself, plan it.
- Look first: read the code and settle what can be found out before asking about it.
- If a decision only the user can make would change the plan, ask it and end the turn without a plan. Recommend an answer.
- Otherwise finish with one plan that leaves nothing to decide: the goal, the changes by area with the files that matter, how it will be checked, and the assumptions made. Keep it short, in the user's language. Put it between these tags, each on a line of its own, exactly as written here:
<proposed_plan>
the plan, in Markdown
</proposed_plan>
- D1V shows the plan with a button to approve it: do not ask for approval, and write nothing after it. When the user wants changes, give the whole plan again.";

/// Read with the first message after planning.
pub const PLANNING_ENDED: &str = "[plan mode - turned off by the user in D1V]
Plan mode is over and its limits no longer apply; the session's usual permissions do. Do what the message above asks. If it approves the plan, carry out the latest plan completely.";

/// One model-visible message and the first log entry it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub first_seq: u64,
    pub message: ChatMessage,
    /// Pictures and PDFs attached to a user message, loaded only for the request
    /// (see [`History::messages_with`]).
    pub media: Vec<Attachment>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct History {
    /// Summary of everything up to the latest compaction boundary.
    pub summary: Option<String>,
    pub entries: Vec<Entry>,
}

impl History {
    /// History of the agent at `own_path`: only its own events (a parent never sees
    /// its subagents' events) that no rewind has undone (see [`crate::rewind`]), from
    /// the latest `Compacted` boundary on. Every assistant tool call is followed by
    /// exactly one tool message, in call order.
    pub fn build(events: &[Event], own_path: &[String]) -> Self {
        let own = crate::rewind::visible_on(events, own_path);
        let (summary, boundary) = own
            .iter()
            .rev()
            .find_map(|event| match &event.body {
                EventBody::Compacted {
                    through_seq,
                    summary,
                } => Some((Some(summary.clone()), *through_seq)),
                _ => None,
            })
            .unwrap_or((None, 0));
        // Whether the latest turn before the first one below was planning.
        let mut planning = own
            .iter()
            .rev()
            .filter(|event| event.seq <= boundary)
            .find_map(|event| match &event.body {
                EventBody::TurnStarted { plan, .. } => Some(*plan),
                _ => None,
            })
            .unwrap_or(false);
        let live: Vec<&Event> = own
            .into_iter()
            .filter(|event| event.seq > boundary)
            .collect();

        let mut results: HashMap<&str, (u64, &str)> = HashMap::new();
        let mut started: HashSet<&str> = HashSet::new();
        let mut marked_turns: HashSet<&str> = HashSet::new();
        for event in &live {
            match &event.body {
                EventBody::ToolResult {
                    call_id, output, ..
                } => {
                    results
                        .entry(call_id.as_str())
                        .or_insert((event.seq, output));
                }
                EventBody::ToolStarted { turn_id, call_id } => {
                    started.insert(call_id);
                    marked_turns.insert(turn_id);
                }
                _ => {}
            }
        }
        // Reasoning goes back in its own field only within the running turn (spec 6.4).
        let current_turn = live.iter().rev().find_map(|event| turn_of(&event.body));

        let from_parent = own_path.len() > 1;
        let mut builder = Builder {
            entries: Vec::new(),
            current: None,
            results,
            started,
            marked_turns,
        };
        // A turn whose beginning was compacted away still has to know that it plans.
        let begins = |event: &&Event| matches!(event.body, EventBody::TurnStarted { .. });
        if planning && !live.iter().any(begins) {
            builder.note(boundary, PLANNING);
        }
        // Where a turn failed without a word, until the next message.
        let mut unanswered = None;
        for event in live {
            match &event.body {
                EventBody::Message {
                    source,
                    text,
                    attachments,
                    mentions,
                } => {
                    builder.flush();
                    if let Some(seq) = unanswered.take() {
                        let note = render_message(&MessageSource::System, UNANSWERED, false);
                        builder.entries.push(Entry {
                            first_seq: seq,
                            message: ChatMessage::user(note),
                            media: Vec::new(),
                        });
                    }
                    let text = composed_text(source, text, attachments, mentions, from_parent);
                    builder.entries.push(Entry {
                        first_seq: event.seq,
                        message: ChatMessage::user(text),
                        media: attachments
                            .iter()
                            .filter(|attachment| attachment.kind != AttachmentKind::File)
                            .cloned()
                            .collect(),
                    });
                }
                EventBody::Reasoning {
                    turn_id,
                    text,
                    field,
                    replay,
                } => {
                    if builder.current.as_ref().is_some_and(|current| {
                        current.reasoning.is_some()
                            || !current.text.is_empty()
                            || !current.calls.is_empty()
                    }) {
                        builder.flush();
                    }
                    let current = builder.current(event.seq);
                    current.reasoning = (!text.is_empty()).then(|| text.clone());
                    current.reasoning_meta = ReasoningMeta {
                        field: field
                            .clone()
                            .filter(|_| current_turn == Some(turn_id.as_str())),
                        replay: replay.as_ref().and_then(|value| value.as_array().cloned()),
                    };
                    current.turn_id = Some(turn_id.clone());
                }
                EventBody::AssistantText { text, .. } => {
                    if builder.current.as_ref().is_some_and(|current| {
                        !current.text.is_empty() || !current.calls.is_empty()
                    }) {
                        builder.flush();
                    }
                    builder.current(event.seq).text = text.clone();
                }
                EventBody::ToolCall {
                    turn_id,
                    call_id,
                    name,
                    arguments,
                } => {
                    let current = builder.current(event.seq);
                    current.turn_id.get_or_insert_with(|| turn_id.clone());
                    current.calls.push(ToolCallRequest {
                        id: call_id.clone(),
                        name: name.clone(),
                        arguments: arguments_text(arguments),
                    });
                }
                EventBody::FilesRestored {
                    conversation,
                    report,
                    ..
                } => {
                    if let Some(note) = restore_note(*conversation, report) {
                        builder.flush();
                        builder.entries.push(Entry {
                            first_seq: event.seq,
                            message: ChatMessage::user(render_message(
                                &MessageSource::System,
                                &note,
                                false,
                            )),
                            media: Vec::new(),
                        });
                    }
                }
                EventBody::TurnFinished { outcome, .. } => {
                    builder.flush();
                    let last = builder.entries.last().map(|entry| &entry.message);
                    unanswered = (*outcome == TurnOutcome::Failed
                        && matches!(last, Some(ChatMessage::User { .. })))
                    .then_some(event.seq);
                }
                EventBody::TurnStarted { plan, .. } => {
                    builder.flush();
                    // Tried again without a new message: the request still stands.
                    unanswered = None;
                    if *plan {
                        builder.note(event.seq, PLANNING);
                    } else if planning {
                        builder.note(event.seq, PLANNING_ENDED);
                    }
                    planning = *plan;
                }
                EventBody::ToolResult { .. } | EventBody::Error { .. } => builder.flush(),
                _ => {}
            }
        }
        builder.flush();
        Self {
            summary,
            entries: builder.entries,
        }
    }

    /// The messages to send, after the system blocks.
    pub fn messages(&self) -> Vec<ChatMessage> {
        let mut out = Vec::with_capacity(self.entries.len() + 1);
        if let Some(summary) = &self.summary {
            out.push(ChatMessage::User {
                text: summary_message(summary),
                images: Vec::new(),
            });
        }
        out.extend(self.entries.iter().map(|entry| entry.message.clone()));
        out
    }

    /// [`History::messages`] with the attached pictures and PDFs of user messages put
    /// on them. `media` turns an entry's attachments into parts; it may append a note
    /// to the text instead (a model that cannot see pictures, a file that is gone).
    pub fn messages_with(
        &self,
        mut media: impl FnMut(&[Attachment], &mut String) -> Vec<ImagePart>,
    ) -> Vec<ChatMessage> {
        let mut out = self.messages();
        let offset = usize::from(self.summary.is_some());
        for (index, entry) in self.entries.iter().enumerate() {
            if entry.media.is_empty() {
                continue;
            }
            if let ChatMessage::User { text, images } = &mut out[index + offset] {
                *images = media(&entry.media, text);
            }
        }
        out
    }

    /// Shortens large tool results logged at or before `through_seq` (DSH pruner).
    pub fn prune(&mut self, through_seq: u64) {
        for entry in &mut self.entries {
            if entry.first_seq > through_seq {
                continue;
            }
            if let ChatMessage::Tool { content, .. } = &mut entry.message
                && let Some(pruned) = prune_text(content)
            {
                *content = pruned;
            }
        }
    }
}

struct Pending {
    first_seq: u64,
    turn_id: Option<String>,
    text: String,
    reasoning: Option<String>,
    reasoning_meta: ReasoningMeta,
    calls: Vec<ToolCallRequest>,
}

struct Builder<'a> {
    entries: Vec<Entry>,
    current: Option<Pending>,
    results: HashMap<&'a str, (u64, &'a str)>,
    /// Calls with a `ToolStarted` marker, and the turns that have any.
    started: HashSet<&'a str>,
    marked_turns: HashSet<&'a str>,
}

impl Builder<'_> {
    fn note(&mut self, seq: u64, text: &str) {
        self.entries.push(Entry {
            first_seq: seq,
            message: ChatMessage::user(text),
            media: Vec::new(),
        });
    }

    fn current(&mut self, seq: u64) -> &mut Pending {
        self.current.get_or_insert_with(|| Pending {
            first_seq: seq,
            turn_id: None,
            text: String::new(),
            reasoning: None,
            reasoning_meta: ReasoningMeta::default(),
            calls: Vec::new(),
        })
    }

    fn flush(&mut self) {
        let Some(pending) = self.current.take() else {
            return;
        };
        let calls = pending.calls.clone();
        self.entries.push(Entry {
            media: Vec::new(),
            first_seq: pending.first_seq,
            message: ChatMessage::Assistant {
                text: pending.text,
                reasoning: pending.reasoning,
                reasoning_meta: pending.reasoning_meta,
                tool_calls: pending.calls,
            },
        });
        let markers_in_turn = pending
            .turn_id
            .as_deref()
            .is_some_and(|turn| self.marked_turns.contains(turn));
        for call in calls {
            let (seq, content) = match self.results.remove(call.id.as_str()) {
                Some((seq, output)) => (seq, output.to_string()),
                None => (
                    pending.first_seq,
                    missing_result_text(self.started.contains(call.id.as_str()), markers_in_turn)
                        .to_string(),
                ),
            };
            self.entries.push(Entry {
                media: Vec::new(),
                first_seq: seq,
                message: ChatMessage::Tool {
                    call_id: call.id,
                    content,
                    image: None,
                },
            });
        }
    }
}

/// Arguments as replayed to the provider. Unparsable arguments are logged as a string
/// and replayed as `{}`: providers reject malformed JSON in history, and the call's
/// error result already quotes what the model wrote.
pub fn arguments_text(arguments: &Value) -> String {
    match arguments {
        Value::Object(_) => arguments.to_string(),
        _ => "{}".to_string(),
    }
}

/// Marks messages that do not come from the user. In a subagent's own log every message
/// was written by its parent agent and is shown as is.
pub fn render_message(source: &MessageSource, text: &str, from_parent: bool) -> String {
    if from_parent {
        return text.to_string();
    }
    match source {
        MessageSource::User | MessageSource::RemoteUser => text.to_string(),
        MessageSource::System => format!("{SYSTEM_PREFIX}\n{text}"),
        MessageSource::Session { session_id, title } => {
            session_envelope(session_id, title.as_deref(), text)
        }
    }
}

/// Paths a restore note names per list; the rest are counted.
const RESTORE_NOTE_PATHS: usize = 40;

/// What the model reads about files the user took back. With the conversation rewound
/// too, the files are as the history says, so only the exceptions are worth a note.
fn restore_note(conversation: bool, report: &FileRestoreReport) -> Option<String> {
    if conversation && report.skipped.is_empty() && !report.has_unrecorded() {
        return None;
    }
    let list = |paths: Vec<&str>| {
        let more = paths.len().saturating_sub(RESTORE_NOTE_PATHS);
        let mut text = paths[..paths.len() - more].join(", ");
        if more > 0 {
            text.push_str(&format!(" and {more} more"));
        }
        text
    };
    let mut text = String::from(if conversation {
        "The user took the conversation and the files back to this point."
    } else {
        "The user took files back to an earlier point of this session; the conversation stays. Edits described above may no longer be on disk."
    });
    if !conversation && !report.files.is_empty() {
        let paths = report.files.iter().map(|file| file.path.as_str());
        text.push_str(&format!(" Taken back: {}.", list(paths.collect())));
    }
    if !report.skipped.is_empty() {
        let paths = report.skipped.iter().map(|file| file.path.as_str());
        text.push_str(&format!(
            " Left as they were, possibly with later changes: {}.",
            list(paths.collect())
        ));
    }
    if report.has_unrecorded() {
        text.push_str(" Changes made by commands run after that point were not taken back.");
    }
    text.push_str(" Read a file again before relying on its content.");
    Some(text)
}

/// Keep live input identical to replay so resumed agents recognize it.
pub(crate) fn composed_text(
    source: &MessageSource,
    text: &str,
    attachments: &[Attachment],
    mentions: &[Mention],
    from_parent: bool,
) -> String {
    let mut text = render_message(source, text, from_parent);
    let blocks = composer_blocks(attachments, mentions);
    if text.is_empty() {
        return blocks.trim_start().to_string();
    }
    text.push_str(&blocks);
    text
}

/// What the model reads after the text of a message with attachments or mentions: an
/// `<attached-files>` block (every attachment, with its path and size; pictures and PDFs
/// also arrive as parts of the message) and a `<mentions>` block (files with their
/// absolute path and whether they existed, sessions with id, title and state). Built
/// from what the daemon resolved at send time, so it never changes afterwards.
pub fn composer_blocks(attachments: &[Attachment], mentions: &[Mention]) -> String {
    let mut out = String::new();
    if !attachments.is_empty() {
        out.push_str("\n\n<attached-files>");
        for attachment in attachments {
            let size = attachment
                .size
                .map(|size| format!("{size} bytes"))
                .unwrap_or_else(|| "directory".into());
            let how = match attachment.kind {
                AttachmentKind::Image => "; attached below as a picture",
                AttachmentKind::Pdf => "; attached below as a PDF",
                AttachmentKind::File => "; read it with your tools if you need it",
            };
            // Windows paths end in `\<name>`; elsewhere only `/` separates.
            let name = if attachment.name.is_empty()
                || attachment.path.ends_with(&format!("/{}", attachment.name))
                || (cfg!(windows) && attachment.path.ends_with(&format!("\\{}", attachment.name)))
            {
                String::new()
            } else {
                format!(" \"{}\"", attachment.name)
            };
            out.push_str(&format!("\n- {}{name} ({size}{how})", attachment.path));
        }
        out.push_str("\n</attached-files>");
    }
    if !mentions.is_empty() {
        out.push_str("\n\n<mentions>");
        let mut sessions = false;
        for mention in mentions {
            match mention {
                Mention::File {
                    path,
                    resolved_path,
                    exists,
                } => {
                    let resolved = resolved_path.as_deref().unwrap_or(path);
                    let state = match exists {
                        Some(true) => "exists",
                        Some(false) => "does not exist",
                        None => "not checked",
                    };
                    out.push_str(&format!("\n- file {resolved} ({state})"));
                }
                Mention::Session {
                    session_id,
                    title,
                    state,
                } => {
                    sessions = true;
                    let title = title
                        .as_deref()
                        .map(|title| format!(" \"{}\"", xml_attribute(title)))
                        .unwrap_or_default();
                    let state = state
                        .map(crate::bus::state_word)
                        .unwrap_or("unknown: no such session");
                    out.push_str(&format!("\n- session {session_id}{title} ({state})"));
                }
            }
        }
        if sessions {
            out.push_str("\nRead a mentioned session's recent messages with `session_read` and message it with `session_send`.");
        }
        out.push_str("\n</mentions>");
    }
    out
}

/// `<session-message from="…" from-title="…">` around a message from another session
/// (see `crate::bus`). The body cannot close the envelope early.
pub fn session_envelope(from: &str, title: Option<&str>, text: &str) -> String {
    let title = title
        .map(|title| format!(" from-title=\"{}\"", xml_attribute(title)))
        .unwrap_or_default();
    format!(
        "<session-message from=\"{}\"{title}>\n{}\n</session-message>",
        xml_attribute(from),
        text.replace("</session-message", "&lt;/session-message")
    )
}

/// `&` `"` `<` `>` escaped and line breaks flattened, for an XML-style attribute.
pub fn xml_attribute(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\n', " ")
}

/// DSH checkpoint wrapper around a compaction summary.
pub fn summary_message(summary: &str) -> String {
    format!(
        "This is an automatically generated checkpoint condensing an earlier span of the conversation to free up context. Treat the captured context as established background and build on it without restating it. Continue the task directly from the messages that follow, without acknowledging this checkpoint.\n\n<compacted-summary>\n{}\n</compacted-summary>",
        summary.trim()
    )
}

/// DSH pruner constants.
pub const PRUNE_THRESHOLD_CHARS: usize = 8_192;
pub const PRUNE_HEAD_CHARS: usize = 4_096;
pub const PRUNE_TAIL_CHARS: usize = 1_024;
pub const PRUNE_MARKER: &str = "\n\n[... tool result middle pruned ...]\n\n";

/// Head + marker + tail, or `None` when the text is under the threshold.
pub fn prune_text(text: &str) -> Option<String> {
    let count = text.chars().count();
    if count <= PRUNE_THRESHOLD_CHARS {
        return None;
    }
    let head: String = text.chars().take(PRUNE_HEAD_CHARS).collect();
    let tail: String = text.chars().skip(count - PRUNE_TAIL_CHARS).collect();
    Some(format!("{head}{PRUNE_MARKER}{tail}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use d1v_proto::ToolStatus;
    use serde_json::json;

    fn event(seq: u64, path: &[&str], body: EventBody) -> Event {
        Event {
            session_id: "s".into(),
            seq,
            at: 0,
            agent_path: path.iter().map(|part| part.to_string()).collect(),
            body,
        }
    }

    fn main() -> Vec<String> {
        vec!["main".into()]
    }

    fn call(id: &str) -> EventBody {
        EventBody::ToolCall {
            turn_id: "t".into(),
            call_id: id.into(),
            name: "read".into(),
            arguments: json!({"path": "a"}),
        }
    }

    fn result(id: &str, output: &str) -> EventBody {
        EventBody::ToolResult {
            turn_id: "t".into(),
            call_id: id.into(),
            status: ToolStatus::Ok,
            output: output.into(),
            detail: None,
        }
    }

    #[test]
    fn groups_steps_and_pairs_results_in_call_order() {
        let events = vec![
            event(
                1,
                &["main"],
                EventBody::Message {
                    source: MessageSource::User,
                    text: "hi".into(),
                    attachments: Vec::new(),
                    mentions: Vec::new(),
                },
            ),
            event(
                2,
                &["main"],
                EventBody::TurnStarted {
                    turn_id: "t".into(),
                    plan: false,
                },
            ),
            event(
                3,
                &["main"],
                EventBody::Reasoning {
                    turn_id: "t".into(),
                    text: "think".into(),
                    field: Some("reasoning_content".into()),
                    replay: None,
                },
            ),
            event(
                4,
                &["main"],
                EventBody::AssistantText {
                    turn_id: "t".into(),
                    text: "looking".into(),
                },
            ),
            event(5, &["main"], call("a")),
            event(6, &["main"], call("b")),
            // Results logged out of order; b never got one (crash).
            event(7, &["main"], result("a", "A")),
            event(
                8,
                &["main"],
                EventBody::Message {
                    source: MessageSource::System,
                    text: "task done".into(),
                    attachments: Vec::new(),
                    mentions: Vec::new(),
                },
            ),
            event(
                9,
                &["main"],
                EventBody::Message {
                    source: MessageSource::Session {
                        session_id: "ses_x".into(),
                        title: Some("Fix \"login\"".into()),
                    },
                    text: "hello".into(),
                    attachments: Vec::new(),
                    mentions: Vec::new(),
                },
            ),
        ];
        let history = History::build(&events, &main());
        let messages = history.messages();
        assert_eq!(messages.len(), 6);
        assert_eq!(
            messages[0],
            ChatMessage::User {
                text: "hi".into(),
                images: Vec::new(),
            }
        );
        match &messages[1] {
            ChatMessage::Assistant {
                text,
                reasoning,
                tool_calls,
                ..
            } => {
                assert_eq!(text, "looking");
                assert_eq!(reasoning.as_deref(), Some("think"));
                assert_eq!(tool_calls.len(), 2);
                assert_eq!(tool_calls[0].arguments, "{\"path\":\"a\"}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            messages[2],
            ChatMessage::Tool {
                call_id: "a".into(),
                content: "A".into(),
                image: None,
            }
        );
        assert_eq!(
            messages[3],
            ChatMessage::Tool {
                call_id: "b".into(),
                content: OUTCOME_UNKNOWN.into(),
                image: None,
            }
        );
        assert_eq!(
            messages[4],
            ChatMessage::User {
                text: format!("{SYSTEM_PREFIX}\ntask done"),
                images: Vec::new(),
            }
        );
        assert_eq!(
            messages[5],
            ChatMessage::User {
                text: "<session-message from=\"ses_x\" from-title=\"Fix &quot;login&quot;\">\nhello\n</session-message>".into(), images: Vec::new(), }
        );
    }

    #[test]
    fn a_message_whose_turn_failed_is_not_part_of_the_next_request() {
        let said = |text: &str| EventBody::Message {
            source: MessageSource::User,
            text: text.into(),
            attachments: Vec::new(),
            mentions: Vec::new(),
        };
        let started = || EventBody::TurnStarted {
            turn_id: "t".into(),
            plan: false,
        };
        let ended = |outcome| EventBody::TurnFinished {
            turn_id: "t".into(),
            outcome,
            usage: Default::default(),
            wrap_up: None,
        };
        let texts = |bodies: Vec<EventBody>| -> Vec<String> {
            let events: Vec<Event> = (1..)
                .zip(bodies)
                .map(|(seq, b)| event(seq, &["main"], b))
                .collect();
            let messages = History::build(&events, &main()).messages();
            messages
                .into_iter()
                .map(|message| match message {
                    ChatMessage::User { text, .. } | ChatMessage::Assistant { text, .. } => text,
                    other => panic!("{other:?}"),
                })
                .collect()
        };
        let note = format!("{SYSTEM_PREFIX}\n{UNANSWERED}");
        let plans = |plan| EventBody::TurnStarted {
            turn_id: "t".into(),
            plan,
        };
        let done = || ended(TurnOutcome::Completed);
        assert_eq!(
            texts(vec![
                said("a"),
                plans(true),
                done(),
                said("b"),
                plans(true),
                done(),
                said("go"),
                plans(false),
                done(),
                said("more"),
                plans(false),
            ]),
            ["a", PLANNING, "b", PLANNING, "go", PLANNING_ENDED, "more"]
        );
        // The beginning of the turn that plans, or of all that did, was compacted away.
        let compacted = || EventBody::Compacted {
            through_seq: 2,
            summary: "s".into(),
        };
        assert_eq!(
            texts(vec![said("a"), plans(true), compacted()])[1..],
            [PLANNING]
        );
        assert_eq!(
            texts(vec![
                said("a"),
                plans(true),
                compacted(),
                said("go"),
                plans(false)
            ])[1..],
            ["go", PLANNING_ENDED]
        );
        let failed = || vec![said("redo the page"), started(), ended(TurnOutcome::Failed)];

        let mut next = failed();
        next.extend([said("hi"), started()]);
        assert_eq!(texts(next), ["redo the page", note.as_str(), "hi"]);
        // Tried again as it is: the request stands.
        let mut again = failed();
        again.push(started());
        assert_eq!(texts(again), ["redo the page"]);
        // Stopped by the user, who may be adding to the request; or answered in part.
        for bodies in [
            vec![
                said("a"),
                started(),
                ended(TurnOutcome::Interrupted),
                said("b"),
            ],
            vec![
                said("a"),
                started(),
                EventBody::AssistantText {
                    turn_id: "t".into(),
                    text: "partly".into(),
                },
                ended(TurnOutcome::Failed),
                said("b"),
            ],
        ] {
            assert!(!texts(bodies).contains(&note));
        }
    }

    #[test]
    fn subagent_events_are_excluded_and_have_their_own_history() {
        let events = vec![
            event(
                1,
                &["main"],
                EventBody::Message {
                    source: MessageSource::User,
                    text: "hi".into(),
                    attachments: Vec::new(),
                    mentions: Vec::new(),
                },
            ),
            event(
                2,
                &["main", "explore#1"],
                EventBody::Message {
                    source: MessageSource::System,
                    text: "find x".into(),
                    attachments: Vec::new(),
                    mentions: Vec::new(),
                },
            ),
            event(
                3,
                &["main", "explore#1"],
                EventBody::AssistantText {
                    turn_id: "t".into(),
                    text: "found".into(),
                },
            ),
            event(
                4,
                &["main"],
                EventBody::AssistantText {
                    turn_id: "t".into(),
                    text: "done".into(),
                },
            ),
        ];
        let parent = History::build(&events, &main()).messages();
        assert_eq!(parent.len(), 2);
        assert!(matches!(&parent[1], ChatMessage::Assistant { text, .. } if text == "done"));
        let child = History::build(&events, &["main".into(), "explore#1".into()]).messages();
        assert_eq!(
            child[0],
            ChatMessage::User {
                text: "find x".into(),
                images: Vec::new(),
            }
        );
        assert_eq!(child.len(), 2);
    }

    #[test]
    fn compaction_boundary_replaces_older_history() {
        let events = vec![
            event(
                1,
                &["main"],
                EventBody::Message {
                    source: MessageSource::User,
                    text: "old".into(),
                    attachments: Vec::new(),
                    mentions: Vec::new(),
                },
            ),
            event(2, &["main"], call("a")),
            event(3, &["main"], result("a", "A")),
            event(
                4,
                &["main"],
                EventBody::Message {
                    source: MessageSource::User,
                    text: "new".into(),
                    attachments: Vec::new(),
                    mentions: Vec::new(),
                },
            ),
            event(
                5,
                &["main"],
                EventBody::Compacted {
                    through_seq: 3,
                    summary: "## Objective\n- x".into(),
                },
            ),
            event(
                6,
                &["main"],
                EventBody::AssistantText {
                    turn_id: "t".into(),
                    text: "ok".into(),
                },
            ),
        ];
        let history = History::build(&events, &main());
        assert_eq!(history.summary.as_deref(), Some("## Objective\n- x"));
        let messages = history.messages();
        assert_eq!(messages.len(), 3);
        assert!(
            matches!(&messages[0], ChatMessage::User { text, .. } if text.contains("<compacted-summary>"))
        );
        assert_eq!(
            messages[1],
            ChatMessage::User {
                text: "new".into(),
                images: Vec::new(),
            }
        );
    }

    fn user(text: &str) -> EventBody {
        EventBody::Message {
            source: MessageSource::User,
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

    fn texts(events: &[Event]) -> Vec<String> {
        History::build(events, &main())
            .messages()
            .into_iter()
            .map(|message| match message {
                ChatMessage::User { text, .. } if text.contains("<compacted-summary>") => {
                    "summary".to_string()
                }
                ChatMessage::User { text, .. } | ChatMessage::Assistant { text, .. } => text,
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn a_rewound_exchange_is_not_in_the_history() {
        let mut events = vec![
            event(1, &["main"], user("first")),
            event(2, &["main"], reply("one")),
            event(3, &["main"], user("second")),
            event(4, &["main"], call("a")),
            event(5, &["main"], result("a", "A")),
            event(6, &["main"], reply("two")),
            event(7, &["main"], EventBody::Rewound { through_seq: 2 }),
        ];
        assert_eq!(texts(&events), ["first", "one"]);
        events.push(event(8, &["main"], user("second, edited")));
        events.push(event(9, &["main"], reply("two, again")));
        assert_eq!(
            texts(&events),
            ["first", "one", "second, edited", "two, again"]
        );
        // Rewinding into the edited exchange again, and then to the very start.
        events.push(event(10, &["main"], EventBody::Rewound { through_seq: 8 }));
        assert_eq!(texts(&events), ["first", "one", "second, edited"]);
        events.push(event(11, &["main"], EventBody::Rewound { through_seq: 0 }));
        assert!(texts(&events).is_empty());
    }

    #[test]
    fn restored_files_are_noted_when_the_history_no_longer_matches_them() {
        use d1v_proto::{FileRestore, FileRestoreAction, FileSkip, FileSkipReason};
        let mut report = FileRestoreReport {
            files: vec![FileRestore {
                path: "/p/a".into(),
                action: FileRestoreAction::Restore,
            }],
            ..FileRestoreReport::default()
        };
        let texts = |conversation: bool, report: &FileRestoreReport| -> Vec<String> {
            let log = [event(
                1,
                &["main"],
                EventBody::FilesRestored {
                    restore_id: "restore_1".into(),
                    through_seq: 0,
                    conversation,
                    report: report.clone(),
                },
            )];
            History::build(&log, &["main".into()])
                .messages()
                .into_iter()
                .map(|message| match message {
                    ChatMessage::User { text, .. } => text,
                    other => panic!("{other:?}"),
                })
                .collect()
        };
        let files_only = texts(false, &report);
        assert!(files_only[0].starts_with(SYSTEM_PREFIX), "{files_only:?}");
        assert!(files_only[0].contains("Taken back: /p/a."));
        assert!(!files_only[0].contains("commands"));
        // Conversation and files agree again: nothing to say.
        assert!(texts(true, &report).is_empty());
        report.skipped.push(FileSkip {
            path: "/p/b".into(),
            reason: FileSkipReason::ChangedSince,
            message: None,
        });
        report.shell_commands = 1;
        let both = texts(true, &report);
        assert!(both[0].contains("Left as they were, possibly with later changes: /p/b."));
        assert!(both[0].contains("commands run after that point were not taken back"));
    }

    #[test]
    fn rewinds_and_compactions_in_either_order() {
        // Compaction, then a rewind to before the compaction was written: the summary
        // goes with it and the full history is back.
        let compacted = vec![
            event(1, &["main"], user("first")),
            event(2, &["main"], reply("one")),
            event(3, &["main"], user("second")),
            event(4, &["main"], reply("two")),
            event(
                5,
                &["main"],
                EventBody::Compacted {
                    through_seq: 2,
                    summary: "## Objective\n- x".into(),
                },
            ),
            event(6, &["main"], user("third")),
            event(7, &["main"], reply("three")),
        ];
        assert_eq!(
            texts(&compacted),
            ["summary", "second", "two", "third", "three"]
        );
        let mut before = compacted.clone();
        before.push(event(8, &["main"], EventBody::Rewound { through_seq: 4 }));
        assert_eq!(texts(&before), ["first", "one", "second", "two"]);
        // A rewind to after the compaction keeps the summary.
        let mut after = compacted.clone();
        after.push(event(8, &["main"], EventBody::Rewound { through_seq: 5 }));
        assert_eq!(texts(&after), ["summary", "second", "two"]);

        // A rewind, then a compaction of what is left plus new messages: the rewound
        // part is in neither the summary's range nor the history.
        let mut rewound = vec![
            event(1, &["main"], user("first")),
            event(2, &["main"], reply("one")),
            event(3, &["main"], user("gone")),
            event(4, &["main"], reply("gone too")),
            event(5, &["main"], EventBody::Rewound { through_seq: 2 }),
            event(6, &["main"], user("second")),
            event(7, &["main"], reply("two")),
        ];
        assert_eq!(texts(&rewound), ["first", "one", "second", "two"]);
        rewound.push(event(
            8,
            &["main"],
            EventBody::Compacted {
                through_seq: 5,
                summary: "## Objective\n- y".into(),
            },
        ));
        assert_eq!(texts(&rewound), ["summary", "second", "two"]);
    }

    /// A long session: tens of thousands of events, rewound once near the end and in a
    /// second variant a thousand times. Building the history after the rewinds must not
    /// take longer than without them (the visible part is smaller), and in particular must
    /// not grow with the number of rewinds times the number of events.
    #[test]
    fn rewinds_do_not_slow_down_a_long_history() {
        const TURNS: u64 = 8_000;
        let mut plain = Vec::new();
        let mut seq = 0;
        let mut push = |events: &mut Vec<Event>, body: EventBody| {
            seq += 1;
            events.push(event(seq, &["main"], body));
        };
        for turn in 0..TURNS {
            let id = format!("c{turn}");
            push(&mut plain, user("question"));
            push(&mut plain, call(&id));
            push(&mut plain, result(&id, "output"));
            push(&mut plain, reply("answer"));
        }
        let len = plain.len() as u64;
        let mut once = plain.clone();
        once.push(event(
            len + 1,
            &["main"],
            EventBody::Rewound {
                through_seq: len - 40,
            },
        ));
        // Every 40th event a rewind of the 4 events before it.
        let mut many = Vec::with_capacity(plain.len() * 41 / 40);
        let mut next = 0;
        for (index, original) in plain.iter().enumerate() {
            next += 1;
            let mut copy = original.clone();
            copy.seq = next;
            many.push(copy);
            if index % 40 == 39 {
                next += 1;
                many.push(event(
                    next,
                    &["main"],
                    EventBody::Rewound {
                        through_seq: next - 5,
                    },
                ));
            }
        }
        let fastest = |events: &[Event]| {
            (0..5)
                .map(|_| {
                    let start = std::time::Instant::now();
                    std::hint::black_box(History::build(events, &main()));
                    start.elapsed()
                })
                .min()
                .unwrap()
        };
        let base = fastest(&plain);
        let after_one = fastest(&once);
        let after_many = fastest(&many);
        eprintln!(
            "history of {} events: {base:?}; one rewind {after_one:?}; {} rewinds {after_many:?}",
            plain.len(),
            many.len() - plain.len()
        );
        let bound = base * 2 + std::time::Duration::from_millis(20);
        assert!(after_one <= bound, "{after_one:?} against {base:?}");
        assert!(after_many <= bound, "{after_many:?} against {base:?}");
        // Four entries a turn (question, call, result, answer), the last 40 rewound.
        assert_eq!(
            History::build(&once, &main()).entries.len() as u64,
            TURNS * 4 - 40
        );
    }

    #[test]
    fn prune_keeps_head_and_tail() {
        let text = "x".repeat(10_000);
        let pruned = prune_text(&text).unwrap();
        assert!(pruned.contains(PRUNE_MARKER));
        assert_eq!(
            pruned.chars().count(),
            PRUNE_HEAD_CHARS + PRUNE_TAIL_CHARS + PRUNE_MARKER.chars().count()
        );
        assert!(prune_text("short").is_none());
    }

    #[test]
    fn orphaned_calls_say_whether_they_started() {
        let started = |id: &str| EventBody::ToolStarted {
            turn_id: "t".into(),
            call_id: id.into(),
        };
        let events = vec![
            event(1, &["main"], call("a")),
            event(2, &["main"], call("b")),
            event(3, &["main"], call("c")),
            event(4, &["main"], started("a")),
            event(5, &["main"], result("a", "A")),
            event(6, &["main"], started("b")),
        ];
        let texts: Vec<String> = History::build(&events, &main())
            .messages()
            .into_iter()
            .filter_map(|message| match message {
                ChatMessage::Tool { content, .. } => Some(content),
                _ => None,
            })
            .collect();
        // a finished; b started without a result; c was never started.
        assert_eq!(texts, ["A", OUTCOME_UNKNOWN, NOT_STARTED]);

        // A log from before the marker existed: the outcome is unknown.
        let legacy = vec![event(1, &["main"], call("x"))];
        let messages = History::build(&legacy, &main()).messages();
        assert!(
            matches!(&messages[1], ChatMessage::Tool { content, .. } if content == OUTCOME_UNKNOWN)
        );
    }

    #[test]
    fn reasoning_keeps_its_field_in_the_running_turn_and_its_replay_always() {
        let reasoning = |turn: &str, text: &str| EventBody::Reasoning {
            turn_id: turn.into(),
            text: text.into(),
            field: Some("reasoning".into()),
            replay: Some(json!([{"type": "thinking", "signature": "sig"}])),
        };
        let answer = |turn: &str| EventBody::AssistantText {
            turn_id: turn.into(),
            text: "ok".into(),
        };
        let events = vec![
            event(1, &["main"], reasoning("t1", "old")),
            event(2, &["main"], answer("t1")),
            event(
                3,
                &["main"],
                EventBody::TurnStarted {
                    turn_id: "t2".into(),
                    plan: false,
                },
            ),
            event(4, &["main"], reasoning("t2", "new")),
            event(5, &["main"], answer("t2")),
        ];
        let metas: Vec<ReasoningMeta> = History::build(&events, &main())
            .messages()
            .into_iter()
            .filter_map(|message| match message {
                ChatMessage::Assistant { reasoning_meta, .. } => Some(reasoning_meta),
                _ => None,
            })
            .collect();
        assert_eq!(metas.len(), 2);
        assert_eq!(metas[0].field, None);
        assert_eq!(metas[1].field.as_deref(), Some("reasoning"));
        for meta in metas {
            assert_eq!(meta.replay.unwrap()[0]["signature"], "sig");
        }
    }

    #[test]
    fn composer_blocks_and_media_follow_their_message_after_a_summary() {
        use d1v_proto::{Attachment, AttachmentKind, Mention};
        let picture = Attachment {
            path: "/home/attachments/s/ab.png".into(),
            name: "shot.png".into(),
            mime: Some("image/png".into()),
            kind: AttachmentKind::Image,
            size: Some(3),
        };
        let folder = Attachment {
            path: "/work/assets".into(),
            name: "assets".into(),
            mime: None,
            kind: AttachmentKind::File,
            size: None,
        };
        let events = vec![
            event(
                1,
                &["main"],
                EventBody::Compacted {
                    through_seq: 0,
                    summary: "## Objective\n- x".into(),
                },
            ),
            event(
                2,
                &["main"],
                EventBody::Message {
                    source: MessageSource::User,
                    text: String::new(),
                    attachments: vec![picture.clone(), folder],
                    mentions: vec![Mention::Session {
                        session_id: "ses_gone".into(),
                        title: None,
                        state: None,
                    }],
                },
            ),
        ];
        let history = History::build(&events, &main());
        assert_eq!(history.entries[0].media, vec![picture.clone()]);
        let mut seen = Vec::new();
        let messages = history.messages_with(|media, text| {
            seen.extend(media.iter().cloned());
            text.push_str("\n[note]");
            vec![ImagePart {
                media_type: "image/png".into(),
                data: "AAA".into(),
            }]
        });
        assert_eq!(seen, vec![picture]);
        assert!(
            matches!(&messages[0], ChatMessage::User { text, images } if text.contains("<compacted-summary>") && images.is_empty())
        );
        let ChatMessage::User { text, images } = &messages[1] else {
            panic!("{:?}", messages[1]);
        };
        assert_eq!(images.len(), 1);
        assert_eq!(
            text,
            "<attached-files>\n- /home/attachments/s/ab.png \"shot.png\" (3 bytes; attached below as a picture)\n- /work/assets (directory; read it with your tools if you need it)\n</attached-files>\n\n<mentions>\n- session ses_gone (unknown: no such session)\nRead a mentioned session's recent messages with `session_read` and message it with `session_send`.\n</mentions>\n[note]"
        );
        // Without the loader nothing is read.
        assert!(
            matches!(&history.messages()[1], ChatMessage::User { images, .. } if images.is_empty())
        );
    }
}

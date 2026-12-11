//! Model history derived from the session log. The request is always rebuilt from
//! durable events, never from in-memory state (DSH "model-visible means logged").

use std::collections::HashMap;

use d1v_core::{ChatMessage, ToolCallRequest};
use d1v_proto::{Event, EventBody, MessageSource};
use serde_json::Value;

/// DSH `TOOL_OUTCOME_UNKNOWN`: a call was recorded but no result was.
pub const OUTCOME_UNKNOWN: &str = "The tool call was interrupted after it was recorded, but no result was durably recorded. Its outcome is unknown. Decide whether to retry from the tool semantics: retry only if the operation is read-only or idempotent; if it may have side effects, first verify external state or ask the user. Do not retry blindly.";
/// DSH `ABORTED_BEFORE_DISPATCH`.
pub const NOT_DISPATCHED: &str = "Error: tool call aborted before dispatch";

pub const SYSTEM_PREFIX: &str = "[system notification — not from the user]";

/// One model-visible message and the first log entry it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub first_seq: u64,
    pub message: ChatMessage,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct History {
    /// Summary of everything up to the latest compaction boundary.
    pub summary: Option<String>,
    pub entries: Vec<Entry>,
}

impl History {
    /// History of the agent at `own_path`: only its own events (a parent never sees
    /// its subagents' events), from the latest `Compacted` boundary on. Every assistant
    /// tool call is followed by exactly one tool message, in call order.
    pub fn build(events: &[Event], own_path: &[String]) -> Self {
        let own: Vec<&Event> = events
            .iter()
            .filter(|event| event.agent_path == own_path)
            .collect();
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
        let live: Vec<&Event> = own
            .into_iter()
            .filter(|event| event.seq > boundary)
            .collect();

        let mut results: HashMap<&str, (u64, &str)> = HashMap::new();
        for event in &live {
            if let EventBody::ToolResult {
                call_id, output, ..
            } = &event.body
            {
                results
                    .entry(call_id.as_str())
                    .or_insert((event.seq, output));
            }
        }

        let from_parent = own_path.len() > 1;
        let mut builder = Builder {
            entries: Vec::new(),
            current: None,
            results,
        };
        for event in live {
            match &event.body {
                EventBody::Message { source, text } => {
                    builder.flush();
                    builder.entries.push(Entry {
                        first_seq: event.seq,
                        message: ChatMessage::User {
                            text: render_message(source, text, from_parent),
                        },
                    });
                }
                EventBody::Reasoning { text, .. } => {
                    if builder.current.as_ref().is_some_and(|current| {
                        current.reasoning.is_some()
                            || !current.text.is_empty()
                            || !current.calls.is_empty()
                    }) {
                        builder.flush();
                    }
                    builder.current(event.seq).reasoning = Some(text.clone());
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
                    call_id,
                    name,
                    arguments,
                    ..
                } => {
                    builder.current(event.seq).calls.push(ToolCallRequest {
                        id: call_id.clone(),
                        name: name.clone(),
                        arguments: arguments_text(arguments),
                    });
                }
                EventBody::ToolResult { .. }
                | EventBody::TurnStarted { .. }
                | EventBody::TurnFinished { .. }
                | EventBody::Error { .. } => builder.flush(),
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
            });
        }
        out.extend(self.entries.iter().map(|entry| entry.message.clone()));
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
    text: String,
    reasoning: Option<String>,
    calls: Vec<ToolCallRequest>,
}

struct Builder<'a> {
    entries: Vec<Entry>,
    current: Option<Pending>,
    results: HashMap<&'a str, (u64, &'a str)>,
}

impl Builder<'_> {
    fn current(&mut self, seq: u64) -> &mut Pending {
        self.current.get_or_insert_with(|| Pending {
            first_seq: seq,
            text: String::new(),
            reasoning: None,
            calls: Vec::new(),
        })
    }

    fn flush(&mut self) {
        let Some(pending) = self.current.take() else {
            return;
        };
        let calls = pending.calls.clone();
        self.entries.push(Entry {
            first_seq: pending.first_seq,
            message: ChatMessage::Assistant {
                text: pending.text,
                reasoning: pending.reasoning,
                tool_calls: pending.calls,
            },
        });
        for call in calls {
            let (seq, content) = match self.results.remove(call.id.as_str()) {
                Some((seq, output)) => (seq, output.to_string()),
                None => (pending.first_seq, OUTCOME_UNKNOWN.to_string()),
            };
            self.entries.push(Entry {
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
        MessageSource::Session { session_id } => {
            format!("[message from session {session_id}]\n{text}")
        }
    }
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
                },
            ),
            event(
                2,
                &["main"],
                EventBody::TurnStarted {
                    turn_id: "t".into(),
                },
            ),
            event(
                3,
                &["main"],
                EventBody::Reasoning {
                    turn_id: "t".into(),
                    text: "think".into(),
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
                },
            ),
            event(
                9,
                &["main"],
                EventBody::Message {
                    source: MessageSource::Session {
                        session_id: "ses_x".into(),
                    },
                    text: "hello".into(),
                },
            ),
        ];
        let history = History::build(&events, &main());
        let messages = history.messages();
        assert_eq!(messages.len(), 6);
        assert_eq!(messages[0], ChatMessage::User { text: "hi".into() });
        match &messages[1] {
            ChatMessage::Assistant {
                text,
                reasoning,
                tool_calls,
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
                text: format!("{SYSTEM_PREFIX}\ntask done")
            }
        );
        assert_eq!(
            messages[5],
            ChatMessage::User {
                text: "[message from session ses_x]\nhello".into()
            }
        );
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
                },
            ),
            event(
                2,
                &["main", "explore#1"],
                EventBody::Message {
                    source: MessageSource::System,
                    text: "find x".into(),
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
                text: "find x".into()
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
            matches!(&messages[0], ChatMessage::User { text } if text.contains("<compacted-summary>"))
        );
        assert_eq!(messages[1], ChatMessage::User { text: "new".into() });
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
}

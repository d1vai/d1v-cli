//! Seeding a session with another session's history: `sessions.fork` and side questions
//! (`sessions.side`).
//!
//! The new session's log starts with a copy of the source's main-agent events, so its
//! history is built by the same [`crate::history::History::build`] as any other
//! session. Events are copied rather than rendered into a text snapshot because the
//! copy keeps what provider replay needs: assistant steps with their reasoning blocks
//! (Anthropic thinking signatures, Responses reasoning items), every tool call paired
//! with its result in call order, and attachments with their stored paths.
//!
//! - Only the main agent's events are copied; a subagent's own events never reach its
//!   parent's model anyway (its result arrives as a message in the main path).
//! - Events a rewind undid are not copied, nor the `Rewound` events (see
//!   [`crate::rewind`]).
//! - A turn that has not finished is left out, with the messages it took: a session
//!   forked mid-turn continues from its last finished turn.
//! - When the source was compacted, the copy starts with a `Compacted` event carrying
//!   the latest summary (`through_seq: 0`, so it covers nothing of the new log) and
//!   continues with the events the summary did not replace. Older `Compacted` events
//!   are not copied: their sequence numbers mean nothing in the new log.

use std::collections::HashSet;

use d1v_proto::{Event, EventBody, MessageSource, SessionInfo};

use crate::{agent::MAIN_AGENT, history::xml_attribute};

/// The events to append to a new session, in order, from the source's full log.
pub fn seed(events: &[Event]) -> Vec<(Vec<String>, EventBody)> {
    let main = vec![MAIN_AGENT.to_string()];
    // What rewinds undid is not copied, nor are the `Rewound` events themselves.
    let own = crate::rewind::visible_on(events, &main);

    // An unfinished turn: the last `TurnStarted` without a `TurnFinished` after it. It
    // and the messages taken just before it are left out.
    let finished: HashSet<&str> = own
        .iter()
        .filter_map(|event| match &event.body {
            EventBody::TurnFinished { turn_id, .. } => Some(turn_id.as_str()),
            _ => None,
        })
        .collect();
    let mut end = own.len();
    if let Some(open) = own.iter().rposition(|event| {
        matches!(&event.body, EventBody::TurnStarted { turn_id, .. } if !finished.contains(turn_id.as_str()))
    }) {
        end = open;
        while end > 0 && matches!(own[end - 1].body, EventBody::Message { .. }) {
            end -= 1;
        }
    }
    let kept = &own[..end];

    let latest = kept.iter().rev().find_map(|event| match &event.body {
        EventBody::Compacted {
            through_seq,
            summary,
        } => Some((*through_seq, summary.clone())),
        _ => None,
    });
    let mut out = Vec::with_capacity(kept.len() + 1);
    let boundary = match latest {
        Some((through_seq, summary)) => {
            out.push((
                main.clone(),
                EventBody::Compacted {
                    through_seq: 0,
                    summary,
                },
            ));
            through_seq
        }
        None => 0,
    };
    for event in kept {
        if event.seq <= boundary || matches!(event.body, EventBody::Compacted { .. }) {
            continue;
        }
        out.push((main.clone(), event.body.clone()));
    }
    out
}

/// The system note at the end of a fork's seed.
pub fn fork_note(source: &SessionInfo) -> EventBody {
    note(format!(
        "This session was forked from session {} (\"{}\"): the conversation above is a copy of that session's history up to its last finished turn. From here on the two sessions are independent; changes to files are shared because they work in the same folder. You can message the original session with `session_send` (to: \"{}\").",
        source.id,
        xml_attribute(&source.title),
        source.id
    ))
}

/// The system note at the end of a side question's seed.
pub fn side_note(parent: &SessionInfo) -> EventBody {
    note(format!(
        "This is a side conversation about session {} (\"{}\"): the conversation above is a copy of that session's history. The user is asking a quick question on the side; the original session does not see this conversation and is not interrupted. You may read files and run read-only commands, but do not change anything. Answer the question directly and briefly. Only when the user explicitly asks to pass something to the main session, use send_to_parent with a concise, self-contained message for their review. Report whether it was delivered or queued.",
        parent.id,
        xml_attribute(&parent.title)
    ))
}

/// Finished exchanges a side question's digest keeps, newest last.
const DIGEST_EXCHANGES: usize = 4;
/// Longest text of one entry of the digest, in characters.
const DIGEST_ASK_CHARS: usize = 600;
const DIGEST_REPLY_CHARS: usize = 1500;
const DIGEST_SUMMARY_CHARS: usize = 1200;
/// Tool calls of the running turn the digest names.
const DIGEST_TOOLS: usize = 6;

fn clip(text: &str, max: usize) -> String {
    let text = text.trim();
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", text[..end].trim_end()),
        None => text.to_string(),
    }
}

/// What a side question (`sessions.side`, `/btw`) starts from: a short digest of where the
/// parent session stands, as one system note, instead of a copy of its whole history.
///
/// Side questions are mostly "where are we?". A copy of the history makes the model read
/// everything (slow to first token, and costly) to answer from the last few steps. The digest
/// holds the latest summary if the parent was compacted, the last few finished exchanges
/// (the user's words and the final replies, no tool output or reasoning), what the running
/// turn has said and done so far, its step list, and approvals still waiting. The model is
/// told it may read files when the digest is not enough.
pub fn side_digest(parent: &SessionInfo, events: &[Event]) -> EventBody {
    let main = vec![MAIN_AGENT.to_string()];
    let own = crate::rewind::visible_on(events, &main);
    let finished: HashSet<&str> = own
        .iter()
        .filter_map(|event| match &event.body {
            EventBody::TurnFinished { turn_id, .. } => Some(turn_id.as_str()),
            _ => None,
        })
        .collect();
    let running = own.iter().rev().find_map(|event| match &event.body {
        EventBody::TurnStarted { turn_id, .. } if !finished.contains(turn_id.as_str()) => {
            Some(turn_id.clone())
        }
        _ => None,
    });

    let mut summary = None;
    let mut todo: Option<&Vec<d1v_proto::TodoItem>> = None;
    let mut resolved: HashSet<&str> = HashSet::new();
    let mut asks: Vec<&str> = Vec::new();
    // Finished exchanges: (what the user asked, the last reply of the turn).
    let mut exchanges: Vec<(String, String)> = Vec::new();
    let mut last_reply = String::new();
    let mut asked = String::new();
    let mut live_text = String::new();
    let mut live_tools: Vec<String> = Vec::new();
    let mut waiting: Vec<String> = Vec::new();
    for event in &own {
        match &event.body {
            EventBody::Compacted { summary: text, .. } => summary = Some(text.as_str()),
            EventBody::Message {
                source: MessageSource::User | MessageSource::RemoteUser,
                text,
                ..
            } => {
                if !asked.is_empty() {
                    asked.push('\n');
                }
                asked.push_str(text);
                asks.push(text);
            }
            EventBody::Todo { items, .. } => todo = Some(items),
            EventBody::AssistantText { turn_id, text } => {
                if running.as_deref() == Some(turn_id.as_str()) {
                    live_text = text.clone();
                } else {
                    last_reply = text.clone();
                }
            }
            EventBody::ToolCall {
                turn_id,
                name,
                arguments,
                ..
            } if running.as_deref() == Some(turn_id.as_str()) => {
                let args = clip(&arguments.to_string(), 100);
                live_tools.push(format!("{name} {args}"));
            }
            EventBody::TurnFinished { .. } if !asked.is_empty() || !last_reply.is_empty() => {
                exchanges.push((std::mem::take(&mut asked), std::mem::take(&mut last_reply)));
            }
            EventBody::ApprovalResolved { approval_id, .. } => {
                resolved.insert(approval_id.as_str());
            }
            _ => {}
        }
    }
    for event in &own {
        if let EventBody::ApprovalRequested { approval, .. } = &event.body
            && !resolved.contains(approval.id.as_str())
            && running.is_some()
        {
            waiting.push(format!(
                "{}: {}",
                approval.tool,
                clip(&approval.summary, 160)
            ));
        }
    }
    let _ = asks;

    let mut out = format!(
        "This is a side conversation about session {} (\"{}\"). The user is asking a quick question on the side; the original session does not see this conversation and is not interrupted. Answer directly and briefly, from the digest below first: it is the latest state of that session. Read files or run read-only commands only when the digest cannot answer. You may not change anything. Only when the user explicitly asks to pass something to the main session, use send_to_parent with a concise, self-contained message for their review. Report whether it was delivered or queued.\n\n<session-digest state=\"{}\">",
        parent.id,
        xml_attribute(&parent.title),
        if running.is_some() { "working" } else { "idle" },
    );
    if let Some(text) = summary {
        out.push_str(&format!(
            "\nEarlier, summarized:\n{}\n",
            clip(text, DIGEST_SUMMARY_CHARS)
        ));
    }
    let skip = exchanges.len().saturating_sub(DIGEST_EXCHANGES);
    for (ask, reply) in exchanges.iter().skip(skip) {
        if !ask.is_empty() {
            out.push_str(&format!("\nUser: {}\n", clip(ask, DIGEST_ASK_CHARS)));
        }
        if !reply.is_empty() {
            out.push_str(&format!("Assistant: {}\n", clip(reply, DIGEST_REPLY_CHARS)));
        }
    }
    if running.is_some() {
        out.push_str("\nThe turn in progress");
        if !asked.is_empty() {
            out.push_str(&format!(", started by: {}", clip(&asked, DIGEST_ASK_CHARS)));
        }
        out.push_str(":\n");
        if !live_text.is_empty() {
            out.push_str(&format!(
                "Said so far: {}\n",
                clip(&live_text, DIGEST_REPLY_CHARS)
            ));
        }
        let skip = live_tools.len().saturating_sub(DIGEST_TOOLS);
        if !live_tools.is_empty() {
            out.push_str(&format!(
                "{} tool calls so far; the latest:\n",
                live_tools.len()
            ));
            for call in live_tools.iter().skip(skip) {
                out.push_str(&format!("- {call}\n"));
            }
        }
        if !waiting.is_empty() {
            out.push_str("Waiting for the user to approve:\n");
            for item in &waiting {
                out.push_str(&format!("- {item}\n"));
            }
        }
    }
    if let Some(items) = todo.filter(|items| !items.is_empty()) {
        out.push_str("\nStep list:\n");
        for item in items {
            let mark = match item.status {
                d1v_proto::TodoStatus::Completed => "done",
                d1v_proto::TodoStatus::InProgress => "in progress",
                d1v_proto::TodoStatus::Pending => "pending",
            };
            out.push_str(&format!("- [{mark}] {}\n", clip(&item.content, 160)));
        }
    }
    out.push_str("</session-digest>");
    note(out)
}

/// The system note a linked subtask starts with.
pub fn report_note(parent: &SessionInfo) -> EventBody {
    note(format!(
        "This session was started by session {} (\"{}\") as a subtask. When you are done, send your result to that session with `session_send` (to: \"{}\"): what you did, what you found, and anything it must decide. It is also told when your turns end, so send the result before you finish rather than polling or waiting.",
        parent.id,
        xml_attribute(&parent.title),
        parent.id
    ))
}

fn note(text: String) -> EventBody {
    EventBody::Message {
        source: MessageSource::System,
        text,
        attachments: Vec::new(),
        mentions: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use d1v_core::ChatMessage;
    use d1v_proto::{ToolStatus, TurnOutcome, Usage};
    use serde_json::json;

    use super::*;
    use crate::history::History;

    fn event(seq: u64, path: &[&str], body: EventBody) -> Event {
        Event {
            session_id: "src".into(),
            seq,
            at: 0,
            agent_path: path.iter().map(|part| part.to_string()).collect(),
            body,
        }
    }

    fn user(text: &str) -> EventBody {
        EventBody::Message {
            source: MessageSource::User,
            text: text.into(),
            attachments: Vec::new(),
            mentions: Vec::new(),
        }
    }

    fn turn(turn: &str, reply: &str) -> Vec<EventBody> {
        vec![
            EventBody::TurnStarted {
                turn_id: turn.into(),
                plan: false,
            },
            EventBody::Reasoning {
                turn_id: turn.into(),
                text: "thinking".into(),
                field: None,
                replay: Some(json!([{"type": "thinking", "signature": "sig"}])),
            },
            EventBody::ToolCall {
                turn_id: turn.into(),
                call_id: format!("{turn}_call"),
                name: "read".into(),
                arguments: json!({"path": "a"}),
            },
            EventBody::ToolResult {
                turn_id: turn.into(),
                call_id: format!("{turn}_call"),
                status: ToolStatus::Ok,
                output: "contents".into(),
                detail: None,
            },
            EventBody::AssistantText {
                turn_id: turn.into(),
                text: reply.into(),
            },
            EventBody::TurnFinished {
                turn_id: turn.into(),
                outcome: TurnOutcome::Completed,
                wrap_up: None,
                usage: Usage::default(),
            },
        ]
    }

    fn log(bodies: Vec<(&[&str], EventBody)>) -> Vec<Event> {
        bodies
            .into_iter()
            .enumerate()
            .map(|(index, (path, body))| event(index as u64 + 1, path, body))
            .collect()
    }

    fn reseq(seed: Vec<(Vec<String>, EventBody)>) -> Vec<Event> {
        seed.into_iter()
            .enumerate()
            .map(|(index, (path, body))| Event {
                session_id: "fork".into(),
                seq: index as u64 + 1,
                at: 0,
                agent_path: path,
                body,
            })
            .collect()
    }

    #[test]
    fn a_fork_sees_the_same_history_with_reasoning_and_tool_pairs() {
        let main: &[&str] = &["main"];
        let sub: &[&str] = &["main", "explore#1"];
        let mut bodies: Vec<(&[&str], EventBody)> = vec![(main, user("first"))];
        bodies.extend(turn("t1", "one").into_iter().map(|body| (main, body)));
        bodies.push((sub, user("subagent prompt")));
        bodies.push((main, user("second")));
        bodies.extend(turn("t2", "two").into_iter().map(|body| (main, body)));
        let source = log(bodies);
        let seeded = reseq(seed(&source));
        assert!(seeded.iter().all(|event| event.agent_path == ["main"]));
        let main_path = vec!["main".to_string()];
        let before = History::build(&source, &main_path).messages();
        let after = History::build(&seeded, &main_path).messages();
        assert_eq!(before, after);
        // The thinking block with its signature goes back verbatim.
        assert!(after.iter().any(|message| matches!(message,
            ChatMessage::Assistant { reasoning_meta, .. }
                if reasoning_meta.replay.as_ref().is_some_and(|blocks| blocks[0]["signature"] == "sig"))));
    }

    #[test]
    fn an_unfinished_turn_and_its_messages_are_left_out() {
        let main: &[&str] = &["main"];
        let mut bodies: Vec<(&[&str], EventBody)> = vec![(main, user("first"))];
        bodies.extend(turn("t1", "one").into_iter().map(|body| (main, body)));
        bodies.push((main, user("second, still running")));
        bodies.push((
            main,
            EventBody::TurnStarted {
                turn_id: "t2".into(),
                plan: false,
            },
        ));
        bodies.push((
            main,
            EventBody::AssistantText {
                turn_id: "t2".into(),
                text: "half".into(),
            },
        ));
        let seeded = seed(&log(bodies));
        assert_eq!(seeded.len(), 7);
        assert!(matches!(
            seeded.last().unwrap().1,
            EventBody::TurnFinished { .. }
        ));
        assert!(!seeded.iter().any(|(_, body)| matches!(body,
            EventBody::Message { text, .. } if text.contains("still running"))));
    }

    #[test]
    fn a_compacted_source_starts_from_its_latest_summary() {
        let main: &[&str] = &["main"];
        let mut bodies: Vec<(&[&str], EventBody)> = vec![(main, user("old question"))];
        bodies.extend(
            turn("t1", "old answer")
                .into_iter()
                .map(|body| (main, body)),
        );
        bodies.push((main, user("kept question")));
        bodies.extend(
            turn("t2", "kept answer")
                .into_iter()
                .map(|body| (main, body)),
        );
        // Events 1..=7 were summarised.
        bodies.push((
            main,
            EventBody::Compacted {
                through_seq: 7,
                summary: "## Objective\n- old".into(),
            },
        ));
        let source = log(bodies);
        let seeded = seed(&source);
        assert!(matches!(&seeded[0].1,
            EventBody::Compacted { through_seq: 0, summary } if summary.starts_with("## Objective")));
        assert_eq!(
            seeded
                .iter()
                .filter(|(_, body)| matches!(body, EventBody::Compacted { .. }))
                .count(),
            1
        );
        let main_path = vec!["main".to_string()];
        let before = History::build(&source, &main_path).messages();
        let after = History::build(&reseq(seeded), &main_path).messages();
        assert_eq!(before, after);
        assert!(!after.iter().any(|message| matches!(message,
            ChatMessage::User { text, .. } if text == "old question")));
    }

    #[test]
    fn a_rewound_part_is_not_copied() {
        let main: &[&str] = &["main"];
        let mut bodies: Vec<(&[&str], EventBody)> = vec![(main, user("first"))];
        bodies.extend(turn("t1", "one").into_iter().map(|body| (main, body)));
        let through = bodies.len() as u64;
        bodies.push((main, user("rewound question")));
        bodies.extend(
            turn("t2", "rewound answer")
                .into_iter()
                .map(|body| (main, body)),
        );
        bodies.push((
            main,
            EventBody::Rewound {
                through_seq: through,
            },
        ));
        bodies.push((main, user("edited question")));
        bodies.extend(
            turn("t3", "new answer")
                .into_iter()
                .map(|body| (main, body)),
        );
        let source = log(bodies);
        let seeded = seed(&source);
        assert!(!seeded.iter().any(|(_, body)| matches!(body,
            EventBody::TurnStarted { turn_id, .. } if turn_id == "t2")));
        let text = serde_json::to_string(&seeded.iter().map(|(_, body)| body).collect::<Vec<_>>())
            .unwrap();
        assert!(!text.contains("rewound"), "{text}");
        assert!(text.contains("edited question") && text.contains("new answer"));
        let main_path = vec!["main".to_string()];
        assert_eq!(
            History::build(&source, &main_path).messages(),
            History::build(&reseq(seeded), &main_path).messages()
        );
    }

    #[test]
    fn notes_name_the_source_and_how_to_reach_it() {
        let source: SessionInfo = serde_json::from_value(json!({
            "id": "ses_src", "title": "Fix \"login\"", "cwd": "/p", "state": "idle",
            "preset": "ask", "engine": "native", "model": "m", "color": 0, "last_seq": 0,
            "created_at": 0, "updated_at": 0
        }))
        .unwrap();
        let EventBody::Message {
            source: from, text, ..
        } = fork_note(&source)
        else {
            panic!()
        };
        assert_eq!(from, MessageSource::System);
        assert!(text.contains("forked from session ses_src (\"Fix &quot;login&quot;\")"));
        assert!(text.contains("session_send"));
        let EventBody::Message { text, .. } = side_note(&source) else {
            panic!()
        };
        assert!(text.contains("do not change anything"));
        let EventBody::Message { text, .. } = report_note(&source) else {
            panic!()
        };
        assert!(text.contains("as a subtask"));
        assert!(text.contains("to: \"ses_src\""));
    }

    #[test]
    fn a_side_digest_holds_the_latest_state_and_not_the_whole_history() {
        let parent: SessionInfo = serde_json::from_value(json!({
            "id": "ses_p", "title": "Train it", "cwd": "/p", "state": "running",
            "preset": "ask", "engine": "native", "model": "m", "color": 0, "last_seq": 0,
            "created_at": 0, "updated_at": 0
        }))
        .unwrap();
        let mut bodies: Vec<(&[&str], EventBody)> = Vec::new();
        for index in 0..6 {
            bodies.push((&["main"], user(&format!("old question {index}"))));
            for body in turn(&format!("t{index}"), &format!("old answer {index}")) {
                bodies.push((&["main"], body));
            }
        }
        bodies.push((&["main"], user("keep training")));
        bodies.push((
            &["main"],
            EventBody::TurnStarted {
                turn_id: "live".into(),
                plan: false,
            },
        ));
        bodies.push((
            &["main"],
            EventBody::Todo {
                turn_id: "live".into(),
                items: vec![
                    d1v_proto::TodoItem {
                        content: "fit round 2".into(),
                        status: d1v_proto::TodoStatus::InProgress,
                    },
                    d1v_proto::TodoItem {
                        content: "export".into(),
                        status: d1v_proto::TodoStatus::Pending,
                    },
                ],
            },
        ));
        bodies.push((
            &["main"],
            EventBody::ToolCall {
                turn_id: "live".into(),
                call_id: "c".into(),
                name: "shell".into(),
                arguments: json!({"command": "python train.py"}),
            },
        ));
        bodies.push((
            &["main"],
            EventBody::AssistantText {
                turn_id: "live".into(),
                text: "Round 2 is at epoch 12.".into(),
            },
        ));
        let events = log(bodies);
        let EventBody::Message { source, text, .. } = side_digest(&parent, &events) else {
            panic!()
        };
        assert_eq!(source, MessageSource::System);
        assert!(
            text.contains("<session-digest state=\"working\">"),
            "{text}"
        );
        // The last four exchanges only, the oldest two are left out.
        assert!(
            text.contains("old question 5") && text.contains("old answer 2"),
            "{text}"
        );
        assert!(!text.contains("old question 1"), "{text}");
        assert!(text.contains("started by: keep training"), "{text}");
        assert!(text.contains("Round 2 is at epoch 12."), "{text}");
        assert!(
            text.contains("shell {\"command\":\"python train.py\"}"),
            "{text}"
        );
        assert!(
            text.contains("[in progress] fit round 2") && text.contains("[pending] export"),
            "{text}"
        );
        // No tool output or reasoning from before.
        assert!(
            !text.contains("contents") && !text.contains("thinking"),
            "{text}"
        );
    }
}

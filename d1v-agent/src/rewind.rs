//! Rewinds (`sessions.rewind`): which events of a session's log are still in effect.
//!
//! A rewind appends `EventBody::Rewound { through_seq }`; the log itself is never
//! changed. An event is in effect unless some later `Rewound` event has a `through_seq`
//! below its sequence number. Rewinds compose without looking at each other: a later
//! rewind to an earlier point hides everything after that point, including earlier
//! rewinds and what came after them; a rewind to a point inside a range that is already
//! hidden hides nothing that was not hidden already plus what came after.
//!
//! Everything that derives state from the log reads it through [`visible`] or
//! [`visible_on`]: the model's history, forks and side questions, `session_read`, title
//! generation, the repair after a crash. `Rewound` events themselves are never in the
//! result.
//!
//! Cost: one forward pass. The kept events form a list sorted by sequence number, so a
//! rewind is a tail cut found by binary search; every event is pushed at most once and
//! cut at most once. No per-event lookup into a list of ranges.

use std::collections::HashSet;

use d1v_proto::{Decision, Event, EventBody, ToolStatus, TurnOutcome, Usage};

use crate::history::missing_result_text;

/// The events of `events` (a log in sequence order) still in effect, in order.
pub fn visible(events: &[Event]) -> Vec<&Event> {
    collect(events, |_| true)
}

/// [`visible`], only the events of the agent at `path`. Rewinds apply to every agent
/// path of the session, whichever path wrote them.
pub fn visible_on<'a>(events: &'a [Event], path: &[String]) -> Vec<&'a Event> {
    collect(events, |event| event.agent_path == path)
}

fn collect(events: &[Event], keep: impl Fn(&Event) -> bool) -> Vec<&Event> {
    let mut out: Vec<&Event> = Vec::with_capacity(events.len());
    for event in events {
        match event.body {
            EventBody::Rewound { through_seq } => {
                let cut = out.partition_point(|kept| kept.seq <= through_seq);
                out.truncate(cut);
            }
            _ if keep(event) => out.push(event),
            _ => {}
        }
    }
    out
}

/// True when `events` holds a `Rewound` event: callers that only need the raw log can
/// skip [`visible`] otherwise.
pub fn has_rewinds(events: &[Event]) -> bool {
    events
        .iter()
        .any(|event| matches!(event.body, EventBody::Rewound { .. }))
}

/// Whether a rewind of the conversation to `through_seq` has anything to undo. The note
/// that files were restored is not something to undo.
pub fn anything_after(events: &[Event], through_seq: u64) -> bool {
    visible(events)
        .iter()
        .rev()
        .take_while(|event| event.seq > through_seq)
        .any(|event| !matches!(event.body, EventBody::FilesRestored { .. }))
}

/// The refusal when [`anything_after`] is false.
pub fn nothing_after(through_seq: u64) -> d1v_core::CoreError {
    d1v_core::CoreError::Invalid(format!(
        "nothing to rewind: nothing after {through_seq} is in effect"
    ))
}

/// What a rewind to `through_seq` left open, given the log *before* the rewind: turns,
/// tool calls and approvals in effect at `through_seq` whose end is in the part that is
/// now rewound. Returns the events that close them, to append right after the `Rewound`
/// event: approvals `cancelled`, calls `interrupted` (with the usual text for a call
/// without a result), turns `interrupted`. Things that were already open before the
/// rewind (a turn the daemon died in) are left as they were.
///
/// This happens when the rewind point is inside a turn (a message the user sent while
/// the turn ran, taken before its next step) or while a subagent was still working.
pub fn closing_events(before: &[Event], through_seq: u64) -> Vec<(Vec<String>, EventBody)> {
    let visible = visible(before);
    let cut = visible.partition_point(|event| event.seq <= through_seq);
    let (kept, dropped) = visible.split_at(cut);

    // What the dropped part closed.
    let mut finished: HashSet<&str> = HashSet::new();
    let mut answered: HashSet<&str> = HashSet::new();
    let mut resolved: HashSet<&str> = HashSet::new();
    for event in dropped {
        match &event.body {
            EventBody::TurnFinished { turn_id, .. } => {
                finished.insert(turn_id);
            }
            EventBody::ToolResult { call_id, .. } => {
                answered.insert(call_id);
            }
            EventBody::ApprovalResolved { approval_id, .. } => {
                resolved.insert(approval_id);
            }
            _ => {}
        }
    }
    if finished.is_empty() && answered.is_empty() && resolved.is_empty() {
        return Vec::new();
    }

    // What is still open in the kept part, in log order.
    let mut kept_finished: HashSet<&str> = HashSet::new();
    let mut kept_answered: HashSet<&str> = HashSet::new();
    let mut kept_resolved: HashSet<&str> = HashSet::new();
    let mut started: HashSet<&str> = HashSet::new();
    let mut marked_turns: HashSet<&str> = HashSet::new();
    for event in kept {
        match &event.body {
            EventBody::TurnFinished { turn_id, .. } => {
                kept_finished.insert(turn_id);
            }
            EventBody::ToolResult { call_id, .. } => {
                kept_answered.insert(call_id);
            }
            EventBody::ApprovalResolved { approval_id, .. } => {
                kept_resolved.insert(approval_id);
            }
            EventBody::ToolStarted { turn_id, call_id } => {
                started.insert(call_id);
                marked_turns.insert(turn_id);
            }
            _ => {}
        }
    }
    let mut approvals = Vec::new();
    let mut results = Vec::new();
    let mut turns = Vec::new();
    for event in kept {
        match &event.body {
            EventBody::ApprovalRequested { approval, .. }
                if resolved.contains(approval.id.as_str())
                    && !kept_resolved.contains(approval.id.as_str()) =>
            {
                approvals.push((
                    event.agent_path.clone(),
                    EventBody::ApprovalResolved {
                        approval_id: approval.id.clone(),
                        decision: Decision::Cancelled,
                        by: None,
                        feedback: None,
                    },
                ));
            }
            EventBody::ToolCall {
                turn_id, call_id, ..
            } if answered.contains(call_id.as_str())
                && !kept_answered.contains(call_id.as_str()) =>
            {
                results.push((
                    event.agent_path.clone(),
                    EventBody::ToolResult {
                        turn_id: turn_id.clone(),
                        call_id: call_id.clone(),
                        status: ToolStatus::Interrupted,
                        output: missing_result_text(
                            started.contains(call_id.as_str()),
                            marked_turns.contains(turn_id.as_str()),
                        )
                        .to_string(),
                        detail: None,
                    },
                ));
            }
            EventBody::TurnStarted { turn_id, .. }
                if finished.contains(turn_id.as_str())
                    && !kept_finished.contains(turn_id.as_str()) =>
            {
                turns.push((
                    event.agent_path.clone(),
                    EventBody::TurnFinished {
                        turn_id: turn_id.clone(),
                        outcome: TurnOutcome::Interrupted,
                        wrap_up: None,
                        usage: Usage::default(),
                    },
                ));
            }
            _ => {}
        }
    }
    approvals.extend(results);
    approvals.extend(turns);
    approvals
}

#[cfg(test)]
mod tests {
    use super::*;
    use d1v_proto::MessageSource;

    fn event(seq: u64, path: &[&str], body: EventBody) -> Event {
        Event {
            session_id: "s".into(),
            seq,
            at: 0,
            agent_path: path.iter().map(|part| part.to_string()).collect(),
            body,
        }
    }

    fn text(seq: u64) -> Event {
        event(
            seq,
            &["main"],
            EventBody::Error {
                message: seq.to_string(),
            },
        )
    }

    fn rewound(seq: u64, through_seq: u64) -> Event {
        event(seq, &["main"], EventBody::Rewound { through_seq })
    }

    fn seqs(events: &[&Event]) -> Vec<u64> {
        events.iter().map(|event| event.seq).collect()
    }

    /// The definition: hidden when a later rewind's `through_seq` is below it.
    fn naive(events: &[Event]) -> Vec<u64> {
        let rewinds: Vec<(u64, u64)> = events
            .iter()
            .filter_map(|event| match event.body {
                EventBody::Rewound { through_seq } => Some((event.seq, through_seq)),
                _ => None,
            })
            .collect();
        events
            .iter()
            .filter(|event| !matches!(event.body, EventBody::Rewound { .. }))
            .filter(|event| {
                !rewinds
                    .iter()
                    .any(|(at, through)| *through < event.seq && event.seq < *at)
            })
            .map(|event| event.seq)
            .collect()
    }

    /// A log of `len` events where `rewind_at(seq)` decides which are rewinds and to where.
    fn log(len: u64, rewind_at: impl Fn(u64) -> Option<u64>) -> Vec<Event> {
        (1..=len)
            .map(|seq| match rewind_at(seq) {
                Some(through) => rewound(seq, through),
                None => text(seq),
            })
            .collect()
    }

    #[test]
    fn a_rewind_hides_what_came_after_its_point() {
        let events = log(8, |seq| (seq == 6).then_some(2));
        assert_eq!(seqs(&visible(&events)), [1, 2, 7, 8]);
        assert!(has_rewinds(&events));
        assert!(!has_rewinds(&events[..5]));
        // Up to the rewind itself, nothing is hidden.
        assert_eq!(seqs(&visible(&events[..5])), [1, 2, 3, 4, 5]);
    }

    #[test]
    fn nested_and_overlapping_rewinds_compose() {
        // 1..=3, rewind A at 6 to 3 (hides 4, 5), 7..=9, then:
        let cases: Vec<(u64, Vec<u64>)> = vec![
            // a later rewind after A: hides 8, 9; A's range stays hidden.
            (7, vec![1, 2, 3, 7]),
            // a later rewind to before A's point: hides everything after 2.
            (2, vec![1, 2]),
            // a later rewind into A's hidden range: hides what came after A too.
            (4, vec![1, 2, 3]),
            // a rewind to A itself: hides 7..=9.
            (6, vec![1, 2, 3]),
            // to the very start.
            (0, vec![]),
        ];
        for (through, expected) in cases {
            let events = log(10, |seq| match seq {
                6 => Some(3),
                10 => Some(through),
                _ => None,
            });
            assert_eq!(
                seqs(&visible(&events)),
                expected,
                "second rewind to {through}"
            );
            assert_eq!(naive(&events), expected, "second rewind to {through}");
        }
    }

    #[test]
    fn the_single_pass_matches_the_definition_on_many_shapes() {
        // A small deterministic generator: rewinds at varied places to varied points.
        let mut state: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..300 {
            let len = 1 + next() % 60;
            let picks: Vec<Option<u64>> = (1..=len)
                .map(|seq| (next() % 5 == 0).then(|| next() % seq))
                .collect();
            let events = log(len, |seq| picks[(seq - 1) as usize]);
            assert_eq!(seqs(&visible(&events)), naive(&events), "{picks:?}");
        }
    }

    #[test]
    fn rewinds_apply_to_every_agent_path() {
        let events = vec![
            event(
                1,
                &["main"],
                EventBody::Error {
                    message: "a".into(),
                },
            ),
            event(
                2,
                &["main", "explore#1"],
                EventBody::Error {
                    message: "b".into(),
                },
            ),
            event(
                3,
                &["main"],
                EventBody::Error {
                    message: "c".into(),
                },
            ),
            event(
                4,
                &["main", "explore#1"],
                EventBody::Error {
                    message: "d".into(),
                },
            ),
            rewound(5, 1),
            event(
                6,
                &["main", "explore#1"],
                EventBody::Error {
                    message: "e".into(),
                },
            ),
        ];
        let sub = vec!["main".to_string(), "explore#1".to_string()];
        assert_eq!(seqs(&visible_on(&events, &sub)), [6]);
        assert_eq!(seqs(&visible_on(&events, &["main".to_string()])), [1]);
    }

    #[test]
    fn a_rewind_inside_a_turn_closes_what_it_left_open() {
        let main = &["main"];
        let sub = &["main", "explore#1"];
        let before = vec![
            event(
                1,
                main,
                EventBody::TurnStarted {
                    turn_id: "t1".into(),
                    plan: false,
                },
            ),
            // A subagent's call whose result came after the rewind point.
            event(
                2,
                sub,
                EventBody::ToolCall {
                    turn_id: "s1".into(),
                    call_id: "c_sub".into(),
                    name: "read".into(),
                    arguments: serde_json::json!({}),
                },
            ),
            // The message the user rewinds to (steered into the running turn).
            event(
                3,
                main,
                EventBody::Message {
                    source: MessageSource::User,
                    text: "also do b".into(),
                    attachments: Vec::new(),
                    mentions: Vec::new(),
                },
            ),
            event(
                4,
                sub,
                EventBody::ToolResult {
                    turn_id: "s1".into(),
                    call_id: "c_sub".into(),
                    status: ToolStatus::Ok,
                    output: "x".into(),
                    detail: None,
                },
            ),
            event(
                5,
                main,
                EventBody::TurnFinished {
                    turn_id: "t1".into(),
                    outcome: TurnOutcome::Completed,
                    wrap_up: None,
                    usage: Usage::default(),
                },
            ),
        ];
        let closing = closing_events(&before, 2);
        assert_eq!(closing.len(), 2, "{closing:?}");
        assert!(matches!(&closing[0],
            (path, EventBody::ToolResult { call_id, status: ToolStatus::Interrupted, output, .. })
                if call_id == "c_sub" && path.len() == 2 && output == crate::history::OUTCOME_UNKNOWN));
        assert!(matches!(&closing[1],
            (path, EventBody::TurnFinished { turn_id, outcome: TurnOutcome::Interrupted, .. })
                if turn_id == "t1" && path == &["main".to_string()]));
        // Rewinding past the turn's start leaves nothing open.
        assert!(closing_events(&before, 0).is_empty());
        // A turn that was already open (the daemon died in it) is left alone.
        assert!(closing_events(&before[..3], 2).is_empty());
    }
}

//! History building over a long session log, with and without rewinds. Run with
//! `cargo bench -p d1v-agent --bench history -- --warm-up-time 1 --measurement-time 3`.
//!
//! The log has 40,000 events (10,000 exchanges of a question, a tool call, its result
//! and an answer, about 1 KiB of tool output each). Variants: no rewind; one rewind near
//! the end; one rewind to the middle; a rewind every 40 events (1,000 rewinds). Building
//! after rewinds must cost no more than building without them.

use std::hint::black_box;

use criterion::{BenchmarkId, Criterion, Throughput};
use d1v_agent::{fork, history::History};
use d1v_proto::{Event, EventBody, MessageSource, ToolStatus};
use serde_json::json;

const EXCHANGES: u64 = 10_000;

fn event(seq: u64, body: EventBody) -> Event {
    Event {
        session_id: "ses_bench".into(),
        seq,
        at: seq as i64,
        agent_path: vec!["main".into()],
        body,
    }
}

fn exchange(turn: u64) -> [EventBody; 4] {
    let turn_id = format!("turn_{turn}");
    let call_id = format!("call_{turn}");
    [
        EventBody::Message {
            source: MessageSource::User,
            text: format!("question {turn}: what does the parser do with nested lists?"),
            attachments: Vec::new(),
            mentions: Vec::new(),
        },
        EventBody::ToolCall {
            turn_id: turn_id.clone(),
            call_id: call_id.clone(),
            name: "read".into(),
            arguments: json!({"path": format!("src/file_{turn}.rs")}),
        },
        EventBody::ToolResult {
            turn_id: turn_id.clone(),
            call_id,
            status: ToolStatus::Ok,
            output: "fn parse(input: &str) -> Tree { /* ... */ }\n".repeat(22),
            detail: None,
        },
        EventBody::AssistantText {
            turn_id,
            text: "It walks the list items and nests them by indentation.".into(),
        },
    ]
}

/// The log, with a rewind after event `n` (in log order) to `n - back` wherever
/// `rewind(n)` gives `Some(back)`.
fn log(rewind: impl Fn(u64) -> Option<u64>) -> Vec<Event> {
    let mut events = Vec::with_capacity((EXCHANGES * 4 + EXCHANGES / 10) as usize);
    let mut seq = 0;
    let mut written = 0;
    for turn in 0..EXCHANGES {
        for body in exchange(turn) {
            seq += 1;
            written += 1;
            events.push(event(seq, body));
            if let Some(back) = rewind(written) {
                seq += 1;
                events.push(event(
                    seq,
                    EventBody::Rewound {
                        through_seq: seq - 1 - back,
                    },
                ));
            }
        }
    }
    events
}

fn main() {
    let total = EXCHANGES * 4;
    let variants: Vec<(&str, Vec<Event>)> = vec![
        ("none", log(|_| None)),
        ("one_near_end", log(|n| (n == total).then_some(40))),
        ("one_to_middle", log(|n| (n == total).then_some(total / 2))),
        ("every_40", log(|n| (n % 40 == 0).then_some(4))),
    ];
    let main_path = vec!["main".to_string()];
    let mut c = Criterion::default().configure_from_args();
    let mut group = c.benchmark_group("history_build");
    for (name, events) in &variants {
        group.throughput(Throughput::Elements(events.len() as u64));
        group.bench_with_input(BenchmarkId::from_parameter(name), events, |b, events| {
            b.iter(|| black_box(History::build(black_box(events), &main_path)))
        });
    }
    group.finish();
    let mut group = c.benchmark_group("fork_seed");
    for (name, events) in &variants {
        group.throughput(Throughput::Elements(events.len() as u64));
        group.bench_with_input(BenchmarkId::from_parameter(name), events, |b, events| {
            b.iter(|| black_box(fork::seed(black_box(events))))
        });
    }
    group.finish();
    c.final_summary();
}

//! Turn-loop tests against scripted models and in-memory fakes.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use d1v_core::{
    CancellationToken, ChatMessage, EventLog, FinishReason, Inbox, LlmError, SessionStore, Tool,
    ToolRegistry,
};
use d1v_proto::{
    EventBody, Lifetime, MessageSource, TaskState, ToolDescriptor, ToolStatus, TurnOutcome, Wake,
};
use serde_json::json;

use crate::{
    agent::{Agent, AgentConfig, LENGTH_PROMPT, MAX_STEPS_PROMPT, TOOLS_DISABLED},
    history::{OUTCOME_UNKNOWN, SYSTEM_PREFIX},
    testing::*,
};

fn registry(tools: Vec<Arc<dyn Tool>>) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    for tool in tools {
        registry.register(tool);
    }
    registry
}

fn probe(name: &str, read_only: bool, log: &Arc<Mutex<Vec<String>>>) -> Arc<dyn Tool> {
    Arc::new(ProbeTool {
        name: name.into(),
        read_only,
        log: log.clone(),
        delay: Duration::ZERO,
        barrier: None,
    })
}

fn agent(harness: &Harness, tools: ToolRegistry, config: AgentConfig) -> Arc<Agent> {
    Agent::new(harness.services.clone(), tools, config)
}

fn kinds(events: &[d1v_proto::Event]) -> Vec<&'static str> {
    events.iter().map(kind).collect()
}

fn results(events: &[d1v_proto::Event]) -> Vec<(String, ToolStatus, String)> {
    events
        .iter()
        .filter_map(|event| match &event.body {
            EventBody::ToolResult {
                call_id,
                status,
                output,
                ..
            } => Some((call_id.clone(), *status, output.clone())),
            _ => None,
        })
        .collect()
}

fn finished(
    events: &[d1v_proto::Event],
) -> (TurnOutcome, Option<d1v_proto::WrapUp>, d1v_proto::Usage) {
    events
        .iter()
        .find_map(|event| match &event.body {
            EventBody::TurnFinished {
                outcome,
                wrap_up,
                usage,
                ..
            } => Some((*outcome, wrap_up.clone(), *usage)),
            _ => None,
        })
        .expect("TurnFinished")
}

fn user_texts(messages: &[ChatMessage]) -> Vec<String> {
    messages
        .iter()
        .filter_map(|message| match message {
            ChatMessage::User { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn plain_reply_turn() {
    let harness = Harness::new(ScriptedLlm::new(vec![text("Hello there")]));
    harness.send("hi");
    let agent = agent(&harness, ToolRegistry::new(), AgentConfig::default());
    let outcome = agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    assert_eq!(outcome, TurnOutcome::Completed);
    let events = harness.events();
    assert_eq!(
        kinds(&events),
        ["message", "turn_started", "assistant_text", "turn_finished"]
    );
    assert!(
        matches!(&events[0].body, EventBody::Message { source: MessageSource::User, text } if text == "hi")
    );
    let (_, wrap_up, usage) = finished(&events);
    assert!(wrap_up.is_none());
    assert_eq!(usage.input_tokens, 10);
    // Every event went to the sink; state went Running then Idle.
    assert_eq!(harness.sink.events.lock().unwrap().len(), events.len());
    let states: Vec<_> = harness
        .sink
        .sessions
        .lock()
        .unwrap()
        .iter()
        .map(|session| session.state)
        .collect();
    assert_eq!(
        states,
        [
            d1v_proto::SessionState::Running,
            d1v_proto::SessionState::Idle
        ]
    );
    assert_eq!(
        harness.store.session(&harness.session.id).unwrap().state,
        d1v_proto::SessionState::Idle
    );
    // Deltas were forwarded; live text cleared at the end.
    assert_eq!(harness.sink.deltas.lock().unwrap()[0].text, "Hello there");
    assert_eq!(agent.live_text(&harness.session.id), "");
    assert_eq!(harness.tasks.stopped_turns.lock().unwrap().len(), 1);
    // Request: two system blocks, then the user message; the main agent's tools.
    let request = &harness.llm.requests()[0];
    assert!(matches!(&request.messages[0], ChatMessage::System { text } if text.contains("D1V")));
    assert!(matches!(&request.messages[1], ChatMessage::System { text } if text.contains("<env>")));
    assert_eq!(request.messages[2], ChatMessage::User { text: "hi".into() });
    let names: Vec<&str> = request
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert!(names.contains(&"subagent") && names.contains(&"wrap_up"));
}

#[tokio::test]
async fn empty_inbox_appends_nothing() {
    let harness = Harness::new(ScriptedLlm::new(vec![]));
    let agent = agent(&harness, ToolRegistry::new(), AgentConfig::default());
    let outcome = agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    assert_eq!(outcome, TurnOutcome::Completed);
    assert!(harness.events().is_empty());
    assert!(harness.llm.requests().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tool_round_trip_parallel_reads_and_exclusive_writes() {
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let reader = |name: &str| -> Arc<dyn Tool> {
        Arc::new(ProbeTool {
            name: name.into(),
            read_only: true,
            log: log.clone(),
            delay: Duration::from_millis(20),
            barrier: Some(barrier.clone()),
        })
    };
    let tools = registry(vec![
        reader("r1"),
        reader("r2"),
        probe("shell", false, &log),
        probe("r3", true, &log),
    ]);
    let harness = Harness::new(ScriptedLlm::new(vec![
        calls(&[
            ("c1", "r1", "{\"a\":1}"),
            ("c2", "r2", ""),
            ("c3", "shell", "{\"command\":\"ls\"}"),
            ("c4", "r3", "{}"),
        ]),
        text("done"),
    ]));
    harness.send("go");
    let agent = agent(&harness, tools, AgentConfig::default());
    assert_eq!(
        agent
            .run_turn(&harness.session.id, CancellationToken::new())
            .await,
        TurnOutcome::Completed
    );
    let log = log.lock().unwrap().clone();
    // r1 and r2 overlapped (the barrier needs both), shell ran alone, then r3.
    assert!(
        !log.iter().any(|entry| entry.starts_with("timeout")),
        "{log:?}"
    );
    let position = |entry: &str| log.iter().position(|item| item == entry).unwrap();
    assert!(position("start:r2") < position("end:r1"));
    assert!(position("end:r1") < position("start:shell"));
    assert!(position("end:r2") < position("start:shell"));
    assert!(position("end:shell") < position("start:r3"));

    let events = harness.events();
    // All calls are durable before any result; results in model order.
    let first_result = events
        .iter()
        .position(|event| kind(event) == "tool_result")
        .unwrap();
    let last_call = events
        .iter()
        .rposition(|event| kind(event) == "tool_call")
        .unwrap();
    assert!(last_call < first_result);
    let ids: Vec<String> = results(&events).into_iter().map(|(id, _, _)| id).collect();
    assert_eq!(ids, ["c1", "c2", "c3", "c4"]);
    // Empty arguments became `{}`.
    assert!(events.iter().any(|event| matches!(&event.body, EventBody::ToolCall { call_id, arguments, .. } if call_id == "c2" && *arguments == json!({}))));
    // The second request carries the assistant message and four tool messages in order.
    let request = &harness.llm.requests()[1];
    let tail: Vec<&ChatMessage> = request.messages.iter().skip(3).collect();
    assert!(matches!(tail[0], ChatMessage::Assistant { tool_calls, .. } if tool_calls.len() == 4));
    let tool_ids: Vec<&str> = tail[1..]
        .iter()
        .filter_map(|message| match message {
            ChatMessage::Tool { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(tool_ids, ["c1", "c2", "c3", "c4"]);
}

#[tokio::test]
async fn invalid_json_and_unknown_tool_get_error_results() {
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let harness = Harness::new(ScriptedLlm::new(vec![
        calls(&[("c1", "read", "{\"path\": "), ("c2", "nope", "{}")]),
        text("ok"),
    ]));
    harness.send("go");
    let agent = agent(
        &harness,
        registry(vec![probe("read", true, &log)]),
        AgentConfig::default(),
    );
    assert_eq!(
        agent
            .run_turn(&harness.session.id, CancellationToken::new())
            .await,
        TurnOutcome::Completed
    );
    assert!(
        log.lock().unwrap().is_empty(),
        "the malformed call must not run"
    );
    let results = results(&harness.events());
    assert_eq!(results[0].1, ToolStatus::Error);
    assert!(results[0].2.contains("could not be parsed as JSON"));
    assert!(results[0].2.contains("Input excerpt"));
    assert_eq!(results[1].1, ToolStatus::Error);
    assert!(
        results[1]
            .2
            .starts_with("unknown tool \"nope\"; tools you can call directly: ")
    );
    assert!(results[1].2.contains("read"));
    // The malformed call is logged as its raw text and replayed as `{}`.
    let request = &harness.llm.requests()[1];
    let assistant = request
        .messages
        .iter()
        .find_map(|message| match message {
            ChatMessage::Assistant { tool_calls, .. } if !tool_calls.is_empty() => {
                Some(tool_calls.clone())
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(assistant[0].arguments, "{}");
}

#[tokio::test]
async fn steer_message_is_injected_between_steps() {
    let harness = Harness::new(ScriptedLlm::new(vec![
        calls(&[("c1", "steer", "{}")]),
        text("ok"),
    ]));
    harness.send("go");
    let agent = agent(
        &harness,
        registry(vec![Arc::new(SteerTool)]),
        AgentConfig::default(),
    );
    agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    let request = &harness.llm.requests()[1];
    let users = user_texts(&request.messages);
    assert_eq!(users, ["go", "also do y"]);
    // The steer message follows the tool result; the queued one waits for the next turn.
    assert!(
        matches!(request.messages.last(), Some(ChatMessage::User { text }) if text == "also do y")
    );
    let queued = harness
        .store
        .take_inbox(&harness.session.id, false)
        .unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].text, "later");
}

#[tokio::test]
async fn cancel_mid_tool_interrupts_the_turn() {
    let started = Arc::new(tokio::sync::Notify::new());
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let harness = Harness::new(ScriptedLlm::new(vec![calls(&[
        ("c1", "block", "{}"),
        ("c2", "shell", "{}"),
    ])]));
    harness.send("go");
    let tools = registry(vec![
        Arc::new(BlockTool {
            started: started.clone(),
        }),
        probe("shell", false, &log),
    ]);
    let agent = agent(&harness, tools, AgentConfig::default());
    let cancel = CancellationToken::new();
    let task = {
        let agent = agent.clone();
        let session = harness.session.id.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move { agent.run_turn(&session, cancel).await })
    };
    started.notified().await;
    cancel.cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("stops promptly")
        .unwrap();
    assert_eq!(outcome, TurnOutcome::Interrupted);
    assert!(
        log.lock().unwrap().is_empty(),
        "the exclusive call never started"
    );
    let events = harness.events();
    let results = results(&events);
    assert_eq!(results.len(), 2);
    assert!(
        results
            .iter()
            .all(|(_, status, _)| *status == ToolStatus::Interrupted)
    );
    assert_eq!(results[1].2, crate::history::NOT_DISPATCHED);
    assert_eq!(finished(&events).0, TurnOutcome::Interrupted);
    assert_eq!(kind(events.last().unwrap()), "turn_finished");
}

#[tokio::test]
async fn cancel_while_waiting_for_the_model() {
    let harness = Harness::new(ScriptedLlm::new(vec![Reply::Hang]));
    harness.send("go");
    let agent = agent(&harness, ToolRegistry::new(), AgentConfig::default());
    let cancel = CancellationToken::new();
    let canceller = {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            cancel.cancel();
        })
    };
    let outcome = agent.run_turn(&harness.session.id, cancel).await;
    canceller.await.unwrap();
    assert_eq!(outcome, TurnOutcome::Interrupted);
    assert_eq!(finished(&harness.events()).0, TurnOutcome::Interrupted);
}

#[tokio::test(start_paused = true)]
async fn rate_limit_is_retried_then_succeeds() {
    let harness = Harness::new(ScriptedLlm::new(vec![
        Reply::Err(LlmError::RateLimited {
            retry_after_ms: Some(30_000),
        }),
        Reply::Err(LlmError::Http {
            status: 503,
            body: "busy".into(),
        }),
        text("finally"),
    ]));
    harness.send("go");
    let agent = agent(&harness, ToolRegistry::new(), AgentConfig::default());
    let begin = tokio::time::Instant::now();
    let outcome = agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    assert_eq!(outcome, TurnOutcome::Completed);
    assert_eq!(harness.llm.requests().len(), 3);
    // retry-after was honoured (30 s), then the 4 s backoff (±20%).
    assert!(begin.elapsed() >= Duration::from_secs(33));
    assert!(!harness.events().iter().any(|event| kind(event) == "error"));
}

#[tokio::test]
async fn auth_error_fails_the_turn_with_an_error_event() {
    let harness = Harness::new(ScriptedLlm::new(vec![Reply::Err(LlmError::Auth(
        "bad key".into(),
    ))]));
    harness.send("go");
    let agent = agent(&harness, ToolRegistry::new(), AgentConfig::default());
    let outcome = agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    assert_eq!(outcome, TurnOutcome::Failed);
    let events = harness.events();
    assert_eq!(
        kinds(&events),
        ["message", "turn_started", "error", "turn_finished"]
    );
    assert!(matches!(&events[2].body, EventBody::Error { message } if message.contains("bad key")));
    assert_eq!(
        harness.llm.requests().len(),
        1,
        "auth errors are not retried"
    );
}

#[tokio::test]
async fn length_finish_continues_then_completes() {
    let harness = Harness::new(ScriptedLlm::new(vec![
        with_finish(text("part one"), FinishReason::Length),
        with_finish(calls(&[("c1", "read", "{\"pa")]), FinishReason::Length),
        text("done"),
    ]));
    harness.send("go");
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let agent = agent(
        &harness,
        registry(vec![probe("read", true, &log)]),
        AgentConfig::default(),
    );
    let outcome = agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    assert_eq!(outcome, TurnOutcome::Completed);
    assert!(log.lock().unwrap().is_empty(), "truncated calls never run");
    let requests = harness.llm.requests();
    assert_eq!(requests.len(), 3);
    assert!(
        user_texts(&requests[1].messages)
            .last()
            .unwrap()
            .ends_with(LENGTH_PROMPT)
    );
    let results = results(&harness.events());
    assert!(results[0].2.contains("output token limit"));
}

#[tokio::test]
async fn repeated_length_finishes_fail() {
    let harness = Harness::new(ScriptedLlm::new(vec![
        with_finish(text("a"), FinishReason::Length),
        with_finish(text("b"), FinishReason::Length),
        with_finish(text("c"), FinishReason::Length),
    ]));
    harness.send("go");
    let agent = agent(&harness, ToolRegistry::new(), AgentConfig::default());
    assert_eq!(
        agent
            .run_turn(&harness.session.id, CancellationToken::new())
            .await,
        TurnOutcome::Failed
    );
}

#[tokio::test]
async fn max_steps_sends_a_final_request_without_tools() {
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let harness = Harness::new(ScriptedLlm::new(vec![
        calls(&[("c1", "read", "{}")]),
        calls(&[("c2", "read", "{\"x\":1}")]),
    ]));
    harness.send("go");
    let config = AgentConfig {
        max_steps: 2,
        ..AgentConfig::default()
    };
    let agent = agent(&harness, registry(vec![probe("read", true, &log)]), config);
    let outcome = agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    assert_eq!(outcome, TurnOutcome::StepLimit);
    let requests = harness.llm.requests();
    assert_eq!(requests.len(), 2);
    assert!(!requests[0].tools.is_empty());
    assert!(requests[1].tools.is_empty());
    assert!(
        user_texts(&requests[1].messages)
            .last()
            .unwrap()
            .contains("MAXIMUM STEPS REACHED")
    );
    assert!(MAX_STEPS_PROMPT.contains("Respond with text ONLY"));
    let results = results(&harness.events());
    assert_eq!(results[1].2, TOOLS_DISABLED);
    assert_eq!(log.lock().unwrap().len(), 2, "only the first call ran");
    assert_eq!(finished(&harness.events()).0, TurnOutcome::StepLimit);
}

#[tokio::test]
async fn repeated_identical_calls_get_a_reminder() {
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let harness = Harness::new(ScriptedLlm::new(vec![
        calls(&[("c1", "read", "{\"p\":1}")]),
        calls(&[("c2", "read", "{\"p\":1}")]),
        calls(&[("c3", "read", "{\"p\":1}")]),
        text("ok"),
    ]));
    harness.send("go");
    let agent = agent(
        &harness,
        registry(vec![probe("read", true, &log)]),
        AgentConfig::default(),
    );
    agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    let reminders: Vec<_> = harness
        .events()
        .into_iter()
        .filter(|event| matches!(&event.body, EventBody::Message { source: MessageSource::System, text } if text.contains("repeating the exact same tool call")))
        .collect();
    assert_eq!(reminders.len(), 1);
    let last = harness.llm.requests().pop().unwrap();
    assert!(
        user_texts(&last.messages)
            .last()
            .unwrap()
            .starts_with(SYSTEM_PREFIX)
    );
}

#[tokio::test]
async fn wrap_up_is_captured_and_ends_the_turn() {
    let harness = Harness::new(ScriptedLlm::new(vec![calls(&[(
        "c1",
        "wrap_up",
        "{\"recap\":\"Changed a.rs.\",\"actions\":[\"Run tests\"]}",
    )])]));
    harness.send("go");
    let agent = agent(&harness, ToolRegistry::new(), AgentConfig::default());
    let outcome = agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    assert_eq!(outcome, TurnOutcome::Completed);
    assert_eq!(harness.llm.requests().len(), 1);
    let (_, wrap_up, _) = finished(&harness.events());
    let wrap_up = wrap_up.unwrap();
    assert_eq!(wrap_up.recap, "Changed a.rs.");
    assert_eq!(wrap_up.actions, ["Run tests"]);
    assert_eq!(wrap_up.ask, None);
    // The call still has a result so history stays paired.
    assert_eq!(results(&harness.events())[0].1, ToolStatus::Ok);
}

#[tokio::test]
async fn question_tool_ends_the_turn() {
    let harness = Harness::new(ScriptedLlm::new(vec![calls(&[("c1", "question", "{}")])]));
    harness.send("go");
    let agent = agent(
        &harness,
        registry(vec![Arc::new(QuestionTool)]),
        AgentConfig::default(),
    );
    assert_eq!(
        agent
            .run_turn(&harness.session.id, CancellationToken::new())
            .await,
        TurnOutcome::Completed
    );
    assert_eq!(harness.llm.requests().len(), 1);
}

#[tokio::test]
async fn external_tools_are_offered_and_called() {
    let external = vec![ToolDescriptor {
        name: "browser_open".into(),
        description: "opens a page".into(),
        parameters: json!({"type": "object"}),
        read_only: true,
    }];
    let harness = Harness::with_window(
        ScriptedLlm::new(vec![
            calls(&[("c1", "browser_open", "{\"url\":\"x\"}")]),
            text("ok"),
        ]),
        200_000,
        8_000,
        external,
    );
    harness.send("go");
    let agent = agent(&harness, ToolRegistry::new(), AgentConfig::default());
    agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    assert!(
        harness.llm.requests()[0]
            .tools
            .iter()
            .any(|tool| tool.name == "browser_open")
    );
    assert_eq!(harness.external.calls.lock().unwrap().len(), 1);
    assert_eq!(results(&harness.events())[0].2, "external browser_open");
}

/// A picture from a client tool reaches a model that can see pictures, on the request after
/// the call; a text-only model is told there was one instead.
#[tokio::test]
async fn a_tool_picture_is_attached_for_models_that_see_pictures() {
    for (model, visible) in [("claude-sonnet-4-5", true), ("kimi-k2.6", false)] {
        let external = vec![ToolDescriptor {
            name: "chrome_screenshot".into(),
            description: "takes a screenshot".into(),
            parameters: json!({"type": "object"}),
            read_only: true,
        }];
        let harness = Harness::with_window(
            ScriptedLlm::new(vec![
                calls(&[("c1", "chrome_screenshot", "{}")]),
                text("seen"),
            ]),
            200_000,
            8_000,
            external,
        );
        harness
            .services
            .store
            .update_session(
                &harness.session.id,
                d1v_core::SessionPatch {
                    model: Some(model.into()),
                    ..Default::default()
                },
            )
            .unwrap();
        *harness.external.image.lock().unwrap() = Some(("QUJD".into(), "image/jpeg".into()));
        harness.send("look");
        let agent = agent(&harness, ToolRegistry::new(), AgentConfig::default());
        agent
            .run_turn(&harness.session.id, CancellationToken::new())
            .await;

        let requests = harness.llm.requests();
        let tool_result = requests[1]
            .messages
            .iter()
            .find_map(|message| match message {
                ChatMessage::Tool { content, image, .. } => Some((content.clone(), image.clone())),
                _ => None,
            })
            .expect("the second request carries the tool result");
        if visible {
            let image = tool_result.1.expect("picture attached");
            assert_eq!(
                (image.media_type.as_str(), image.data.as_str()),
                ("image/jpeg", "QUJD")
            );
            assert!(!tool_result.0.contains("cannot view"));
        } else {
            assert!(tool_result.1.is_none());
            assert!(tool_result.0.contains("cannot view pictures"));
        }
        // The log keeps the text only.
        assert!(
            results(&harness.events())[0]
                .2
                .contains("A picture came with this result")
        );
    }
}

#[tokio::test]
async fn repair_closes_orphan_tool_calls() {
    let harness = Harness::new(ScriptedLlm::new(vec![]));
    let id = harness.session.id.clone();
    let main = vec!["main".to_string()];
    harness
        .store
        .append_event(
            &id,
            &main,
            EventBody::ToolCall {
                turn_id: "t".into(),
                call_id: "c1".into(),
                name: "shell".into(),
                arguments: json!({}),
            },
        )
        .unwrap();
    let agent = agent(&harness, ToolRegistry::new(), AgentConfig::default());
    agent.repair_interrupted(&id).unwrap();
    agent.repair_interrupted(&id).unwrap();
    let results = results(&harness.events());
    assert_eq!(results.len(), 1, "repair is idempotent");
    assert_eq!(results[0].1, ToolStatus::Interrupted);
    assert_eq!(results[0].2, OUTCOME_UNKNOWN);
}

/// Seeds a long earlier conversation of plain user/assistant messages.
fn seed_history(harness: &Harness, exchanges: usize, chars: usize) {
    let main = vec!["main".to_string()];
    for index in 0..exchanges {
        harness
            .store
            .append_event(
                &harness.session.id,
                &main,
                EventBody::Message {
                    source: MessageSource::User,
                    text: format!("question {index} {}", "q".repeat(chars)),
                },
            )
            .unwrap();
        harness
            .store
            .append_event(
                &harness.session.id,
                &main,
                EventBody::AssistantText {
                    turn_id: "old".into(),
                    text: format!("answer {index} {}", "a".repeat(chars)),
                },
            )
            .unwrap();
    }
}

#[tokio::test]
async fn compaction_triggers_and_keeps_the_tool_list() {
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let harness = Harness::with_window(
        ScriptedLlm::new(vec![
            text("## Objective\n- keep going\n\n## Next Move\n1. answer"),
            text("answered"),
        ]),
        4_000,
        500,
        Vec::new(),
    );
    // 20 messages of ~1000 chars: ~5000 tokens, over the 3000-token ceiling.
    seed_history(&harness, 10, 1_000);
    harness.send("new question");
    let config = AgentConfig {
        keep_tokens: 600,
        ..AgentConfig::default()
    };
    let agent = agent(&harness, registry(vec![probe("read", true, &log)]), config);
    let outcome = agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    assert_eq!(outcome, TurnOutcome::Completed);

    let events = harness.events();
    let (through_seq, summary) = events
        .iter()
        .find_map(|event| match &event.body {
            EventBody::Compacted {
                through_seq,
                summary,
            } => Some((*through_seq, summary.clone())),
            _ => None,
        })
        .expect("compacted");
    assert!(summary.starts_with("## Objective"));
    assert!(through_seq > 0);

    let requests = harness.llm.requests();
    assert_eq!(requests.len(), 2);
    // The summary request asked for the template and kept the tools (cache prefix).
    assert!(
        user_texts(&requests[0].messages)
            .last()
            .unwrap()
            .contains("<template>")
    );
    assert!(requests[0].tools.iter().any(|tool| tool.name == "read"));
    // Regression: the request after compaction still carries the full tool list.
    let names: Vec<&str> = requests[1]
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert!(names.contains(&"read") && names.contains(&"subagent") && names.contains(&"wrap_up"));
    let users = user_texts(&requests[1].messages);
    assert!(users[0].contains("<compacted-summary>"));
    assert_eq!(users.last().unwrap(), "new question");
    assert!(users.len() < 11, "older messages were replaced");
    assert!(
        crate::compaction::estimate_messages(&requests[1].messages)
            < crate::compaction::estimate_messages(&requests[0].messages)
    );
}

#[tokio::test]
async fn overflow_compacts_and_retries_the_step() {
    let harness = Harness::new(ScriptedLlm::new(vec![
        Reply::Err(LlmError::ContextOverflow("prompt is too long".into())),
        text("## Objective\n- x"),
        text("answered"),
    ]));
    seed_history(&harness, 6, 2_000);
    harness.send("new question");
    let config = AgentConfig {
        keep_tokens: 600,
        ..AgentConfig::default()
    };
    let agent = agent(&harness, ToolRegistry::new(), config);
    let outcome = agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    assert_eq!(outcome, TurnOutcome::Completed);
    let requests = harness.llm.requests();
    assert_eq!(requests.len(), 3);
    // After an overflow the head is sent as a transcript, not as replayed messages.
    assert!(
        user_texts(&requests[1].messages)
            .iter()
            .any(|text| text.starts_with("Here is the conversation so far"))
    );
    assert!(
        harness
            .events()
            .iter()
            .any(|event| kind(event) == "compacted")
    );
    assert!(
        crate::compaction::estimate_messages(&requests[2].messages)
            < crate::compaction::estimate_messages(&requests[0].messages)
    );
}

#[tokio::test]
async fn overflow_without_anything_to_compact_fails() {
    let harness = Harness::new(ScriptedLlm::new(vec![Reply::Err(
        LlmError::ContextOverflow("prompt is too long".into()),
    )]));
    harness.send("only message");
    let agent = agent(&harness, ToolRegistry::new(), AgentConfig::default());
    assert_eq!(
        agent
            .run_turn(&harness.session.id, CancellationToken::new())
            .await,
        TurnOutcome::Failed
    );
    assert_eq!(harness.llm.requests().len(), 1);
}

#[tokio::test]
async fn foreground_subagent_returns_its_report() {
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let harness = Harness::new(ScriptedLlm::with_child(
        vec![
            calls(&[(
                "c1",
                "subagent",
                "{\"description\":\"Find x\",\"prompt\":\"find x in the code\",\"type\":\"explore\"}",
            )]),
            text("done"),
        ],
        vec![calls(&[("k1", "read", "{}")]), text("x is in a.rs")],
    ));
    harness.send("go");
    let tools = registry(vec![probe("read", true, &log), probe("shell", false, &log)]);
    let agent = agent(&harness, tools, AgentConfig::default());
    let outcome = agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    assert_eq!(outcome, TurnOutcome::Completed);

    let events = harness.events();
    let main_results = results(&harness.main_events());
    assert_eq!(main_results[0].1, ToolStatus::Ok);
    assert_eq!(main_results[0].2, "x is in a.rs");

    let child_path = vec!["main".to_string(), "explore#1".to_string()];
    let child_events: Vec<_> = events
        .iter()
        .filter(|event| event.agent_path == child_path)
        .collect();
    assert!(child_events.iter().any(|event| matches!(&event.body, EventBody::Message { text, .. } if text == "find x in the code")));
    assert!(child_events.iter().any(|event| kind(event) == "tool_call"));

    let registered = harness.tasks.registered.lock().unwrap().clone();
    assert_eq!(registered.len(), 1);
    let (info, task) = &registered[0];
    assert_eq!(task.title, "Find x");
    assert_eq!(task.origin.agent_path, child_path);
    assert_eq!(task.wake, Wake::None);
    assert_eq!(task.lifetime, Lifetime::Turn);
    let finished_tasks = harness.tasks.finished.lock().unwrap().clone();
    assert_eq!(
        finished_tasks,
        [(
            info.id.clone(),
            TaskState::Succeeded,
            "x is in a.rs".to_string()
        )]
    );

    // The explore child only saw read-only tools and no subagent/wrap_up.
    let requests = harness.llm.requests();
    let child_request = requests
        .iter()
        .find(|request| is_child_request(request))
        .unwrap();
    let names: Vec<&str> = child_request
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert_eq!(names, ["read"]);
    // The parent's history excludes the child's events.
    let last = requests.last().unwrap();
    assert!(
        !user_texts(&last.messages)
            .iter()
            .any(|text| text == "find x in the code")
    );
}

#[tokio::test]
async fn background_subagent_returns_immediately() {
    let harness = Harness::new(ScriptedLlm::with_child(
        vec![
            calls(&[(
                "c1",
                "subagent",
                "{\"description\":\"Bg\",\"prompt\":\"work\",\"type\":\"general\",\"background\":true}",
            )]),
            text("launched"),
        ],
        vec![text("background report")],
    ));
    harness.send("go");
    let agent = agent(&harness, ToolRegistry::new(), AgentConfig::default());
    let outcome = agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    assert_eq!(outcome, TurnOutcome::Completed);
    let main_results = results(&harness.main_events());
    assert!(main_results[0].2.contains("working in the background"));
    let registered = harness.tasks.registered.lock().unwrap().clone();
    let (info, task) = &registered[0];
    assert_eq!(task.wake, Wake::Origin);
    assert_eq!(task.lifetime, Lifetime::Session);
    assert!(main_results[0].2.contains(&info.id));
    // The report goes to the supervisor, which delivers it as a system note.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let finished = harness.tasks.finished.lock().unwrap().clone();
        if let Some(entry) = finished.first() {
            assert_eq!(
                entry,
                &(
                    info.id.clone(),
                    TaskState::Succeeded,
                    "background report".to_string()
                )
            );
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "subagent never finished"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn subagent_numbering_continues_per_session() {
    let harness = Harness::new(ScriptedLlm::new(vec![]));
    harness
        .store
        .append_event(
            &harness.session.id,
            &["main".to_string(), "plan#4".to_string()],
            EventBody::Error {
                message: "x".into(),
            },
        )
        .unwrap();
    let agent = agent(&harness, ToolRegistry::new(), AgentConfig::default());
    assert_eq!(agent.next_subagent_index(&harness.session.id), 5);
    assert_eq!(agent.next_subagent_index(&harness.session.id), 6);
}

#[tokio::test]
async fn content_filter_calls_are_not_executed() {
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let harness = Harness::new(ScriptedLlm::new(vec![with_finish(
        calls(&[("c1", "read", "{\"path\":\"a\"}")]),
        FinishReason::ContentFilter,
    )]));
    harness.send("go");
    let agent = agent(
        &harness,
        registry(vec![probe("read", true, &log)]),
        AgentConfig::default(),
    );
    let outcome = agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    assert_eq!(outcome, TurnOutcome::Failed);
    assert!(
        log.lock().unwrap().is_empty(),
        "unconfirmed calls never run"
    );
    let results = results(&harness.events());
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].1, ToolStatus::Error);
    assert!(results[0].2.starts_with(crate::agent::INCOMPLETE_ARGUMENTS));
}

#[tokio::test]
async fn bash_runs_as_shell_with_a_repair_note() {
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let harness = Harness::new(ScriptedLlm::new(vec![
        calls(&[("c1", "bash", "{\"command\":\"ls\"}")]),
        text("done"),
    ]));
    harness.send("go");
    let agent = agent(
        &harness,
        registry(vec![probe("shell", false, &log)]),
        AgentConfig::default(),
    );
    assert_eq!(
        agent
            .run_turn(&harness.session.id, CancellationToken::new())
            .await,
        TurnOutcome::Completed
    );
    assert_eq!(*log.lock().unwrap(), ["start:shell", "end:shell"]);
    let results = results(&harness.events());
    assert_eq!(results[0].1, ToolStatus::Ok);
    assert!(
        results[0].2.starts_with(
            "<tool-repair>There is no \"bash\" tool, so this ran as \"shell\". Call \"shell\" next time.</tool-repair>\nshell "
        ),
        "{}",
        results[0].2
    );
    // The model's own call stays in its history under the name it used.
    let replayed = harness.llm.requests()[1]
        .messages
        .iter()
        .find_map(|message| match message {
            ChatMessage::Assistant { tool_calls, .. } if !tool_calls.is_empty() => {
                Some(tool_calls[0].name.clone())
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(replayed, "bash");
}

#[tokio::test]
async fn bash_without_a_shell_tool_is_unknown() {
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let harness = Harness::new(ScriptedLlm::new(vec![
        calls(&[("c1", "bash", "{}")]),
        text("done"),
    ]));
    harness.send("go");
    let agent = agent(
        &harness,
        registry(vec![probe("read", true, &log)]),
        AgentConfig::default(),
    );
    agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    assert!(
        results(&harness.events())[0]
            .2
            .starts_with("unknown tool \"bash\"")
    );
}

#[tokio::test(start_paused = true)]
async fn timeouts_are_retried_at_most_three_times() {
    let timeout = || {
        Reply::Err(LlmError::Transport(
            "no data from the provider for 300 s".into(),
        ))
    };
    let harness = Harness::new(ScriptedLlm::new(vec![
        timeout(),
        timeout(),
        timeout(),
        timeout(),
        text("never reached"),
    ]));
    harness.send("go");
    let agent = agent(&harness, ToolRegistry::new(), AgentConfig::default());
    let outcome = agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    assert_eq!(outcome, TurnOutcome::Failed);
    assert_eq!(harness.llm.requests().len(), 4, "one try and three retries");
}

#[tokio::test(start_paused = true)]
async fn unreachable_provider_has_its_own_retry_budget() {
    let dns = || {
        Reply::Err(LlmError::Transport(
            "error sending request: dns error: failed to lookup address information".into(),
        ))
    };
    // More failures than the 10 general retries, then an answer.
    let mut script: Vec<Reply> = (0..12).map(|_| dns()).collect();
    script.push(text("back online"));
    let harness = Harness::new(ScriptedLlm::new(script));
    harness.send("go");
    let first = agent(&harness, ToolRegistry::new(), AgentConfig::default());
    let begin = tokio::time::Instant::now();
    let outcome = first
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    assert_eq!(outcome, TurnOutcome::Completed);
    assert_eq!(harness.llm.requests().len(), 13);
    // 2, 4, 8, 16 s, then 30 s (±20%) gaps: well past the 10 s cap of general retries.
    assert!(begin.elapsed() >= Duration::from_secs(200));

    // The window closes after an hour of failures.
    let script: Vec<Reply> = (0..200).map(|_| dns()).collect();
    let harness = Harness::new(ScriptedLlm::new(script));
    harness.send("go");
    let closing = agent(
        &harness,
        ToolRegistry::new(),
        AgentConfig {
            unreachable_window: Duration::from_secs(120),
            ..AgentConfig::default()
        },
    );
    let outcome = closing
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    assert_eq!(outcome, TurnOutcome::Failed);
    assert!(harness.llm.requests().len() < 20);
}

#[tokio::test]
async fn payload_too_large_compacts_and_retries_the_step() {
    let harness = Harness::new(ScriptedLlm::new(vec![
        Reply::Err(LlmError::Http {
            status: 413,
            body: "Request Entity Too Large".into(),
        }),
        text("## Objective\n- x"),
        text("answered"),
    ]));
    seed_history(&harness, 6, 2_000);
    harness.send("new question");
    let config = AgentConfig {
        keep_tokens: 600,
        ..AgentConfig::default()
    };
    let agent = agent(&harness, ToolRegistry::new(), config);
    let outcome = agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    assert_eq!(outcome, TurnOutcome::Completed);
    assert_eq!(harness.llm.requests().len(), 3);
    assert!(
        harness
            .events()
            .iter()
            .any(|event| kind(event) == "compacted")
    );
}

#[tokio::test]
async fn output_cap_uses_the_measured_size_of_the_last_reply() {
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let mut first = calls(&[("c1", "read", "{\"path\":\"a\"}")]);
    if let Reply::Ok { response, .. } = &mut first {
        response.usage = d1v_proto::Usage {
            input_tokens: 59_000,
            output_tokens: 1_000,
            cached_tokens: 0,
        };
    }
    let harness = Harness::with_window(
        ScriptedLlm::new(vec![first, text("done")]),
        100_000,
        64_000,
        Vec::new(),
    );
    harness.send("go");
    let agent = agent(
        &harness,
        registry(vec![probe("read", true, &log)]),
        AgentConfig::default(),
    );
    agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    let requests = harness.llm.requests();
    assert_eq!(requests.len(), 2);
    // floor(100k × 0.99) − 60k measured − the small estimate of the tool result.
    let cap = requests[1].max_output_tokens;
    assert!((38_900..39_000).contains(&cap), "{cap}");
}

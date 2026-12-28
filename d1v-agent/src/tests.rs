//! Turn-loop tests against scripted models and in-memory fakes.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use d1v_core::{
    CancellationToken, ChatMessage, EventLog, FinishReason, Inbox, LlmError, SessionPatch,
    SessionStore, Tool, ToolContext, ToolRegistry,
};
use d1v_proto::{
    EventBody, Lifetime, MessageSource, TaskKind, TaskState, ToolDescriptor, ToolStatus,
    TurnOutcome, Wake,
};
use serde_json::{Value, json};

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
            ChatMessage::User { text, .. } => Some(text.clone()),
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
        matches!(&events[0].body, EventBody::Message { source: MessageSource::User, text, .. } if text == "hi")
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
    assert_eq!(
        request.messages[2],
        ChatMessage::User {
            text: "hi".into(),
            images: Vec::new(),
        }
    );
    let names: Vec<&str> = request
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert!(names.contains(&"subagent") && names.contains(&"wrap_up"));
}

#[tokio::test]
async fn a_call_written_as_text_is_asked_for_again_once() {
    let written = "Let me look. {\"name\":\"shell\",\"arguments\":{\"command\":\"ls\"}}";
    let harness = Harness::new(ScriptedLlm::new(vec![text(written), text(written)]));
    harness.send("go");
    let log = Arc::new(Mutex::new(Vec::new()));
    let tools = registry(vec![probe("shell", false, &log)]);
    let agent = agent(&harness, tools, AgentConfig::default());
    agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;

    // One reminder, then the reply stands; the text itself never runs.
    let events = harness.main_events();
    assert_eq!(harness.llm.requests().len(), 2);
    assert!(results(&events).is_empty() && log.lock().unwrap().is_empty());
    assert_eq!(
        kinds(&events)
            .iter()
            .filter(|kind| **kind == "message")
            .count(),
        2
    );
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
        matches!(request.messages.last(), Some(ChatMessage::User { text, .. }) if text == "also do y")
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
        .filter(|event| matches!(&event.body, EventBody::Message { source: MessageSource::System, text, .. } if text.contains("repeating the exact same tool call")))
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

#[tokio::test]
async fn connect_browser_is_offered_only_while_no_browser_is_connected() {
    use std::sync::atomic::Ordering;

    let harness = Harness::new(ScriptedLlm::new(vec![
        calls(&[("c1", "connect_browser", "{}")]),
        text("please connect it"),
        text("ok"),
    ]));
    harness.external.no_browser.store(true, Ordering::SeqCst);
    let agent = agent(&harness, ToolRegistry::new(), AgentConfig::default());
    let offered = |request: usize| {
        harness.llm.requests()[request]
            .tools
            .iter()
            .any(|tool| tool.name == "connect_browser")
    };
    harness.send("go");
    agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    assert!(offered(0));
    let detail = harness
        .events()
        .into_iter()
        .find_map(|event| match event.body {
            EventBody::ToolResult { detail, .. } => detail,
            _ => None,
        });
    assert_eq!(detail, Some(json!({"connect_browser": true})));
    assert!(harness.external.calls.lock().unwrap().is_empty());

    harness.external.no_browser.store(false, Ordering::SeqCst);
    harness.send("it is connected");
    agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    assert!(!offered(2));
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
                    attachments: Vec::new(),
                    mentions: Vec::new(),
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

/// Waits until `count` subagent rounds have finished.
async fn finished_rounds(harness: &Harness, count: usize) -> Vec<(String, TaskState, String)> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let finished = harness.tasks.finished.lock().unwrap().clone();
        if finished.len() >= count {
            return finished;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "subagent never finished"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn subagents_run_in_the_background_and_report_in_an_envelope() {
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let harness = Harness::new(ScriptedLlm::with_child(
        vec![
            calls(&[(
                "c1",
                "subagent",
                // `background` is ignored: subagents always run in the background.
                "{\"description\":\"Find x\",\"prompt\":\"find x in the code\",\"type\":\"explore\",\"background\":false}",
            )]),
            text("started"),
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

    // The call returned at once with the id to follow up with.
    let main_results = results(&harness.main_events());
    assert_eq!(main_results[0].1, ToolStatus::Ok);
    assert!(
        main_results[0]
            .2
            .contains("Subagent explore#1 is working in the background")
    );
    assert!(main_results[0].2.contains("DO NOT sleep, poll"));
    assert!(main_results[0].2.contains("with id \"explore#1\""));

    let finished = finished_rounds(&harness, 1).await;
    let registered = harness.tasks.registered.lock().unwrap().clone();
    assert_eq!(registered.len(), 1);
    let (info, task) = &registered[0];
    let child_path = vec!["main".to_string(), "explore#1".to_string()];
    assert_eq!(task.title, "Find x");
    assert_eq!(task.kind, TaskKind::Subagent);
    assert_eq!(task.origin.agent_path, child_path);
    assert!(task.origin.turn_id.is_some());
    assert_eq!(task.wake, Wake::Origin);
    assert_eq!(task.lifetime, Lifetime::Session);
    assert!(main_results[0].2.contains(&info.id));
    let (task_id, state, note) = &finished[0];
    assert_eq!(task_id, &info.id);
    assert_eq!(*state, TaskState::Succeeded);
    assert_eq!(
        note,
        &format!(
            "<background-result kind=\"subagent\" id=\"explore#1\" task_id=\"{}\" state=\"completed\" description=\"Find x\">\nBackground subagent explore#1 finished and will do no further work unless you send it more.\n\nx is in a.rs\n</background-result>",
            info.id
        )
    );

    // The child's round had its own turn, ended after it; not the parent's turn.
    let events = harness.events();
    let parent_turn = task.origin.turn_id.clone().unwrap();
    let stopped = harness.tasks.stopped_turns.lock().unwrap().clone();
    assert!(stopped.iter().any(|(_, turn)| turn != &parent_turn));
    let child_events: Vec<_> = events
        .iter()
        .filter(|event| event.agent_path == child_path)
        .collect();
    assert!(child_events.iter().any(|event| matches!(&event.body, EventBody::Message { text, .. } if text == "find x in the code")));
    assert!(child_events.iter().any(|event| kind(event) == "tool_call"));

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
}

#[tokio::test]
async fn a_finished_subagent_takes_a_follow_up_by_id_with_its_context() {
    let harness = Harness::new(ScriptedLlm::with_child(
        vec![
            calls(&[(
                "c1",
                "subagent",
                "{\"description\":\"Find x\",\"prompt\":\"find x\",\"type\":\"explore\"}",
            )]),
            text("started"),
            calls(&[(
                "c2",
                "subagent",
                "{\"id\":\"explore#1\",\"prompt\":\"and y?\"}",
            )]),
            text("asked"),
        ],
        vec![text("x is in a.rs"), text("y is in b.rs")],
    ));
    harness.send("go");
    let agent = agent(&harness, ToolRegistry::new(), AgentConfig::default());
    agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    finished_rounds(&harness, 1).await;
    harness.send("more");
    agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    let finished = finished_rounds(&harness, 2).await;
    assert!(finished[1].2.contains("id=\"explore#1\""));
    assert!(finished[1].2.contains("y is in b.rs"));
    let main_results = results(&harness.main_events());
    assert!(main_results[1].2.contains("working on your follow-up"));
    // The second round saw the first round's exchange.
    let requests = harness.llm.requests();
    let second = requests
        .iter()
        .filter(|request| is_child_request(request))
        .nth(1)
        .unwrap();
    let texts = user_texts(&second.messages);
    assert!(texts.iter().any(|text| text.contains("find x")));
    assert!(texts.iter().any(|text| text.contains("and y?")));
    // An unknown id is refused.
    let refusal = agent
        .follow_up_for_tests(&harness.session.id, "plan#9", "hi")
        .await;
    assert!(refusal.output.contains("No subagent \"plan#9\""));
}

/// The user picks another model while a tool of the subagent is running.
struct SwitchModelTool(Arc<MemStore>);

#[async_trait::async_trait]
impl Tool for SwitchModelTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "switch".into(),
            description: "switch".into(),
            parameters: json!({"type":"object"}),
            read_only: true,
        }
    }

    async fn call(&self, ctx: &ToolContext, _: Value) -> d1v_core::ToolOutput {
        let patch = SessionPatch {
            model: Some("newer".into()),
            ..SessionPatch::default()
        };
        self.0.update_session(&ctx.session_id, patch).unwrap();
        d1v_core::ToolOutput::ok("switched")
    }
}

#[tokio::test]
async fn a_running_subagent_keeps_its_model_and_a_new_round_takes_the_current_one() {
    let harness = Harness::new(ScriptedLlm::with_child(
        vec![
            calls(&[(
                "c1",
                "subagent",
                "{\"description\":\"Find x\",\"prompt\":\"find x\"}",
            )]),
            text("started"),
            calls(&[(
                "c2",
                "subagent",
                "{\"id\":\"general#1\",\"prompt\":\"and y?\"}",
            )]),
            text("asked"),
        ],
        vec![calls(&[("s1", "switch", "{}")]), text("x"), text("y")],
    ));
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(SwitchModelTool(harness.store.clone())));
    let agent = agent(&harness, registry, AgentConfig::default());
    for (round, message) in ["go", "more"].into_iter().enumerate() {
        harness.send(message);
        agent
            .run_turn(&harness.session.id, CancellationToken::new())
            .await;
        finished_rounds(&harness, round + 1).await;
    }
    let models: Vec<String> = harness
        .llm
        .requests()
        .iter()
        .filter(|request| is_child_request(request))
        .map(|request| request.model.clone())
        .collect();
    let first = harness.session.model.clone();
    assert_eq!(models, [first.clone(), first, "newer".into()]);
}

#[tokio::test]
async fn a_running_subagent_queues_follow_ups_and_the_limit_is_per_session() {
    let harness = Harness::new(ScriptedLlm::new(vec![]));
    let config = AgentConfig {
        subagent_concurrency: 1,
        ..AgentConfig::default()
    };
    let agent = agent(&harness, ToolRegistry::new(), config);
    agent.pretend_running_subagent(&harness.session.id, "general#1", "task_a");
    // Another session's running subagent does not count here.
    agent.pretend_running_subagent("ses_other", "general#1", "task_b");

    let queued = agent
        .follow_up_for_tests(&harness.session.id, "task_a", "also check z")
        .await;
    assert!(queued.output.contains("still running"), "{}", queued.output);
    assert_eq!(
        agent.queued_follow_ups(&harness.session.id, "general#1"),
        ["also check z"]
    );

    let refused = agent
        .spawn_for_tests(&harness.session.id, "Another", "work")
        .await;
    assert!(refused.output.contains("Subagent limit reached: 1"));
    // The other session has one running too, but its own limit is separate.
    assert!(agent.limit_reached("ses_third").is_none());
    agent.pretend_running_subagent("ses_third", "explore#1", "task_c");
    assert!(agent.limit_reached("ses_third").is_some());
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

use d1v_core::{ChatResponse, ToolOutput};

// ---------------------------------------------------------------------------------------
// Approvals in a batch, cooperative stop, tool-started markers (spec 1.5, 1.6, 7.2)

/// Answers by call id and records the order in which calls asked.
struct OrderedApprover {
    answers: std::collections::HashMap<String, d1v_core::ApprovalAnswer>,
    asked: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl d1v_core::Approver for OrderedApprover {
    async fn request(
        &self,
        session: &str,
        turn: &str,
        path: &[String],
        approval: d1v_proto::Approval,
    ) -> d1v_proto::Decision {
        self.request_with_feedback(session, turn, path, approval)
            .await
            .decision
    }

    async fn request_with_feedback(
        &self,
        _session: &str,
        _turn: &str,
        _path: &[String],
        approval: d1v_proto::Approval,
    ) -> d1v_core::ApprovalAnswer {
        self.asked.lock().unwrap().push(approval.call_id.clone());
        self.answers
            .get(&approval.call_id)
            .cloned()
            .unwrap_or(d1v_core::ApprovalAnswer {
                decision: d1v_proto::Decision::AllowOnce,
                feedback: None,
            })
    }
}

/// Asks for approval (the call id is filled in by the loop), then works for `delay`
/// whatever the cancel says.
struct AskTool {
    name: &'static str,
    delay: Duration,
}

#[async_trait::async_trait]
impl Tool for AskTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: self.name.into(),
            description: "asks".into(),
            parameters: json!({"type": "object", "properties": {"n": {"type": "integer"}}}),
            read_only: true,
        }
    }

    async fn call(&self, ctx: &d1v_core::ToolContext, arguments: serde_json::Value) -> ToolOutput {
        let approval = d1v_proto::Approval {
            id: d1v_core::new_id("apr"),
            call_id: String::new(),
            tool: self.name.into(),
            summary: "ask".into(),
            subject: "ask".into(),
            diff: None,
            grant_pattern: None,
            local_only: false,
            unsandboxed: false,
        };
        let answer = ctx
            .services
            .approver
            .request_with_feedback(&ctx.session_id, &ctx.turn_id, &ctx.agent_path, approval)
            .await;
        match answer.decision {
            d1v_proto::Decision::AllowOnce | d1v_proto::Decision::AllowAlways => {
                tokio::time::sleep(self.delay).await;
                ToolOutput::ok(format!("ran {arguments}"))
            }
            _ => ToolOutput::denied(format!("rejected: {}", answer.feedback.unwrap_or_default())),
        }
    }
}

fn with_approver(harness: &Harness, approver: Arc<OrderedApprover>) -> d1v_core::Services {
    d1v_core::Services {
        approver,
        ..harness.services.clone()
    }
}

#[tokio::test]
async fn batch_approvals_go_in_model_order_and_a_plain_reject_ends_the_turn() {
    let harness = Harness::new(ScriptedLlm::new(vec![
        calls(&[
            ("c1", "ask", "{\"n\":\"1\"}"),
            ("c2", "ask", "{}"),
            ("c3", "ask", "{}"),
        ]),
        text("never asked"),
    ]));
    harness.send("go");
    let approver = Arc::new(OrderedApprover {
        answers: [(
            "c2".to_string(),
            d1v_core::ApprovalAnswer {
                decision: d1v_proto::Decision::Reject,
                feedback: None,
            },
        )]
        .into(),
        asked: Mutex::default(),
    });
    let tools = registry(vec![Arc::new(AskTool {
        name: "ask",
        delay: Duration::from_millis(100),
    })]);
    let agent = Agent::new(
        with_approver(&harness, approver.clone()),
        tools,
        AgentConfig::default(),
    );
    let outcome = agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    assert_eq!(outcome, TurnOutcome::Interrupted);
    // One at a time, in model order; c3 was never asked.
    assert_eq!(*approver.asked.lock().unwrap(), ["c1", "c2"]);
    assert_eq!(harness.llm.requests().len(), 1);
    let results = results(&harness.events());
    // c1 was approved and running: it settled within the grace period and was kept
    // (its argument repaired against the schema).
    assert_eq!(
        results[0],
        ("c1".into(), ToolStatus::Ok, "ran {\"n\":1}".into())
    );
    assert_eq!(results[1].1, ToolStatus::Denied);
    assert_eq!(results[1].2, crate::agent::DECLINED);
    assert_eq!(results[2].1, ToolStatus::Interrupted);
    // The logged call keeps what the model wrote.
    assert!(harness.events().iter().any(|event| matches!(
        &event.body,
        EventBody::ToolCall { call_id, arguments, .. } if call_id == "c1" && arguments["n"] == "1"
    )));
}

#[tokio::test]
async fn a_reject_with_feedback_is_the_users_instruction_and_the_turn_goes_on() {
    let harness = Harness::new(ScriptedLlm::new(vec![
        calls(&[("c1", "ask", "{}")]),
        text("ok, using make test"),
    ]));
    harness.send("go");
    let approver = Arc::new(OrderedApprover {
        answers: [(
            "c1".to_string(),
            d1v_core::ApprovalAnswer {
                decision: d1v_proto::Decision::Reject,
                feedback: Some("use make test instead".into()),
            },
        )]
        .into(),
        asked: Mutex::default(),
    });
    let tools = registry(vec![Arc::new(AskTool {
        name: "ask",
        delay: Duration::ZERO,
    })]);
    let agent = Agent::new(
        with_approver(&harness, approver),
        tools,
        AgentConfig::default(),
    );
    let outcome = agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    assert_eq!(outcome, TurnOutcome::Completed);
    assert_eq!(harness.llm.requests().len(), 2);
    let results = results(&harness.events());
    assert_eq!(results[0].1, ToolStatus::Denied);
    assert!(results[0].2.contains("use make test instead"));
}

#[tokio::test]
async fn started_tools_settle_after_a_cancel_and_are_marked_started() {
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let harness = Harness::new(ScriptedLlm::new(vec![calls(&[
        ("c1", "slow", "{}"),
        ("c2", "shell", "{}"),
    ])]));
    harness.send("go");
    let tools = registry(vec![
        Arc::new(ProbeTool {
            name: "slow".into(),
            read_only: true,
            log: log.clone(),
            delay: Duration::from_millis(150),
            barrier: None,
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
    tokio::time::sleep(Duration::from_millis(30)).await;
    cancel.cancel();
    let outcome = task.await.unwrap();
    assert_eq!(outcome, TurnOutcome::Interrupted);
    let events = harness.events();
    let results = results(&events);
    // The started call finished within the grace period: its result is kept.
    assert_eq!(results[0], ("c1".into(), ToolStatus::Ok, "slow {}".into()));
    assert_eq!(results[1].2, crate::history::NOT_DISPATCHED);
    let started: Vec<&str> = events
        .iter()
        .filter_map(|event| match &event.body {
            EventBody::ToolStarted { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(started, ["c1"]);
}

#[tokio::test]
async fn reasoning_is_logged_with_its_field_and_replay() {
    let reply = Reply::Ok {
        deltas: Vec::new(),
        response: ChatResponse {
            text: "answer".into(),
            reasoning: Some("thinking".into()),
            reasoning_meta: d1v_core::ReasoningMeta {
                field: Some("reasoning".into()),
                replay: Some(vec![json!({"type": "thinking", "signature": "s"})]),
            },
            tool_calls: Vec::new(),
            finish: FinishReason::Stop,
            usage: d1v_proto::Usage::default(),
        },
    };
    let harness = Harness::new(ScriptedLlm::new(vec![reply]));
    harness.send("go");
    let agent = agent(&harness, ToolRegistry::new(), AgentConfig::default());
    agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    assert!(harness.events().iter().any(|event| matches!(
        &event.body,
        EventBody::Reasoning { text, field, replay, .. }
            if text == "thinking"
                && field.as_deref() == Some("reasoning")
                && replay.as_ref().unwrap()[0]["signature"] == "s"
    )));
}

// ---------------------------------------------------------------------------------------
// Output cap, local pictures, retries (spec 3.11, 3.1, 6.3)

struct BigTool {
    lines: usize,
    image: Option<d1v_core::ImagePart>,
}

#[async_trait::async_trait]
impl Tool for BigTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "big".into(),
            description: "big".into(),
            parameters: json!({"type": "object"}),
            read_only: true,
        }
    }

    async fn call(
        &self,
        _ctx: &d1v_core::ToolContext,
        _arguments: serde_json::Value,
    ) -> ToolOutput {
        let text: Vec<String> = (1..=self.lines).map(|n| format!("line {n}")).collect();
        let output = ToolOutput::ok(text.join("\n"));
        match &self.image {
            Some(image) => output.with_image(image.clone()),
            None => output,
        }
    }
}

#[tokio::test]
async fn long_tool_output_is_capped_and_saved() {
    let dir = tempfile::tempdir().unwrap();
    let harness = Harness::new(ScriptedLlm::new(vec![
        calls(&[("c1", "big", "{}")]),
        text("done"),
    ]));
    harness.send("go");
    let config = AgentConfig {
        tool_output_dir: Some(dir.path().to_path_buf()),
        ..AgentConfig::default()
    };
    let tools = registry(vec![Arc::new(BigTool {
        lines: 3_000,
        image: None,
    })]);
    let agent = agent(&harness, tools, config);
    agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    let output = results(&harness.events())[0].2.clone();
    assert!(output.starts_with("line 1\n"));
    assert!(output.contains("line 2000\n[showing lines 1-2000 of 3000; full output saved to "));
    assert!(!output.contains("line 2001"));
    let file = output
        .rsplit("full output saved to ")
        .next()
        .unwrap()
        .trim_end_matches(']');
    let saved = std::fs::read_to_string(file).unwrap();
    assert!(saved.ends_with("line 3000"));
}

#[test]
fn the_head_is_cut_by_bytes_on_a_character_boundary() {
    let text = "ab\ncdé€\nxyz";
    // 7 bytes: "ab\n" (3) + 4 of "cdé€" ("cdé" is 4 bytes).
    let (head, shown, total, cut) = crate::agent::head_of_for_tests(text, 100, 7).unwrap();
    assert_eq!((head, shown, total, cut), ("ab\ncdé", 2, 3, true));
    assert!(crate::agent::head_of_for_tests("short", 10, 100).is_none());
    let (head, shown, _, cut) = crate::agent::head_of_for_tests("a\nb\nc", 2, 100).unwrap();
    assert_eq!((head, shown, cut), ("a\nb", 2, false));
}

#[tokio::test]
async fn a_local_tool_picture_is_attached_like_a_client_one() {
    let harness = Harness::new(ScriptedLlm::new(vec![
        calls(&[("c1", "big", "{}")]),
        text("seen"),
    ]));
    harness
        .services
        .store
        .update_session(
            &harness.session.id,
            d1v_core::SessionPatch {
                model: Some("claude-sonnet-4-5".into()),
                ..Default::default()
            },
        )
        .unwrap();
    harness.send("look");
    let tools = registry(vec![Arc::new(BigTool {
        lines: 1,
        image: Some(d1v_core::ImagePart {
            media_type: "application/pdf".into(),
            data: "JVBERg==".into(),
        }),
    })]);
    let agent = agent(&harness, tools, AgentConfig::default());
    agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    let requests = harness.llm.requests();
    let image = requests[1]
        .messages
        .iter()
        .find_map(|message| match message {
            ChatMessage::Tool { image, .. } => image.clone(),
            _ => None,
        })
        .expect("attached");
    assert!(image.is_pdf());
    assert!(
        results(&harness.events())[0]
            .2
            .contains("A PDF came with this result")
    );
}

#[tokio::test(start_paused = true)]
async fn empty_replies_are_retried_within_the_retry_budget() {
    let empty = || text("");
    let harness = Harness::new(ScriptedLlm::new(vec![empty(), empty(), text("finally")]));
    harness.send("go");
    let agent = agent(&harness, ToolRegistry::new(), AgentConfig::default());
    let outcome = agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    assert_eq!(outcome, TurnOutcome::Completed);
    assert_eq!(harness.llm.requests().len(), 3);

    // With the budget spent, the empty reply stands.
    let harness = Harness::new(ScriptedLlm::new(vec![empty(), empty(), text("unused")]));
    harness.send("go");
    let config = AgentConfig {
        max_retries: 1,
        ..AgentConfig::default()
    };
    let retrying = Agent::new(harness.services.clone(), ToolRegistry::new(), config);
    retrying
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    assert_eq!(harness.llm.requests().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn retry_after_is_honoured_on_server_errors() {
    let harness = Harness::new(ScriptedLlm::new(vec![
        Reply::Err(LlmError::ServerBusy {
            status: 503,
            body: "busy".into(),
            retry_after_ms: 20_000,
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
    assert!(begin.elapsed() >= Duration::from_secs(20));
}

#[tokio::test]
async fn a_session_message_runs_a_turn_in_its_envelope_and_tells_watchers_when_idle() {
    use d1v_core::NewSession;

    let harness = Harness::new(ScriptedLlm::new(vec![text("On it.")]));
    let watcher = harness
        .store
        .create_session(NewSession {
            title: "Lead".into(),
            cwd: "/work/lead".into(),
            model: "m".into(),
            ..NewSession::default()
        })
        .unwrap();
    let agent = agent(&harness, ToolRegistry::new(), AgentConfig::default());
    // The watcher asked to be told; then its message arrives in this session.
    let ctx = d1v_core::ToolContext {
        session_id: watcher.id.clone(),
        turn_id: "turn_w".into(),
        agent_path: vec!["main".into()],
        cwd: std::env::temp_dir(),
        preset: d1v_proto::PermissionPreset::Ask,
        may_write: true,
        cancel: CancellationToken::new(),
        services: harness.services.clone(),
    };
    let send = agent.tools_for_tests().get("session_send").unwrap();
    let output = send
        .call(
            &ctx,
            json!({"to": harness.session.id, "message": "check the tests", "notify_when_idle": true}),
        )
        .await;
    assert_eq!(output.status, ToolStatus::Ok, "{}", output.output);

    let outcome = agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    assert_eq!(outcome, TurnOutcome::Completed);
    let request = &harness.llm.requests()[0];
    assert_eq!(
        user_texts(&request.messages),
        [format!(
            "<session-message from=\"{}\" from-title=\"Lead\">\ncheck the tests\n</session-message>",
            watcher.id
        )]
    );
    let names: Vec<&str> = request
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    // The session tools are deferred: named in the prompt, defined once looked up.
    assert!(names.contains(&"more_tools"));
    assert!(!names.contains(&"session_send"));
    let system = match &request.messages[0] {
        ChatMessage::System { text } => text.clone(),
        other => panic!("{other:?}"),
    };
    assert!(system.contains("# Other sessions"));

    // The turn ended: the watcher got its one notice.
    let inbox = harness.store.take_inbox(&watcher.id, false).unwrap();
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].source, MessageSource::System);
    assert!(
        inbox[0].text.starts_with(&format!(
            "<session-idle session=\"{}\" title=\"test\" state=\"idle\" outcome=\"completed\">",
            harness.session.id
        )),
        "{}",
        inbox[0].text
    );
    // Archiving later tells nobody: the subscription was one-shot.
    agent.session_archived(&harness.session.id);
    assert!(
        harness
            .store
            .take_inbox(&watcher.id, false)
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn subagents_do_not_get_the_session_bus() {
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let harness = Harness::new(ScriptedLlm::with_child(
        vec![
            calls(&[(
                "c1",
                "subagent",
                "{\"description\":\"Do x\",\"prompt\":\"do x\",\"type\":\"general\"}",
            )]),
            text("started"),
        ],
        vec![text("done")],
    ));
    harness.send("go");
    let tools = registry(vec![probe("read", true, &log)]);
    let agent = agent(&harness, tools, AgentConfig::default());
    agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    finished_rounds(&harness, 1).await;
    let requests = harness.llm.requests();
    let child = requests
        .iter()
        .find(|request| is_child_request(request))
        .unwrap();
    let names: Vec<&str> = child.tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(names, ["read"]);
    let system = match &child.messages[0] {
        ChatMessage::System { text } => text.clone(),
        other => panic!("{other:?}"),
    };
    assert!(!system.contains("# Other sessions"));
}

// ---------------------------------------------------------------------------------------
// Composer: attachments, side sessions, manual compaction

fn set_model(harness: &Harness, session_id: &str, model: &str) {
    harness
        .services
        .store
        .update_session(
            session_id,
            d1v_core::SessionPatch {
                model: Some(model.into()),
                ..Default::default()
            },
        )
        .unwrap();
}

#[tokio::test]
async fn a_user_attachment_reaches_the_model_as_a_native_part() {
    use d1v_proto::{Attachment, AttachmentKind, Mention, SessionState};
    let harness = Harness::new(ScriptedLlm::new(vec![text("a cat"), text("ok")]));
    set_model(&harness, &harness.session.id, "claude-sonnet-4-5");
    let dir = tempfile::tempdir().unwrap();
    let png = dir.path().join("ab12.png");
    std::fs::write(&png, b"\x89PNG\r\n\x1a\nrest").unwrap();
    let attachments = vec![
        Attachment {
            path: png.display().to_string(),
            name: "shot.png".into(),
            mime: Some("image/png".into()),
            kind: AttachmentKind::Image,
            size: Some(12),
        },
        Attachment {
            path: "/data/table.csv".into(),
            name: "table.csv".into(),
            mime: None,
            kind: AttachmentKind::File,
            size: Some(40),
        },
    ];
    let mentions = vec![
        Mention::File {
            path: "src/a.rs".into(),
            resolved_path: Some("/p/src/a.rs".into()),
            exists: Some(false),
        },
        Mention::Session {
            session_id: "ses_helper".into(),
            title: Some("Helper".into()),
            state: Some(SessionState::Idle),
        },
    ];
    harness
        .store
        .push_inbox_with(
            &harness.session.id,
            MessageSource::User,
            "what is this?",
            d1v_proto::Delivery::Queue,
            d1v_core::MessageExtras {
                target: None,
                attachments: attachments.clone(),
                mentions: mentions.clone(),
            },
        )
        .unwrap();
    let agent = agent(&harness, ToolRegistry::new(), AgentConfig::default());
    agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;

    // The event carries what clients render.
    let message = harness
        .events()
        .into_iter()
        .find_map(|event| match event.body {
            EventBody::Message {
                text,
                attachments,
                mentions,
                ..
            } => Some((text, attachments, mentions)),
            _ => None,
        })
        .unwrap();
    assert_eq!(message.0, "what is this?");
    assert_eq!(message.1, attachments);
    assert_eq!(message.2, mentions);

    // The model got the picture as a part, and the blocks in the text.
    let request = &harness.llm.requests()[0];
    let (text, images) = request
        .messages
        .iter()
        .find_map(|message| match message {
            ChatMessage::User { text, images } => Some((text.clone(), images.clone())),
            _ => None,
        })
        .unwrap();
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].media_type, "image/png");
    assert_eq!(images[0].data, d1v_core::base64(b"\x89PNG\r\n\x1a\nrest"));
    assert!(
        text.starts_with("what is this?\n\n<attached-files>\n"),
        "{text}"
    );
    assert!(text.contains(&format!(
        "- {} \"shot.png\" (12 bytes; attached below as a picture)",
        png.display()
    )));
    assert!(text.contains("- /data/table.csv (40 bytes; read it with your tools if you need it)"));
    assert!(text.contains(
        "<mentions>\n- file /p/src/a.rs (does not exist)\n- session ses_helper \"Helper\" (idle)"
    ));
    assert!(text.contains("`session_read`"));

    // A model that cannot see pictures gets a note instead, on every later request.
    set_model(&harness, &harness.session.id, "test-model");
    harness.send("and now?");
    agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    let request = &harness.llm.requests()[1];
    let first = request
        .messages
        .iter()
        .find_map(|message| match message {
            ChatMessage::User { text, images } if text.starts_with("what is this?") => {
                Some((text.clone(), images.len()))
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(first.1, 0);
    assert!(
        first
            .0
            .contains("shot.png is attached, but the current model cannot read pictures")
    );
}

#[tokio::test]
async fn a_side_session_gets_no_subagent_or_session_bus_tools() {
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let harness = Harness::new(ScriptedLlm::new(vec![text("main"), text("side")]));
    let side = harness
        .store
        .create_session(d1v_core::NewSession {
            title: "why?".into(),
            cwd: harness.session.cwd.clone(),
            model: "test-model".into(),
            side_of: Some(harness.session.id.clone()),
            preset: d1v_proto::PermissionPreset::ReadOnly,
            ..Default::default()
        })
        .unwrap();
    let agent = agent(
        &harness,
        registry(vec![probe("read", true, &log)]),
        AgentConfig::default(),
    );
    harness.send("hi");
    agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    harness
        .store
        .push_inbox(
            &side.id,
            MessageSource::User,
            "why?",
            d1v_proto::Delivery::Queue,
        )
        .unwrap();
    agent.run_turn(&side.id, CancellationToken::new()).await;
    let requests = harness.llm.requests();
    let names = |index: usize| -> Vec<String> {
        requests[index]
            .tools
            .iter()
            .map(|tool| tool.name.clone())
            .collect()
    };
    let main = names(0);
    for tool in ["subagent", "more_tools"] {
        assert!(main.iter().any(|name| name == tool), "{main:?}");
    }
    for tool in ["sessions_list", "session_send", "session_read"] {
        assert!(!main.iter().any(|name| name == tool), "{main:?}");
    }
    let side_tools = names(1);
    assert!(!main.iter().any(|n| n == "send_to_parent"));
    assert!(side_tools.iter().any(|n| n == "send_to_parent"));
    let lent = agent.lent_tools(&side);
    assert!(lent.iter().any(|t| t.name == "send_to_parent"));
    assert!(
        !agent
            .lent_tools(&harness.session)
            .iter()
            .any(|t| t.name == "send_to_parent")
    );
    for tool in [
        "subagent",
        "sessions_list",
        "session_send",
        "session_read",
        "task_start",
    ] {
        assert!(!lent.iter().any(|t| t.name == tool));
    }
    assert!(side_tools.iter().any(|name| name == "read"));
    for tool in ["subagent", "sessions_list", "session_send", "session_read"] {
        assert!(
            !side_tools.iter().any(|name| name == tool),
            "{side_tools:?}"
        );
    }
}

#[tokio::test]
async fn a_deferred_tool_is_offered_after_more_tools_looked_it_up() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let harness = Harness::new(ScriptedLlm::new(vec![
        calls(&[("c1", "more_tools", r#"{"names":["task_stop"]}"#)]),
        calls(&[("c2", "task_stop", "{}")]),
        text("done"),
    ]));
    let agent = agent(
        &harness,
        registry(vec![
            probe("read", true, &log),
            probe("task_stop", false, &log),
        ]),
        AgentConfig::default(),
    );
    harness.send("stop it");
    agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    let requests = harness.llm.requests();
    let names = |index: usize| -> Vec<String> {
        requests[index]
            .tools
            .iter()
            .map(|tool| tool.name.clone())
            .collect()
    };
    assert_eq!(names(0), ["more_tools", "read", "subagent", "wrap_up"]);
    assert_eq!(
        names(1),
        ["more_tools", "read", "subagent", "task_stop", "wrap_up"]
    );
    let result = requests[1]
        .messages
        .iter()
        .find_map(|message| match message {
            ChatMessage::Tool { content, .. } => Some(content.clone()),
            _ => None,
        })
        .unwrap();
    assert!(result.contains("task_stop"), "{result}");
    // The deferred tool ran.
    assert_eq!(
        log.lock()
            .unwrap()
            .iter()
            .filter(|name| name.as_str() == "start:task_stop")
            .count(),
        1
    );
}

#[tokio::test]
async fn compact_now_summarises_and_refuses_when_there_is_nothing() {
    let summary = "## Objective\n- understand the parser\n\n## Requirements\n- (none)";
    let harness = Harness::new(ScriptedLlm::new(vec![
        text(&"first answer ".repeat(200)),
        text("second answer"),
        text(summary),
    ]));
    let agent = agent(&harness, ToolRegistry::new(), AgentConfig::default());
    // Nothing logged yet.
    assert!(
        !agent
            .compact_now(&harness.session.id, CancellationToken::new())
            .await
            .unwrap()
    );
    harness.send(&"explain the parser in detail ".repeat(100));
    agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    harness.send("and the lexer?");
    agent
        .run_turn(&harness.session.id, CancellationToken::new())
        .await;
    assert!(
        agent
            .compact_now(&harness.session.id, CancellationToken::new())
            .await
            .unwrap()
    );
    let compacted = harness
        .main_events()
        .into_iter()
        .find_map(|event| match event.body {
            EventBody::Compacted { summary, .. } => Some(summary),
            _ => None,
        })
        .expect("a Compacted event");
    assert!(compacted.starts_with("## Objective"));
    // The summary request used the real conversation, not a transcript.
    let request = harness.llm.requests().last().unwrap().clone();
    assert!(request.messages.iter().any(|message| matches!(message,
        ChatMessage::User { text, .. } if text.starts_with("explain the parser"))));
}

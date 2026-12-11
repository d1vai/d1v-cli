//! Full turns over the Responses and Anthropic Messages protocols: the daemon over its
//! socket, a scripted model behind a local HTTP server, and a shell tool call. No network.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use d1v_core::Paths;
use d1v_daemon::{Daemon, DaemonConfig};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, UnixStream, unix::OwnedWriteHalf},
    sync::mpsc,
};

/// One request the fake model received.
#[derive(Debug, Clone)]
struct Seen {
    /// `POST /v1/responses HTTP/1.1`
    line: String,
    head: String,
    body: Value,
}

struct FakeModel {
    port: u16,
    requests: Arc<Mutex<Vec<Seen>>>,
}

fn ok_sse(body: &str) -> String {
    format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}")
}

/// Named SSE events, the way both protocols send them.
fn events(events: &[Value]) -> String {
    events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect()
}

/// Answers each request with the next scripted HTTP reply.
async fn fake_model(replies: Vec<String>) -> FakeModel {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    tokio::spawn(async move {
        let mut replies = replies.into_iter();
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut buffer = Vec::new();
            let (head, body) = loop {
                let mut chunk = [0u8; 8192];
                let n = stream.read(&mut chunk).await.unwrap_or(0);
                if n == 0 {
                    break (String::new(), Vec::new());
                }
                buffer.extend_from_slice(&chunk[..n]);
                let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") else {
                    continue;
                };
                let head = String::from_utf8_lossy(&buffer[..end]).to_string();
                let length: usize = head
                    .to_lowercase()
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .and_then(|value| value.trim().parse().ok())
                    .unwrap_or(0);
                if buffer.len() >= end + 4 + length {
                    break (head, buffer[end + 4..end + 4 + length].to_vec());
                }
            };
            seen.lock().unwrap().push(Seen {
                line: head.lines().next().unwrap_or_default().to_string(),
                head: head.to_lowercase(),
                body: serde_json::from_slice(&body).unwrap_or(Value::Null),
            });
            let reply = replies.next().unwrap_or_else(|| {
                "HTTP/1.1 500 Script Exhausted\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    .into()
            });
            let _ = stream.write_all(reply.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });
    FakeModel { port, requests }
}

struct Client {
    write: OwnedWriteHalf,
    responses: mpsc::UnboundedReceiver<Value>,
    notes: mpsc::UnboundedReceiver<Value>,
    next_id: u64,
}

impl Client {
    async fn connect(socket: &Path) -> Self {
        let stream = UnixStream::connect(socket).await.unwrap();
        let (read, write) = stream.into_split();
        let (response_tx, responses) = mpsc::unbounded_channel();
        let (note_tx, notes) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let frame: Value = serde_json::from_str(&line).unwrap();
                if frame.get("method").is_some() {
                    let _ = note_tx.send(frame);
                } else {
                    let _ = response_tx.send(frame);
                }
            }
        });
        let mut client = Self {
            write,
            responses,
            notes,
            next_id: 1,
        };
        client
            .call(
                "hello",
                json!({"protocol": 1, "client": "test", "client_version": "0"}),
            )
            .await
            .unwrap();
        client
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value, Value> {
        let id = self.next_id;
        self.next_id += 1;
        let line = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string();
        self.write
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
        let frame = tokio::time::timeout(Duration::from_secs(10), self.responses.recv())
            .await
            .expect("response in time")
            .expect("connection open");
        assert_eq!(frame["id"], id);
        match frame.get("error") {
            Some(error) if !error.is_null() => Err(error.clone()),
            _ => Ok(frame["result"].clone()),
        }
    }

    /// The next `event` notification of the given type, skipping everything else.
    async fn event(&mut self, kind: &str) -> Value {
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(20), self.notes.recv())
                .await
                .unwrap_or_else(|_| panic!("no {kind} event in time"))
                .expect("connection open");
            if frame["method"] == "event" && frame["params"]["type"] == kind {
                return frame["params"].clone();
            }
        }
    }
}

struct Fixture {
    daemon: Daemon,
    client: Client,
    model: FakeModel,
    project: PathBuf,
    _home: tempfile::TempDir,
    _project: tempfile::TempDir,
}

/// A daemon whose default profile is `protocol: auto` at `{fake}{path}` serving `model`.
async fn fixture(path: &str, model_id: &str, replies: Vec<String>) -> Fixture {
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let model = fake_model(replies).await;
    std::fs::write(
        home.path().join("providers.json"),
        json!({"default":"fake","profiles":[{"id":"fake","name":"Fake",
            "base_url": format!("http://127.0.0.1:{}{path}", model.port),
            "api_key":"k","models":[model_id]}]})
        .to_string(),
    )
    .unwrap();
    let config = DaemonConfig {
        paths: Paths::new(home.path()),
        default_model: model_id.into(),
        ..DaemonConfig::default()
    };
    let daemon = Daemon::start(config).await.unwrap();
    let client = Client::connect(&daemon.paths.socket()).await;
    let project_path = project.path().canonicalize().unwrap();
    Fixture {
        daemon,
        client,
        model,
        project: project_path,
        _home: home,
        _project: project,
    }
}

/// Starts a turn asking to write a file, approves the shell call, and waits for the end.
async fn run_shell_turn(fx: &mut Fixture) {
    let session = fx
        .client
        .call(
            "sessions.create",
            json!({"cwd": fx.project, "title": "Protocol test"}),
        )
        .await
        .unwrap();
    let id = session["id"].as_str().unwrap().to_string();
    fx.client
        .call("events.subscribe", json!({"session_id": id}))
        .await
        .unwrap();
    fx.client
        .call(
            "sessions.send",
            json!({"session_id": id, "text": "write the file"}),
        )
        .await
        .unwrap();
    let call = fx.client.event("tool_call").await;
    assert_eq!(call["name"], "shell");
    let asked = fx.client.event("approval_requested").await;
    fx.client
        .call(
            "approvals.respond",
            json!({"session_id": id, "approval_id": asked["approval"]["id"], "decision": "allow_once"}),
        )
        .await
        .unwrap();
    let result = fx.client.event("tool_result").await;
    assert_eq!(result["status"], "ok", "{result}");
    let finished = fx.client.event("turn_finished").await;
    assert_eq!(finished["outcome"], "completed", "{finished}");
    assert_eq!(
        std::fs::read_to_string(fx.project.join("out.txt"))
            .unwrap()
            .trim(),
        "hello"
    );
}

const COMMAND: &str = "echo hello > out.txt";

fn responses_completed() -> Value {
    json!({"type":"response.completed","response":{"status":"completed",
           "usage":{"input_tokens":50,"input_tokens_details":{"cached_tokens":40},"output_tokens":5}}})
}

fn encrypted_reasoning() -> Value {
    json!({"id":"rs_1","type":"reasoning","summary":[{"type":"summary_text","text":"Use the shell."}],
           "encrypted_content":"gAAAA-opaque"})
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_over_the_responses_api() {
    let arguments = json!({ "command": COMMAND }).to_string();
    let call = json!({"id":"fc_1","type":"function_call","status":"completed",
                      "call_id":"call_1","name":"shell","arguments":arguments});
    let tool_turn = events(&[
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"rs_1","type":"reasoning","summary":[]}}),
        json!({"type":"response.reasoning_summary_text.delta","output_index":0,"summary_index":0,"delta":"Use the shell."}),
        json!({"type":"response.output_item.done","output_index":0,"item":encrypted_reasoning()}),
        json!({"type":"response.output_item.added","output_index":1,
               "item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"shell","arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":&arguments[..10]}),
        json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":&arguments[10..]}),
        json!({"type":"response.output_item.done","output_index":1,"item":call}),
        responses_completed(),
    ]);
    let final_turn = events(&[
        json!({"type":"response.output_text.delta","output_index":0,"delta":"Wrote out.txt."}),
        responses_completed(),
    ]);
    // `auto` picks Responses for a gpt-5 model on an OpenAI-style base URL.
    let mut fx = fixture(
        "/v1",
        "gpt-5.1-codex",
        vec![ok_sse(&tool_turn), ok_sse(&final_turn)],
    )
    .await;
    run_shell_turn(&mut fx).await;

    let requests = fx.model.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(request.line, "POST /v1/responses HTTP/1.1");
        assert!(request.head.contains("authorization: bearer k"));
        assert_eq!(request.body["store"], json!(false));
        assert_eq!(request.body["model"], json!("gpt-5.1-codex"));
    }
    assert!(requests[0].body["instructions"].as_str().is_some());
    assert!(
        requests[0].body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "shell" && tool["type"] == "function")
    );
    // The second request replays the encrypted reasoning and the call unchanged, then
    // carries the tool output.
    let input = requests[1].body["input"].as_array().unwrap();
    let tail = &input[input.len() - 3..];
    assert_eq!(tail[0], encrypted_reasoning());
    assert_eq!(tail[1], call);
    assert_eq!(tail[2]["type"], "function_call_output");
    assert_eq!(tail[2]["call_id"], "call_1");
    fx.daemon.shutdown(true).await;
}

fn anthropic_stop(reason: &str) -> [Value; 2] {
    [
        json!({"type":"message_delta","delta":{"stop_reason":reason},"usage":{"output_tokens":7}}),
        json!({"type":"message_stop"}),
    ]
}

fn anthropic_start() -> Value {
    json!({"type":"message_start","message":{"id":"msg","type":"message","role":"assistant","content":[],
           "usage":{"input_tokens":10,"cache_creation_input_tokens":0,"cache_read_input_tokens":90,"output_tokens":1}}})
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_over_the_anthropic_messages_api() {
    let arguments = json!({ "command": COMMAND }).to_string();
    let mut tool_turn = vec![
        anthropic_start(),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Use the shell."}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig=="}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"shell","input":{}}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":&arguments[..7]}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":&arguments[7..]}}),
        json!({"type":"content_block_stop","index":1}),
    ];
    tool_turn.extend(anthropic_stop("tool_use"));
    let mut final_turn = vec![
        anthropic_start(),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Wrote out.txt."}}),
        json!({"type":"content_block_stop","index":0}),
    ];
    final_turn.extend(anthropic_stop("end_turn"));
    // `auto` picks Anthropic for a base URL ending in /anthropic.
    let mut fx = fixture(
        "/anthropic",
        "claude-test",
        vec![ok_sse(&events(&tool_turn)), ok_sse(&events(&final_turn))],
    )
    .await;
    run_shell_turn(&mut fx).await;

    let requests = fx.model.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(request.line, "POST /anthropic/v1/messages HTTP/1.1");
        assert!(request.head.contains("x-api-key: k"));
        assert!(request.head.contains("anthropic-version: "));
        let system = request.body["system"].as_array().unwrap();
        assert_eq!(
            system.last().unwrap()["cache_control"],
            json!({"type":"ephemeral"})
        );
    }
    let messages = requests[1].body["messages"].as_array().unwrap();
    let assistant = &messages[messages.len() - 2];
    assert_eq!(
        assistant,
        &json!({"role":"assistant","content":[
            {"type":"thinking","thinking":"Use the shell.","signature":"sig=="},
            {"type":"tool_use","id":"toolu_1","name":"shell","input":{"command":COMMAND}},
        ]})
    );
    let results = &messages[messages.len() - 1];
    assert_eq!(results["role"], "user");
    assert_eq!(results["content"][0]["type"], "tool_result");
    assert_eq!(results["content"][0]["tool_use_id"], "toolu_1");
    assert_eq!(
        results["content"].as_array().unwrap().last().unwrap()["cache_control"],
        json!({"type":"ephemeral"})
    );
    fx.daemon.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_gateway_without_responses_falls_back_to_chat_completions() {
    let chat = |chunks: &[Value]| {
        let mut body: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
        body.push_str("data: [DONE]\n\n");
        ok_sse(&body)
    };
    let not_found = "HTTP/1.1 404 Not Found\r\ncontent-type: application/json\r\ncontent-length: 46\r\nconnection: close\r\n\r\n{\"error\":{\"message\":\"Invalid URL (POST /v1)\"}}".to_string();
    let mut fx = fixture(
        "/v1",
        "gpt-5",
        vec![
            not_found,
            chat(&[
                json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function",
                       "function":{"name":"shell","arguments":json!({"command":COMMAND}).to_string()}}]}}]}),
                json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
            ]),
            chat(&[
                json!({"choices":[{"index":0,"delta":{"content":"Wrote out.txt."},"finish_reason":"stop"}]}),
            ]),
        ],
    )
    .await;
    run_shell_turn(&mut fx).await;
    let lines: Vec<String> = fx
        .model
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|seen| seen.line.clone())
        .collect();
    assert_eq!(
        lines,
        vec![
            "POST /v1/responses HTTP/1.1",
            "POST /v1/chat/completions HTTP/1.1",
            "POST /v1/chat/completions HTTP/1.1",
        ]
    );
    fx.daemon.shutdown(true).await;
}

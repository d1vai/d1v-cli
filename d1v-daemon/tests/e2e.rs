//! The whole daemon over its socket, with a scripted model behind a local HTTP server.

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
    net::TcpListener,
    sync::mpsc,
};

/// Answers a title request (recognised by its system prompt) from its body.
type TitleReply = Arc<dyn Fn(&Value) -> String + Send + Sync>;

/// A model that answers each turn request with the next scripted reply, and each title
/// request with `TitleReply`, so the two never race for the same script entry.
struct FakeModel {
    port: u16,
    requests: Arc<Mutex<Vec<Value>>>,
    title_requests: Arc<Mutex<Vec<Value>>>,
}

fn is_title_request(body: &Value) -> bool {
    body["messages"][0]["content"]
        .as_str()
        .is_some_and(|text| text.starts_with(d1v_agent::title::SYSTEM_PROMPT))
}

/// The text of the user message of a title request.
fn title_request_text(body: &Value) -> String {
    body["messages"][1]["content"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn no_title() -> TitleReply {
    Arc::new(|_| text_reply("I would rather not."))
}

fn sse(chunks: &[Value]) -> String {
    let mut body = String::new();
    for chunk in chunks {
        body.push_str(&format!("data: {chunk}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    body
}

fn text_reply(text: &str) -> String {
    sse(&[
        json!({"choices":[{"index":0,"delta":{"role":"assistant","content":text}}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],
               "usage":{"prompt_tokens":10,"completion_tokens":5}}),
    ])
}

fn tool_reply(name: &str, arguments: Value) -> String {
    sse(&[
        json!({"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{
            "index":0,"id":"call_1","type":"function",
            "function":{"name":name,"arguments":arguments.to_string()}}]}}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],
               "usage":{"prompt_tokens":10,"completion_tokens":5}}),
    ])
}

/// Answers a turn request from its body, for sessions that race for the model.
type Responder = Arc<dyn Fn(&Value) -> String + Send + Sync>;

async fn fake_model(replies: Vec<String>, titler: TitleReply) -> FakeModel {
    let replies = Mutex::new(replies.into_iter());
    let responder: Responder = Arc::new(move |_| {
        replies
            .lock()
            .unwrap()
            .next()
            .unwrap_or_else(|| text_reply("(script exhausted)"))
    });
    fake_model_with(responder, titler).await
}

async fn fake_model_with(responder: Responder, titler: TitleReply) -> FakeModel {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let title_requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let seen_titles = title_requests.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut buffer = Vec::new();
            let body = loop {
                let mut chunk = [0u8; 8192];
                let n = stream.read(&mut chunk).await.unwrap_or(0);
                if n == 0 {
                    break Vec::new();
                }
                buffer.extend_from_slice(&chunk[..n]);
                let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") else {
                    continue;
                };
                let head = String::from_utf8_lossy(&buffer[..end]).to_lowercase();
                let length: usize = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .and_then(|value| value.trim().parse().ok())
                    .unwrap_or(0);
                if buffer.len() >= end + 4 + length {
                    break buffer[end + 4..end + 4 + length].to_vec();
                }
            };
            let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let reply = if is_title_request(&body) {
                let reply = titler(&body);
                seen_titles.lock().unwrap().push(body);
                reply
            } else {
                let reply = responder(&body);
                seen.lock().unwrap().push(body);
                reply
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{reply}"
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });
    FakeModel {
        port,
        requests,
        title_requests,
    }
}

struct Client {
    write: d1v_daemon::ipc::WriteHalf,
    responses: mpsc::UnboundedReceiver<Value>,
    notes: mpsc::UnboundedReceiver<Value>,
    next_id: u64,
}

impl Client {
    async fn connect(socket: &Path) -> Self {
        let stream = d1v_daemon::ipc::connect(socket).await.unwrap();
        let (read, write) = stream.split();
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
        // `usage.list` asks the agents installed on this machine, and waits up to ten seconds
        // for one that is slow to start.
        let frame = tokio::time::timeout(Duration::from_secs(20), self.responses.recv())
            .await
            .expect("response in time")
            .expect("connection open");
        assert_eq!(frame["id"], id);
        match frame.get("error") {
            Some(error) if !error.is_null() => Err(error.clone()),
            _ => Ok(frame["result"].clone()),
        }
    }

    /// Sends a raw frame, such as the answer to a daemon → client request.
    async fn send(&mut self, frame: Value) {
        self.write
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .unwrap();
    }

    /// Every notification (and daemon request) up to and including the first one that
    /// satisfies `done`.
    async fn notes_until(&mut self, mut done: impl FnMut(&Value) -> bool) -> Vec<Value> {
        let mut seen = Vec::new();
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(20), self.notes.recv())
                .await
                .unwrap_or_else(|_| panic!("condition not met in time; saw {seen:#?}"))
                .expect("connection open");
            let finished = done(&frame);
            seen.push(frame);
            if finished {
                return seen;
            }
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

async fn fixture(replies: Vec<String>) -> Fixture {
    fixture_with(replies, no_title()).await
}

async fn fixture_with(replies: Vec<String>, titler: TitleReply) -> Fixture {
    let model = fake_model(replies, titler).await;
    fixture_on(model).await
}

async fn fixture_on(model: FakeModel) -> Fixture {
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("providers.json"),
        json!({"default":"fake","profiles":[{"id":"fake","name":"Fake",
            "base_url": format!("http://127.0.0.1:{}/v1", model.port),
            "api_key":"k","protocol":"chat","models":["fake-model"]}]})
        .to_string(),
    )
    .unwrap();
    let config = DaemonConfig {
        paths: Paths::new(home.path()),
        default_model: "fake-model".into(),
        // Never the real home: its slash commands would leak into the tests.
        user_home: Some(home.path().join("user-home")),
        ..DaemonConfig::default()
    };
    let daemon = Daemon::start(config).await.unwrap();
    let client = Client::connect(&daemon.paths.endpoint()).await;
    let project_path = d1v_core::paths::simplify_verbatim(project.path().canonicalize().unwrap());
    Fixture {
        daemon,
        client,
        model,
        project: project_path,
        _home: home,
        _project: project,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_asks_before_running_a_command_and_reports_back() {
    let mut fx = fixture(vec![
        tool_reply("shell", json!({"command": "echo hello > out.txt"})),
        text_reply("Wrote out.txt."),
    ])
    .await;
    let session = fx
        .client
        .call("sessions.create", json!({"cwd": fx.project}))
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

    let message = fx.client.event("message").await;
    assert_eq!(message["source"]["kind"], "user");
    let call = fx.client.event("tool_call").await;
    assert_eq!(call["name"], "shell");
    let asked = fx.client.event("approval_requested").await;
    assert_eq!(asked["approval"]["tool"], "shell");
    assert!(
        !fx.project.join("out.txt").exists(),
        "nothing runs before the answer"
    );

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
    assert_eq!(finished["outcome"], "completed");
    // A second click, or another client answering late, is told so instead of failing;
    // an id this session never asked is still not found.
    let again = fx
        .client
        .call(
            "approvals.respond",
            json!({"session_id": id, "approval_id": asked["approval"]["id"], "decision": "allow_once"}),
        )
        .await
        .unwrap();
    assert_eq!(again["status"], "already_answered", "{again}");
    let unknown = fx
        .client
        .call(
            "approvals.respond",
            json!({"session_id": id, "approval_id": "apr_never", "decision": "allow_once"}),
        )
        .await
        .unwrap_err();
    assert_eq!(unknown["code"], "not_found", "{unknown}");
    assert_eq!(
        std::fs::read_to_string(fx.project.join("out.txt"))
            .unwrap()
            .trim(),
        "hello"
    );

    // The command ran as a task tagged with the session that started it.
    let tasks = fx
        .client
        .call("tasks.list", json!({"include_finished": true}))
        .await
        .unwrap();
    let task = &tasks["tasks"][0];
    assert_eq!(task["origin"]["session_id"], id);
    assert_eq!(task["origin"]["agent_path"], json!(["main"]));
    assert_eq!(task["state"], "succeeded");

    // The second request carried the tool result back to the model.
    let requests = fx.model.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    let last = requests[1]["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    assert_eq!(last["role"], "tool");
    fx.daemon.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rejected_command_does_not_run() {
    let mut fx = fixture(vec![
        tool_reply("shell", json!({"command": "echo no > out.txt"})),
        text_reply("Understood."),
    ])
    .await;
    let session = fx
        .client
        .call("sessions.create", json!({"cwd": fx.project}))
        .await
        .unwrap();
    let id = session["id"].as_str().unwrap().to_string();
    fx.client
        .call("events.subscribe", json!({"session_id": id}))
        .await
        .unwrap();
    fx.client
        .call("sessions.send", json!({"session_id": id, "text": "go"}))
        .await
        .unwrap();
    let asked = fx.client.event("approval_requested").await;
    fx.client
        .call(
            "approvals.respond",
            json!({"session_id": id, "approval_id": asked["approval"]["id"], "decision": "reject"}),
        )
        .await
        .unwrap();
    assert_eq!(fx.client.event("tool_result").await["status"], "denied");
    // A rejection without feedback ends the turn: the user decides what comes next.
    assert_eq!(
        fx.client.event("turn_finished").await["outcome"],
        "interrupted"
    );
    assert!(!fx.project.join("out.txt").exists());
    fx.daemon.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rejection_with_feedback_reaches_the_model_and_the_turn_goes_on() {
    let mut fx = fixture(vec![
        tool_reply("shell", json!({"command": "echo no > out.txt"})),
        text_reply("Understood."),
    ])
    .await;
    let session = fx
        .client
        .call("sessions.create", json!({"cwd": fx.project, "title": "t"}))
        .await
        .unwrap();
    let id = session["id"].as_str().unwrap().to_string();
    fx.client
        .call("events.subscribe", json!({"session_id": id}))
        .await
        .unwrap();
    fx.client
        .call("sessions.send", json!({"session_id": id, "text": "go"}))
        .await
        .unwrap();
    let asked = fx.client.event("approval_requested").await;
    fx.client
        .call(
            "approvals.respond",
            json!({"session_id": id, "approval_id": asked["approval"]["id"], "decision": "reject", "feedback": "use make test instead"}),
        )
        .await
        .unwrap();
    let resolved = fx.client.event("approval_resolved").await;
    assert_eq!(resolved["feedback"], "use make test instead");
    let result = fx.client.event("tool_result").await;
    assert_eq!(result["status"], "denied");
    assert!(
        result["output"]
            .as_str()
            .unwrap()
            .contains("use make test instead"),
        "{result}"
    );
    assert_eq!(
        fx.client.event("turn_finished").await["outcome"],
        "completed"
    );
    assert!(!fx.project.join("out.txt").exists());
    fx.daemon.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn nobody_listening_means_no() {
    let mut fx = fixture(vec![
        tool_reply("shell", json!({"command": "echo no > out.txt"})),
        text_reply("Could not ask."),
    ])
    .await;
    let session = fx
        .client
        .call("sessions.create", json!({"cwd": fx.project}))
        .await
        .unwrap();
    let id = session["id"].as_str().unwrap().to_string();
    // No subscription: the daemon has nobody to show the approval to.
    fx.client
        .call("sessions.send", json!({"session_id": id, "text": "go"}))
        .await
        .unwrap();
    let mut state = String::new();
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let events = fx
            .client
            .call("events.list", json!({"session_id": id}))
            .await
            .unwrap();
        let events = events["events"].as_array().unwrap().clone();
        if let Some(finished) = events.iter().find(|event| event["type"] == "turn_finished") {
            state = finished["outcome"].as_str().unwrap().to_string();
            let resolved = events
                .iter()
                .find(|event| event["type"] == "approval_resolved")
                .unwrap();
            assert_eq!(resolved["decision"], "unavailable");
            break;
        }
    }
    assert_eq!(state, "completed");
    assert!(!fx.project.join("out.txt").exists());
    fx.daemon.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_background_task_wakes_its_session_when_it_ends() {
    let mut fx = fixture(vec![
        tool_reply(
            "shell",
            json!({"command": "sleep 1; echo built", "run_in_background": true}),
        ),
        text_reply("Started the build in the background."),
        text_reply("The build finished."),
    ])
    .await;
    let session = fx
        .client
        .call(
            "sessions.create",
            json!({"cwd": fx.project, "preset": "full_access"}),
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
            json!({"session_id": id, "text": "build it"}),
        )
        .await
        .unwrap();
    fx.client.event("turn_finished").await;

    let running = fx.client.call("tasks.list", json!({})).await.unwrap();
    assert_eq!(running["tasks"][0]["state"], "running");
    assert_eq!(running["tasks"][0]["origin"]["session_id"], id);

    // The task ends, a system note lands in the inbox, and a second turn starts unasked.
    let note = fx.client.event("message").await;
    assert_eq!(note["source"]["kind"], "system");
    assert!(note["text"].as_str().unwrap().contains("built"), "{note}");
    let finished = fx.client.event("turn_finished").await;
    assert_eq!(finished["outcome"], "completed");
    assert_eq!(fx.model.requests.lock().unwrap().len(), 3);
    fx.daemon.shutdown(true).await;
}

/// A subagent against the real store and supervisor: it runs as a background task tagged
/// with its session, its report comes back as a background-result notice, and the parent
/// is woken for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_subagent_runs_as_a_background_task_and_reports_to_its_parent() {
    // The parent's second step and the subagent's only step race for the model, so both
    // get the same text; the last reply answers the wake-up.
    let mut fx = fixture(vec![
        tool_reply(
            "subagent",
            json!({"description": "Find the parser", "prompt": "Where is the parser?", "type": "explore"}),
        ),
        text_reply("The parser lives in a.rs."),
        text_reply("The parser lives in a.rs."),
        text_reply("Done: it is in a.rs."),
    ])
    .await;
    let session = fx
        .client
        .call(
            "sessions.create",
            json!({"cwd": fx.project, "preset": "full_access", "title": "Subagent test"}),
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
            json!({"session_id": id, "text": "find the parser"}),
        )
        .await
        .unwrap();

    // The call returns at once with the subagent's id; it does not wait for the report.
    let started = fx.client.event("tool_result").await;
    assert_eq!(started["status"], "ok", "{started}");
    let task_id = started["detail"]["task_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no task id in {started}"))
        .to_string();

    let note = loop {
        let message = fx.client.event("message").await;
        if message["source"]["kind"] == "system" {
            break message;
        }
    };
    let text = note["text"].as_str().unwrap();
    assert!(
        text.contains("<background-result kind=\"subagent\""),
        "{note}"
    );
    assert!(text.contains(&task_id), "{note}");
    assert!(text.contains("The parser lives in a.rs."), "{note}");

    // On the unified task list, tagged with the session that started it.
    let task = fx
        .client
        .call("tasks.get", json!({"task_id": task_id}))
        .await
        .unwrap();
    assert_eq!(task["origin"]["session_id"], id, "{task}");
    assert_eq!(task["state"], "succeeded", "{task}");

    // Woken for the report: a turn answers it without anyone asking.
    loop {
        let finished = fx.client.event("turn_finished").await;
        assert_eq!(finished["outcome"], "completed");
        if fx.model.requests.lock().unwrap().len() == 4 {
            break;
        }
    }
    fx.daemon.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_before_hello_are_refused() {
    let fx = fixture(vec![]).await;
    let stream = d1v_daemon::ipc::connect(&fx.daemon.paths.endpoint())
        .await
        .unwrap();
    let (read, mut write) = stream.split();
    write
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"sessions.list\",\"params\":{}}\n")
        .await
        .unwrap();
    let line = BufReader::new(read)
        .lines()
        .next_line()
        .await
        .unwrap()
        .unwrap();
    let frame: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(frame["error"]["code"], "version_mismatch");
    fx.daemon.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn hello_lists_every_method_the_daemon_answers() {
    let mut fx = fixture(vec![]).await;
    let hello = fx
        .client
        .call(
            "hello",
            json!({"protocol": 1, "client": "test", "client_version": "0"}),
        )
        .await
        .unwrap();
    let methods: Vec<String> = serde_json::from_value(hello["methods"].clone()).unwrap();
    let mut sorted = methods.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(methods, sorted, "sorted and unique");
    for name in ["hello", "sessions.rewind", "sessions.fork", "inbox.list"] {
        assert!(methods.iter().any(|m| m == name), "{name} missing");
    }
    // Every listed method is dispatched. Params that no handler accepts keep this from
    // doing anything; the few that take none only read or clear the throwaway home.
    for method in methods.iter().filter(|m| *m != "hello") {
        if let Err(error) = fx.client.call(method, json!("not params")).await {
            assert_ne!(error["code"], "method_not_found", "{method}: {error}");
        }
    }
    let unknown = fx
        .client
        .call("no.such_method", json!({}))
        .await
        .unwrap_err();
    assert_eq!(unknown["code"], "method_not_found");
    fx.daemon.shutdown(true).await;
}

// ---------------------------------------------------------------------------
// Session titles

fn title_json(emoji: &str, title: &str) -> String {
    text_reply(&json!({"emoji": emoji, "title": title}).to_string())
}

/// `session.changed` notifications of one session among `frames`.
fn changes_of(frames: &[Value], id: &str) -> Vec<Value> {
    frames
        .iter()
        .filter(|frame| frame["method"] == "session.changed" && frame["params"]["id"] == id)
        .map(|frame| frame["params"].clone())
        .collect()
}

async fn create_and_subscribe(client: &mut Client, params: Value) -> (Value, String) {
    let session = client.call("sessions.create", params).await.unwrap();
    let id = session["id"].as_str().unwrap().to_string();
    client
        .call("events.subscribe", json!({"session_id": id}))
        .await
        .unwrap();
    (session, id)
}

/// Waits until `count` title requests reached the model, then a little longer for the
/// daemon to apply (or drop) their answers.
async fn wait_for_title_requests(model: &FakeModel, count: usize) {
    for _ in 0..200 {
        if model.title_requests.lock().unwrap().len() >= count {
            tokio::time::sleep(Duration::from_millis(300)).await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!(
        "expected {count} title requests, saw {}",
        model.title_requests.lock().unwrap().len()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_placeholder_title_becomes_heuristic_then_generated() {
    // The first request sees only the user's message; the one at the end of the turn
    // also sees the assistant's reply, and wins.
    let titler: TitleReply = Arc::new(|body| {
        if title_request_text(body).contains("Assistant's final reply") {
            title_json("🐛", "Fix Safari login redirect loop")
        } else {
            title_json("🔍", "Investigate login redirect")
        }
    });
    let mut fx = fixture_with(vec![text_reply("Fixed the redirect loop.")], titler).await;
    std::fs::create_dir_all(fx.project.join(".git")).unwrap();
    std::fs::write(fx.project.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::create_dir_all(fx.project.join("web")).unwrap();

    let (session, id) =
        create_and_subscribe(&mut fx.client, json!({"cwd": fx.project.join("web")})).await;
    assert_eq!(session["title"], "New session");
    assert_eq!(session["title_source"], "placeholder");
    assert!(session.get("emoji").is_none(), "{session}");
    assert_eq!(session["project_root"], fx.project.to_str().unwrap());
    assert_eq!(session["branch"], "main");

    // The branch changes while the turn runs; the daemon notices when it ends.
    std::fs::write(fx.project.join(".git/HEAD"), "ref: refs/heads/fix/login\n").unwrap();
    fx.client
        .call(
            "sessions.send",
            json!({"session_id": id, "text": "The login page loops forever on Safari, please fix the redirect\nDetails follow."}),
        )
        .await
        .unwrap();
    let frames = fx
        .client
        .notes_until(|frame| {
            frame["method"] == "session.changed"
                && frame["params"]["title"] == "Fix Safari login redirect loop"
        })
        .await;
    let changes = changes_of(&frames, &id);
    let heuristic = changes
        .iter()
        .position(|change| change["title_source"] == "auto")
        .expect("a heuristic title first");
    assert_eq!(
        changes[heuristic]["title"],
        "The login page loops forever on Safari,"
            .trim_end_matches(',')
            .to_string()
    );
    assert_eq!(changes[heuristic]["emoji"], "🐛");
    let last = changes.last().unwrap();
    assert_eq!(last["emoji"], "🐛");
    assert_eq!(last["title_source"], "auto");
    assert!(
        changes.iter().any(|change| change["branch"] == "fix/login"),
        "branch refreshed: {changes:#?}"
    );
    // Every notification before the generated title came after the placeholder.
    assert!(
        changes[..heuristic]
            .iter()
            .all(|c| c["title"] == "New session")
    );

    wait_for_title_requests(&fx.model, 2).await;
    let titles = fx.model.title_requests.lock().unwrap().clone();
    assert_eq!(titles.len(), 2, "one at the first message, one at the end");
    for request in &titles {
        assert!(
            request.get("tools").is_none(),
            "no tools in a title request"
        );
        assert!(title_request_text(request).contains("loops forever on Safari"));
    }
    // The turn's own request is not a title request and still came first in its script.
    let turn_requests = fx.model.requests.lock().unwrap().clone();
    assert_eq!(turn_requests.len(), 1);

    let got = fx
        .client
        .call("sessions.get", json!({"session_id": id}))
        .await
        .unwrap();
    assert_eq!(got["session"]["title"], "Fix Safari login redirect loop");
    assert_eq!(got["session"]["branch"], "fix/login");

    // A later turn does not retitle.
    fx.client
        .call(
            "sessions.send",
            json!({"session_id": id, "text": "now add tests"}),
        )
        .await
        .unwrap();
    fx.client.event("turn_finished").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(fx.model.title_requests.lock().unwrap().len(), 2);
    let got = fx
        .client
        .call("sessions.get", json!({"session_id": id}))
        .await
        .unwrap();
    assert_eq!(got["session"]["title"], "Fix Safari login redirect loop");
    fx.daemon.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_registered_titler_is_preferred_and_hidden_from_the_model() {
    let mut fx = fixture_with(
        vec![text_reply("Here is the plan.")],
        Arc::new(|_| title_json("🐛", "From the model")),
    )
    .await;
    let mut app = Client::connect(&fx.daemon.paths.endpoint()).await;
    app.call(
        "providers.register",
        json!({"provider": "titler", "tools": [{
            "name": "session_title",
            "description": "Generates a session title on-device.",
            "parameters": {"type": "object"},
            "read_only": true
        }]}),
    )
    .await
    .unwrap();
    // The app answers title calls; what it was asked is sent back to the test.
    let (calls_tx, mut calls) = mpsc::unbounded_channel::<Value>();
    let answering = tokio::spawn(async move {
        loop {
            let Some(frame) = app.notes.recv().await else {
                return;
            };
            if frame["method"] != "provider.call" {
                continue;
            }
            let params = frame["params"].clone();
            let title = if params["arguments"]["assistant_text"].is_null() {
                "计划会话侧边栏"
            } else {
                "设计会话侧边栏分组"
            };
            let output = json!({"emoji": "💡", "title": title}).to_string();
            app.send(json!({"jsonrpc": "2.0", "id": frame["id"],
                "result": {"ok": true, "output": output}}))
                .await;
            let _ = calls_tx.send(params);
        }
    });

    let (_, id) = create_and_subscribe(&mut fx.client, json!({"cwd": fx.project})).await;
    fx.client
        .call(
            "sessions.send",
            json!({"session_id": id, "text": "帮我规划一下会话侧边栏按项目分组的方案"}),
        )
        .await
        .unwrap();
    let frames = fx
        .client
        .notes_until(|frame| {
            frame["method"] == "session.changed" && frame["params"]["title"] == "设计会话侧边栏分组"
        })
        .await;
    let changes = changes_of(&frames, &id);
    let heuristic = changes
        .iter()
        .find(|change| change["title_source"] == "auto")
        .unwrap();
    assert_eq!(heuristic["title"], "帮我规划一下会话侧边栏按项目分组的方案");
    assert_eq!(heuristic["emoji"], "💡");
    assert_eq!(changes.last().unwrap()["emoji"], "💡");

    let first = calls.recv().await.unwrap();
    assert_eq!(first["tool"], "session_title");
    assert_eq!(first["session_id"], id);
    assert_eq!(
        first["arguments"]["user_text"],
        "帮我规划一下会话侧边栏按项目分组的方案"
    );
    assert_eq!(first["arguments"]["language_hint"], "zh");
    assert_eq!(first["arguments"]["emojis"].as_array().unwrap().len(), 30);
    let second = calls.recv().await.unwrap();
    assert_eq!(second["arguments"]["assistant_text"], "Here is the plan.");

    // The model was never asked for a title, and never offered the titler's tool.
    assert!(fx.model.title_requests.lock().unwrap().is_empty());
    let requests = fx.model.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    let offered: Vec<String> = requests[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap().to_string())
        .collect();
    assert!(!offered.is_empty());
    assert!(
        !offered.iter().any(|name| name == "session_title"),
        "{offered:?}"
    );
    answering.abort();
    fx.daemon.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_user_title_is_never_overwritten() {
    let mut fx = fixture_with(
        vec![text_reply("Done."), text_reply("Done again.")],
        Arc::new(|_| title_json("✨", "Generated title")),
    )
    .await;

    // Named at creation.
    let (named, named_id) = create_and_subscribe(
        &mut fx.client,
        json!({"cwd": fx.project, "title": "  My own title "}),
    )
    .await;
    assert_eq!(named["title"], "My own title");
    assert_eq!(named["title_source"], "user");
    fx.client
        .call(
            "sessions.send",
            json!({"session_id": named_id, "text": "add a feature"}),
        )
        .await
        .unwrap();
    fx.client.event("turn_finished").await;

    // Renamed (with an emoji outside the allow-list) before the first message.
    let (_, renamed_id) = create_and_subscribe(&mut fx.client, json!({"cwd": fx.project})).await;
    let renamed = fx
        .client
        .call(
            "sessions.update",
            json!({"session_id": renamed_id, "title": "Renamed", "emoji": "🎉"}),
        )
        .await
        .unwrap();
    assert_eq!(renamed["title_source"], "user");
    assert_eq!(renamed["emoji"], "🎉");
    fx.client
        .call(
            "sessions.send",
            json!({"session_id": renamed_id, "text": "fix the bug"}),
        )
        .await
        .unwrap();
    fx.client.event("turn_finished").await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    assert!(fx.model.title_requests.lock().unwrap().is_empty());
    let list = fx.client.call("sessions.list", json!({})).await.unwrap();
    let sessions = list["sessions"].as_array().unwrap();
    let find = |id: &str| sessions.iter().find(|s| s["id"] == id).unwrap().clone();
    assert_eq!(find(&named_id)["title"], "My own title");
    assert!(find(&named_id).get("emoji").is_none());
    assert_eq!(find(&renamed_id)["title"], "Renamed");
    assert_eq!(find(&renamed_id)["emoji"], "🎉");

    let empty = fx
        .client
        .call(
            "sessions.update",
            json!({"session_id": renamed_id, "title": "   "}),
        )
        .await;
    assert!(empty.is_err());
    fx.daemon.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failing_generator_keeps_the_heuristic_title() {
    let mut fx = fixture_with(
        vec![text_reply("Sure.")],
        Arc::new(|_| text_reply("Sorry, I can't help with titles.")),
    )
    .await;
    let (_, id) = create_and_subscribe(&mut fx.client, json!({"cwd": fx.project})).await;
    fx.client
        .call(
            "sessions.send",
            json!({"session_id": id, "text": "Update the README with install steps"}),
        )
        .await
        .unwrap();
    let frames = fx
        .client
        .notes_until(|frame| {
            frame["method"] == "event" && frame["params"]["type"] == "turn_finished"
        })
        .await;
    let changes = changes_of(&frames, &id);
    let heuristic = changes
        .iter()
        .find(|change| change["title_source"] == "auto")
        .unwrap();
    assert_eq!(heuristic["title"], "Update the README with install steps");
    assert_eq!(heuristic["emoji"], "📝");

    wait_for_title_requests(&fx.model, 2).await;
    let got = fx
        .client
        .call("sessions.get", json!({"session_id": id}))
        .await
        .unwrap();
    assert_eq!(
        got["session"]["title"],
        "Update the README with install steps"
    );
    assert_eq!(got["session"]["emoji"], "📝");
    assert_eq!(got["session"]["title_source"], "auto");
    assert!(got["session"].get("project_root").is_none());
    fx.daemon.shutdown(true).await;
}

// ---------------------------------------------------------------------------
// The account's default project

#[tokio::test(flavor = "multi_thread")]
async fn the_account_default_project_runs_folders_without_a_key() {
    const KEY: &str = "sk-fake-account-default-7f3c9a";
    let titler: TitleReply = Arc::new(|_| title_json("✨", "Say hello"));
    let model = fake_model(vec![text_reply("Hello from the default project.")], titler).await;
    // No providers.json, and a folder without a `.env`.
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let config = DaemonConfig {
        paths: Paths::new(home.path()),
        default_model: "fake-model".into(),
        ..DaemonConfig::default()
    };
    let daemon = Daemon::start(config).await.unwrap();
    let mut client = Client::connect(&daemon.paths.endpoint()).await;

    assert_eq!(
        client.call("account.status", json!({})).await.unwrap(),
        json!({"default_env": null})
    );
    let refused = client
        .call(
            "account.set_default_env",
            json!({"project_id": "prj_default", "pai_api_key": " "}),
        )
        .await
        .unwrap_err();
    assert!(!refused.to_string().contains(KEY));
    assert_eq!(
        client
            .call(
                "account.set_default_env",
                json!({"project_id": "prj_default", "pai_api_key": KEY,
                       "base_url": format!("http://127.0.0.1:{}/v1", model.port)}),
            )
            .await
            .unwrap(),
        json!({})
    );
    let status = client.call("account.status", json!({})).await.unwrap();
    assert_eq!(
        status["default_env"]["project_id"], "prj_default",
        "{status}"
    );
    assert!(!status.to_string().contains(KEY), "{status}");

    let (_, id) = create_and_subscribe(&mut client, json!({"cwd": project.path()})).await;
    client
        .call(
            "sessions.send",
            json!({"session_id": id, "text": "say hello"}),
        )
        .await
        .unwrap();
    let finished = client.event("turn_finished").await;
    assert_eq!(finished["outcome"], "completed", "{finished}");
    assert_eq!(model.requests.lock().unwrap().len(), 1);
    // Title generation goes through the same resolver.
    wait_for_title_requests(&model, 1).await;

    // Cleared: the next turn has no model.
    assert_eq!(
        client
            .call("account.clear_default_env", json!({}))
            .await
            .unwrap(),
        json!({})
    );
    assert_eq!(
        client.call("account.status", json!({})).await.unwrap(),
        json!({"default_env": null})
    );
    client
        .call("sessions.send", json!({"session_id": id, "text": "again"}))
        .await
        .unwrap();
    let error = client.event("error").await;
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("no model is configured"),
        "{error}"
    );
    assert_eq!(client.event("turn_finished").await["outcome"], "failed");
    assert_eq!(model.requests.lock().unwrap().len(), 1);

    // The key never shows up in the session's events.
    let events = client
        .call("events.list", json!({"session_id": id}))
        .await
        .unwrap();
    assert!(!events.to_string().contains(KEY));
    daemon.shutdown(true).await;
}

// ---------------------------------------------------------------------------
// Session bus: sessions_list, session_send, notify_when_idle

/// The content of the last message of a turn request with the given role.
fn last_of_role(body: &Value, role: &str) -> String {
    body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .rev()
        .find(|message| message["role"] == role)
        .and_then(|message| message["content"].as_str())
        .unwrap_or_default()
        .to_string()
}

fn last_role(body: &Value) -> String {
    body["messages"]
        .as_array()
        .and_then(|messages| messages.last())
        .and_then(|message| message["role"].as_str())
        .unwrap_or_default()
        .to_string()
}

/// A tool call with a fresh id, so a turn with several calls has distinct ids.
fn unique_tool_reply(name: &str, arguments: Value) -> String {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
    let id = format!(
        "call_bus_{}",
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    sse(&[
        json!({"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{
            "index":0,"id":id,"type":"function",
            "function":{"name":name,"arguments":arguments.to_string()}}]}}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],
               "usage":{"prompt_tokens":10,"completion_tokens":5}}),
    ])
}

/// Session ids the responder needs, filled in once the sessions exist.
#[derive(Default)]
struct Ids {
    a: String,
    b: String,
}

async fn bus_fixture(
    respond: impl Fn(&Ids, &Value) -> String + Send + Sync + 'static,
) -> (Fixture, Arc<Mutex<Ids>>) {
    let ids = Arc::new(Mutex::new(Ids::default()));
    let shared = ids.clone();
    let responder: Responder = Arc::new(move |body| respond(&shared.lock().unwrap(), body));
    let model = fake_model_with(responder, no_title()).await;
    (fixture_on(model).await, ids)
}

async fn create_session(client: &mut Client, cwd: &Path, title: &str, preset: &str) -> String {
    let session = client
        .call(
            "sessions.create",
            json!({"cwd": cwd, "title": title, "preset": preset}),
        )
        .await
        .unwrap();
    session["id"].as_str().unwrap().to_string()
}

async fn all_events(client: &mut Client, session_id: &str) -> Vec<Value> {
    client
        .call("events.list", json!({"session_id": session_id}))
        .await
        .unwrap()["events"]
        .as_array()
        .unwrap()
        .clone()
}

/// Polls a session's log until `done` holds, then returns it.
async fn events_until(
    client: &mut Client,
    session_id: &str,
    what: &str,
    done: impl Fn(&[Value]) -> bool,
) -> Vec<Value> {
    for _ in 0..200 {
        let events = all_events(client, session_id).await;
        if done(&events) {
            return events;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let events = all_events(client, session_id).await;
    panic!("{what}: not seen in time; log {events:#?}");
}

/// Polls until the session is idle with nothing left in its inbox to start a turn.
async fn settled(client: &mut Client, session_id: &str) -> Vec<Value> {
    let mut quiet = 0;
    for _ in 0..200 {
        let session = client
            .call("sessions.get", json!({"session_id": session_id}))
            .await
            .unwrap();
        if session["session"]["state"] == "idle" {
            quiet += 1;
            if quiet == 4 {
                return all_events(client, session_id).await;
            }
        } else {
            quiet = 0;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{session_id} never settled");
}

fn messages_from<'a>(events: &'a [Value], kind: &str) -> Vec<&'a Value> {
    events
        .iter()
        .filter(|event| event["type"] == "message" && event["source"]["kind"] == kind)
        .collect()
}

fn tool_results(events: &[Value]) -> Vec<&Value> {
    events
        .iter()
        .filter(|event| event["type"] == "tool_result")
        .collect()
}

/// A asks idle B with `notify_when_idle`; B starts a turn at once and replies; A gets
/// B's reply as a session message and the idle notice, each waking it.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_messages_an_idle_session_and_hears_back_with_an_idle_notice() {
    let (mut fx, ids) = bus_fixture(|ids, body| {
        if last_role(body) == "tool" {
            return text_reply("Done.");
        }
        let user = last_of_role(body, "user");
        if user.contains("ask the helper") {
            unique_tool_reply(
                "session_send",
                json!({"to": ids.b, "message": "What is 2+2?", "notify_when_idle": true}),
            )
        } else if user.contains(&format!("<session-message from=\"{}\"", ids.a)) {
            unique_tool_reply("session_send", json!({"to": ids.a, "message": "It is 4."}))
        } else {
            text_reply("Thanks.")
        }
    })
    .await;
    let a = create_session(&mut fx.client, &fx.project, "Lead", "ask").await;
    let b = create_session(&mut fx.client, &fx.project, "Helper", "ask").await;
    *ids.lock().unwrap() = Ids {
        a: a.clone(),
        b: b.clone(),
    };
    fx.client
        .call(
            "sessions.send",
            json!({"session_id": a, "text": "ask the helper what 2+2 is"}),
        )
        .await
        .unwrap();

    events_until(
        &mut fx.client,
        &a,
        "B's reply and the idle notice",
        |events| {
            let replied = messages_from(events, "session")
                .iter()
                .any(|message| message["source"]["session_id"] == b.as_str());
            let notified = messages_from(events, "system").iter().any(|message| {
                message["text"]
                    .as_str()
                    .unwrap_or_default()
                    .starts_with(&format!("<session-idle session=\"{b}\""))
            });
            replied && notified
        },
    )
    .await;
    let a_events = settled(&mut fx.client, &a).await;
    let b_events = settled(&mut fx.client, &b).await;

    // A's call: delivered at once, since B was idle.
    let sent = tool_results(&a_events)[0];
    assert_eq!(sent["status"], "ok", "{sent}");
    assert_eq!(sent["detail"]["delivery"], "delivered", "{sent}");
    assert_eq!(sent["detail"]["to_title"], "Helper");
    assert!(
        sent["output"]
            .as_str()
            .unwrap()
            .starts_with("Delivered to session")
    );

    // B's transcript shows who sent it, with the sender's title.
    let incoming = messages_from(&b_events, "session");
    assert_eq!(incoming.len(), 1, "{b_events:#?}");
    assert_eq!(incoming[0]["source"]["session_id"], a.as_str());
    assert_eq!(incoming[0]["source"]["title"], "Lead");
    assert_eq!(incoming[0]["text"], "What is 2+2?");
    assert_eq!(tool_results(&b_events)[0]["status"], "ok");

    // A got B's reply and one idle notice.
    let reply = messages_from(&a_events, "session");
    assert_eq!(reply.len(), 1, "{a_events:#?}");
    assert_eq!(reply[0]["source"]["title"], "Helper");
    assert_eq!(reply[0]["text"], "It is 4.");
    let notices: Vec<_> = messages_from(&a_events, "system")
        .into_iter()
        .filter(|message| message["text"].as_str().unwrap().contains("<session-idle"))
        .collect();
    assert_eq!(notices.len(), 1, "{a_events:#?}");
    assert!(
        notices[0]["text"].as_str().unwrap().starts_with(&format!(
            "<session-idle session=\"{b}\" title=\"Helper\" state=\"idle\" outcome=\"completed\">"
        )),
        "{}",
        notices[0]
    );

    // The models saw the envelope, never a plain user message.
    let requests = fx.model.requests.lock().unwrap().clone();
    assert!(requests.iter().any(|body| last_of_role(body, "user")
        == format!(
            "<session-message from=\"{a}\" from-title=\"Lead\">\nWhat is 2+2?\n</session-message>"
        )));
    assert!(requests.iter().any(|body| {
        body["messages"].as_array().unwrap().iter().any(|message| {
            message["content"].as_str().is_some_and(|text| {
                text.starts_with(&format!(
                    "<session-message from=\"{b}\" from-title=\"Helper\">"
                ))
            })
        })
    }));
    fx.daemon.shutdown(true).await;
}

/// A message to a session that is waiting on an approval is queued and read only after
/// that turn ends.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_to_a_busy_session_waits_for_its_turn_to_end() {
    let (mut fx, ids) = bus_fixture(|ids, body| {
        if last_role(body) == "tool" {
            return text_reply("Done.");
        }
        let user = last_of_role(body, "user");
        if user.contains("run the build") {
            unique_tool_reply("shell", json!({"command": "echo built"}))
        } else if user.contains("message the builder") {
            unique_tool_reply("session_send", json!({"to": ids.b, "message": "Status?"}))
        } else {
            text_reply("All good now.")
        }
    })
    .await;
    let a = create_session(&mut fx.client, &fx.project, "Lead", "ask").await;
    let b = create_session(&mut fx.client, &fx.project, "Builder", "ask").await;
    *ids.lock().unwrap() = Ids {
        a: a.clone(),
        b: b.clone(),
    };
    fx.client
        .call("events.subscribe", json!({"session_id": b}))
        .await
        .unwrap();
    fx.client
        .call(
            "sessions.send",
            json!({"session_id": b, "text": "run the build"}),
        )
        .await
        .unwrap();
    let asked = fx.client.event("approval_requested").await;

    fx.client
        .call(
            "sessions.send",
            json!({"session_id": a, "text": "message the builder"}),
        )
        .await
        .unwrap();
    let a_events = events_until(&mut fx.client, &a, "A's send", |events| {
        !tool_results(events).is_empty()
    })
    .await;
    let sent = tool_results(&a_events)[0];
    assert_eq!(sent["status"], "ok", "{sent}");
    assert_eq!(sent["detail"]["delivery"], "queued", "{sent}");
    assert!(
        sent["output"].as_str().unwrap().contains(
            "It is waiting for approval and reads your message when its current turn ends."
        ),
        "{sent}"
    );
    // Still in the inbox: B's running turn has not seen it.
    assert!(messages_from(&all_events(&mut fx.client, &b).await, "session").is_empty());

    fx.client
        .call(
            "approvals.respond",
            json!({"session_id": b, "approval_id": asked["approval"]["id"], "decision": "allow_once"}),
        )
        .await
        .unwrap();
    let b_events = events_until(&mut fx.client, &b, "the queued message's turn", |events| {
        events
            .iter()
            .filter(|event| event["type"] == "turn_finished")
            .count()
            == 2
    })
    .await;
    let first_end = b_events
        .iter()
        .find(|event| event["type"] == "turn_finished")
        .unwrap()["seq"]
        .as_u64()
        .unwrap();
    let incoming = messages_from(&b_events, "session");
    assert_eq!(incoming.len(), 1, "{b_events:#?}");
    assert_eq!(incoming[0]["text"], "Status?");
    assert!(
        incoming[0]["seq"].as_u64().unwrap() > first_end,
        "{b_events:#?}"
    );
    fx.daemon.shutdown(true).await;
}

/// `sessions_list` shows the others but not the caller; unknown and self targets fail.
#[tokio::test(flavor = "multi_thread")]
async fn session_send_refuses_unknown_and_self_targets() {
    let (mut fx, ids) = bus_fixture(|ids, body| {
        if last_role(body) == "tool" {
            let result = last_of_role(body, "tool");
            return if result.contains("own session") {
                text_reply("Both refused.")
            } else if result.contains("No session") {
                unique_tool_reply("session_send", json!({"to": ids.a, "message": "me?"}))
            } else {
                unique_tool_reply("session_send", json!({"to": "ses_nope", "message": "hi"}))
            };
        }
        unique_tool_reply("sessions_list", json!({}))
    })
    .await;
    let a = create_session(&mut fx.client, &fx.project, "Lead", "ask").await;
    let b = create_session(&mut fx.client, &fx.project, "Other", "ask").await;
    *ids.lock().unwrap() = Ids {
        a: a.clone(),
        b: b.clone(),
    };
    fx.client
        .call("sessions.send", json!({"session_id": a, "text": "try it"}))
        .await
        .unwrap();
    let events = events_until(&mut fx.client, &a, "the turn", |events| {
        events.iter().any(|event| event["type"] == "turn_finished")
    })
    .await;
    let results = tool_results(&events);
    assert_eq!(results.len(), 3, "{events:#?}");
    let listed = results[0]["output"].as_str().unwrap();
    assert_eq!(results[0]["status"], "ok");
    assert!(listed.starts_with("1 other session:"), "{listed}");
    assert!(
        listed.contains(&format!("{b} \"Other\" — idle")),
        "{listed}"
    );
    assert!(!listed.contains(&a), "{listed}");
    assert_eq!(results[1]["status"], "error");
    assert!(
        results[1]["output"]
            .as_str()
            .unwrap()
            .contains("No session \"ses_nope\"")
    );
    assert_eq!(results[2]["status"], "error");
    assert!(
        results[2]["output"]
            .as_str()
            .unwrap()
            .contains("cannot send a message to your own session")
    );
    // Nothing reached B, and nothing was queued for A itself.
    assert!(messages_from(&all_events(&mut fx.client, &b).await, "session").is_empty());
    let a_events = settled(&mut fx.client, &a).await;
    assert!(messages_from(&a_events, "session").is_empty());
    fx.daemon.shutdown(true).await;
}

/// Archiving a watched session tells the watcher it will not reply.
#[tokio::test(flavor = "multi_thread")]
async fn archiving_a_watched_session_sends_a_deleted_notice() {
    let (mut fx, ids) = bus_fixture(|ids, body| {
        if last_role(body) == "tool" {
            return text_reply("Watching.");
        }
        if last_of_role(body, "user").contains("watch the other") {
            unique_tool_reply(
                "session_send",
                json!({"to": ids.b, "notify_when_idle": true}),
            )
        } else {
            text_reply("Noted.")
        }
    })
    .await;
    let a = create_session(&mut fx.client, &fx.project, "Lead", "ask").await;
    let b = create_session(&mut fx.client, &fx.project, "Short-lived", "ask").await;
    *ids.lock().unwrap() = Ids {
        a: a.clone(),
        b: b.clone(),
    };
    fx.client
        .call(
            "sessions.send",
            json!({"session_id": a, "text": "watch the other session"}),
        )
        .await
        .unwrap();
    let events = events_until(&mut fx.client, &a, "the subscription", |events| {
        events.iter().any(|event| event["type"] == "turn_finished")
    })
    .await;
    assert_eq!(tool_results(&events)[0]["detail"]["delivery"], "subscribed");
    fx.client
        .call("sessions.archive", json!({"session_id": b}))
        .await
        .unwrap();
    let events = events_until(&mut fx.client, &a, "the deleted notice", |events| {
        messages_from(events, "system").iter().any(|message| {
            message["text"]
                .as_str()
                .unwrap_or_default()
                .starts_with(&format!(
                    "<session-idle session=\"{b}\" title=\"Short-lived\" state=\"deleted\">"
                ))
        })
    })
    .await;
    assert!(messages_from(&events, "session").is_empty());
    fx.daemon.shutdown(true).await;
}

/// Two sessions that answer every message with another one stop on their own: each may
/// send `MAX_UNATTENDED_SENDS` messages from turns no person started.
#[tokio::test(flavor = "multi_thread")]
async fn two_sessions_replying_to_each_other_stop_after_the_unattended_budget() {
    let (mut fx, ids) = bus_fixture(|ids, body| {
        if last_role(body) == "tool" {
            return text_reply("Sent.");
        }
        let user = last_of_role(body, "user");
        if user.contains("start chatting") {
            return unique_tool_reply("session_send", json!({"to": ids.b, "message": "ping"}));
        }
        match user
            .strip_prefix("<session-message from=\"")
            .and_then(|rest| rest.split_once('"'))
        {
            Some((from, _)) => {
                unique_tool_reply("session_send", json!({"to": from, "message": "pong"}))
            }
            None => text_reply("Nothing to do."),
        }
    })
    .await;
    let a = create_session(&mut fx.client, &fx.project, "Left", "ask").await;
    let b = create_session(&mut fx.client, &fx.project, "Right", "ask").await;
    *ids.lock().unwrap() = Ids {
        a: a.clone(),
        b: b.clone(),
    };
    fx.client
        .call(
            "sessions.send",
            json!({"session_id": a, "text": "start chatting"}),
        )
        .await
        .unwrap();
    let budget = d1v_agent::bus::MAX_UNATTENDED_SENDS as usize;
    let b_events = events_until(&mut fx.client, &b, "the refusal", |events| {
        tool_results(events)
            .iter()
            .any(|result| result["status"] == "error")
    })
    .await;
    let refused = tool_results(&b_events)
        .into_iter()
        .find(|result| result["status"] == "error")
        .unwrap();
    assert!(
        refused["output"]
            .as_str()
            .unwrap()
            .contains("sending resumes after the user writes to you"),
        "{refused}"
    );
    let a_events = settled(&mut fx.client, &a).await;
    let b_events = settled(&mut fx.client, &b).await;
    // A's first message came from a person's turn; then each side sent its budget.
    assert_eq!(messages_from(&b_events, "session").len(), budget + 1);
    assert_eq!(messages_from(&a_events, "session").len(), budget);
    fx.daemon.shutdown(true).await;
}

// ---------------------------------------------------------------------------
// Composer: attachments, side questions, forks, linked subtasks, files.search,
// slash commands, manual compaction

const SUMMARY: &str = "## Objective\n- remember facts for the user\n\n## Requirements\n- (none)";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR composer";

/// Every text the request carries, string contents and text parts alike.
fn request_text(body: &Value) -> String {
    let mut out = String::new();
    for message in body["messages"].as_array().into_iter().flatten() {
        match &message["content"] {
            Value::String(text) => out.push_str(text),
            Value::Array(parts) => {
                for part in parts {
                    if let Some(text) = part["text"].as_str() {
                        out.push_str(text);
                    }
                }
            }
            _ => {}
        }
        out.push('\n');
    }
    out
}

/// Answers by what the request is: a compaction, a side question, a fork, else "ok".
async fn composer_fixture() -> Fixture {
    let responder: Responder = Arc::new(|body| {
        let all = request_text(body);
        if last_of_role(body, "user").starts_with(d1v_agent::compaction::SUMMARY_PREAMBLE) {
            text_reply(SUMMARY)
        } else if all.contains("This is a side conversation") {
            text_reply("Side answer: the number was 7.")
        } else if all.contains("This session was forked from session") {
            text_reply("Your name is Ada.")
        } else {
            text_reply("ok")
        }
    });
    fixture_on(fake_model_with(responder, no_title()).await).await
}

fn turns_finished(events: &[Value]) -> usize {
    events
        .iter()
        .filter(|event| event["type"] == "turn_finished")
        .count()
}

async fn send_and_finish(client: &mut Client, session_id: &str, text: &str) -> Vec<Value> {
    let before = turns_finished(&all_events(client, session_id).await);
    client
        .call(
            "sessions.send",
            json!({"session_id": session_id, "text": text}),
        )
        .await
        .unwrap();
    events_until(client, session_id, "the turn to finish", |events| {
        turns_finished(events) > before
    })
    .await;
    settled(client, session_id).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_picture_attachment_reaches_the_model_and_the_event() {
    let mut fx = composer_fixture().await;
    let session = fx
        .client
        .call(
            "sessions.create",
            json!({"cwd": fx.project, "title": "Look", "model": "gpt-4o-fake"}),
        )
        .await
        .unwrap();
    let id = session["id"].as_str().unwrap().to_string();
    let shot = fx.project.join("shot.png");
    std::fs::write(&shot, PNG).unwrap();
    let csv = fx.project.join("data.csv");
    std::fs::write(&csv, "a,b\n").unwrap();
    std::fs::create_dir_all(fx.project.join("src")).unwrap();
    std::fs::write(fx.project.join("src/parser.rs"), "fn main() {}").unwrap();
    fx.client
        .call(
            "sessions.send",
            json!({
                "session_id": id, "text": "what is @src/parser.rs and this?",
                "attachments": [
                    {"path": shot, "name": "shot.png", "mime": "image/png", "kind": "image"},
                    {"path": csv, "name": "data.csv", "kind": "file"}
                ],
                "mentions": [
                    {"kind": "file", "path": "src/parser.rs"},
                    {"kind": "file", "path": "src/missing.rs"}
                ]
            }),
        )
        .await
        .unwrap();
    // The temporary file may go away at once: the daemon has its own copy.
    std::fs::remove_file(&shot).unwrap();
    let events = events_until(&mut fx.client, &id, "the turn", |events| {
        turns_finished(events) == 1
    })
    .await;

    let message = messages_from(&events, "user")[0].clone();
    assert_eq!(message["text"], "what is @src/parser.rs and this?");
    let attachments = message["attachments"].as_array().unwrap();
    assert_eq!(attachments.len(), 2);
    let stored = attachments[0]["path"].as_str().unwrap();
    let home = fx.daemon.paths.root.canonicalize().unwrap();
    let stored_dir = Path::new(stored).parent().unwrap().canonicalize().unwrap();
    assert_eq!(stored_dir, home.join("attachments").join(&id));
    assert!(stored.ends_with(".png"));
    assert_eq!(std::fs::read(stored).unwrap(), PNG);
    assert_eq!(attachments[0]["name"], "shot.png");
    assert_eq!(attachments[0]["mime"], "image/png");
    assert_eq!(attachments[0]["kind"], "image");
    assert_eq!(attachments[0]["size"], PNG.len());
    assert_eq!(attachments[1]["path"], csv.to_string_lossy().as_ref());
    assert_eq!(attachments[1]["size"], 4);
    let mentions = message["mentions"].as_array().unwrap();
    assert_eq!(
        mentions[0],
        json!({"kind": "file", "path": "src/parser.rs",
               "resolved_path": fx.project.join("src").join("parser.rs"), "exists": true})
    );
    assert_eq!(mentions[1]["exists"], false);

    // The model request carries the picture as a native part, with the blocks.
    let request = fx.model.requests.lock().unwrap()[0].clone();
    let user = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "user" && message["content"].is_array())
        .expect("a user message with parts")
        .clone();
    let parts = user["content"].as_array().unwrap();
    let text = parts[0]["text"].as_str().unwrap();
    assert!(
        text.starts_with("what is @src/parser.rs and this?\n\n<attached-files>"),
        "{text}"
    );
    assert!(text.contains("data.csv (4 bytes; read it with your tools"));
    assert!(text.contains(&format!(
        "- file {} (exists)",
        fx.project.join("src").join("parser.rs").display()
    )));
    assert!(
        text.contains(&format!(
            "src{}missing.rs (does not exist)",
            std::path::MAIN_SEPARATOR
        )),
        "{text}"
    );
    assert_eq!(parts[1]["type"], "image_url");
    let url = parts[1]["image_url"]["url"].as_str().unwrap();
    assert_eq!(
        url,
        format!("data:image/png;base64,{}", d1v_core::base64(PNG))
    );
    fx.daemon.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn bad_sends_and_unknown_sessions_are_refused() {
    let mut fx = composer_fixture().await;
    let id = create_session(&mut fx.client, &fx.project, "Refusals", "ask").await;
    let big = fx.project.join("big.png");
    let mut bytes = PNG.to_vec();
    bytes.resize(10 * 1024 * 1024 + 1, 0);
    std::fs::write(&big, &bytes).unwrap();
    let small = fx.project.join("small.png");
    std::fs::write(&small, PNG).unwrap();
    let text_file = fx.project.join("fake.png");
    std::fs::write(&text_file, "hello").unwrap();

    let cases = [
        (json!({"path": big, "kind": "image"}), "big.png", "10 MB"),
        (
            json!({"path": small, "kind": "image", "mime": "image/tiff"}),
            "small.png",
            "image/tiff",
        ),
        (
            json!({"path": text_file, "kind": "image"}),
            "fake.png",
            "not a picture",
        ),
        (
            json!({"path": small, "kind": "pdf"}),
            "small.png",
            "not a PDF",
        ),
    ];
    for (attachment, name, why) in cases {
        let error = fx
            .client
            .call(
                "sessions.send",
                json!({"session_id": id, "text": "", "attachments": [attachment]}),
            )
            .await
            .unwrap_err();
        assert_eq!(error["code"], "invalid_params", "{error}");
        let message = error["message"].as_str().unwrap();
        assert!(message.contains(name) && message.contains(why), "{message}");
    }
    // Nothing was queued or stored by the refused sends.
    assert!(all_events(&mut fx.client, &id).await.is_empty());
    assert!(!fx.daemon.paths.root.join("attachments").join(&id).exists());
    let error = fx
        .client
        .call("sessions.send", json!({"session_id": id, "text": "  "}))
        .await
        .unwrap_err();
    assert_eq!(error["code"], "invalid_params");

    for (method, params) in [
        (
            "sessions.send",
            json!({"session_id": "ses_nope", "text": "hi"}),
        ),
        ("sessions.fork", json!({"session_id": "ses_nope"})),
        (
            "sessions.side",
            json!({"session_id": "ses_nope", "text": "why?"}),
        ),
        ("sessions.compact", json!({"session_id": "ses_nope"})),
        (
            "sessions.create",
            json!({"cwd": fx.project, "report_to": "ses_nope"}),
        ),
    ] {
        let error = fx.client.call(method, params).await.unwrap_err();
        assert_eq!(error["code"], "not_found", "{method}: {error}");
    }
    let error = fx
        .client
        .call("files.search", json!({"cwd": "relative/dir", "query": "x"}))
        .await
        .unwrap_err();
    assert_eq!(error["code"], "invalid_params");
    fx.daemon.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_side_question_answers_without_touching_or_waking_the_parent() {
    let mut fx = composer_fixture().await;
    let parent = create_session(&mut fx.client, &fx.project, "Numbers", "ask").await;
    let parent_events = send_and_finish(&mut fx.client, &parent, "remember the number 7").await;
    let parent_requests = fx.model.requests.lock().unwrap().len();

    let side = fx
        .client
        .call(
            "sessions.side",
            json!({"session_id": parent, "text": "which number did I give you?"}),
        )
        .await
        .unwrap();
    let side_id = side["id"].as_str().unwrap().to_string();
    assert_eq!(side["side_of"], parent.as_str());
    assert_eq!(side["preset"], "read_only");
    assert_eq!(side["title"], "which number did I give you?");
    assert_eq!(side["cwd"], fx.project.to_string_lossy().as_ref());
    // No copy of the parent's history: the digest is the only event before the question.
    assert_eq!(side["seeded_through"].as_u64(), Some(0));

    // Its permission mode cannot be widened.
    let widened = fx
        .client
        .call(
            "sessions.update",
            json!({"session_id": side_id, "preset": "full_access"}),
        )
        .await
        .unwrap_err();
    assert!(widened.to_string().contains("read-only"), "{widened}");

    let side_events = events_until(&mut fx.client, &side_id, "the side answer", |events| {
        events.iter().any(|event| {
            event["type"] == "assistant_text" && event["text"] == "Side answer: the number was 7."
        })
    })
    .await;
    // The digest of the parent's state, then the question.
    let note = &side_events[0];
    assert_eq!(note["source"]["kind"], "system");
    let digest = note["text"].as_str().unwrap();
    assert!(
        digest.starts_with("This is a side conversation"),
        "{digest}"
    );
    assert!(
        digest.contains("<session-digest state=\"idle\">"),
        "{digest}"
    );
    assert!(digest.contains("User: remember the number 7"), "{digest}");
    assert_eq!(side_events[1]["text"], "which number did I give you?");

    // Its request saw the parent's history and no tool that could act on other sessions.
    let requests = fx.model.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), parent_requests + 1);
    let request = requests.last().unwrap();
    assert!(request_text(request).contains("remember the number 7"));
    let tools: Vec<&str> = request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect();
    for tool in ["subagent", "session_send", "sessions_list", "session_read"] {
        assert!(!tools.contains(&tool), "{tools:?}");
    }

    // The parent's log is unchanged and it never ran again.
    settled(&mut fx.client, &side_id).await;
    let after = settled(&mut fx.client, &parent).await;
    assert_eq!(after, parent_events);
    // Clients see side sessions in the list, marked with side_of.
    let listed = fx.client.call("sessions.list", json!({})).await.unwrap();
    assert!(
        listed["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|session| {
                session["id"] == side_id.as_str() && session["side_of"] == parent.as_str()
            })
    );
    // A follow-up goes through sessions.send.
    send_and_finish(&mut fx.client, &side_id, "and doubled?").await;
    assert_eq!(settled(&mut fx.client, &parent).await, parent_events);

    // Archiving the parent archives its side sessions.
    fx.client
        .call("sessions.archive", json!({"session_id": parent}))
        .await
        .unwrap();
    let side = fx
        .client
        .call("sessions.get", json!({"session_id": side_id}))
        .await
        .unwrap();
    assert_eq!(side["session"]["state"], "archived");
    fx.daemon.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fork_from_an_earlier_turn_leaves_out_what_came_after() {
    let mut fx = composer_fixture().await;
    let source = create_session(&mut fx.client, &fx.project, "Names", "accept_edits").await;
    let first = send_and_finish(&mut fx.client, &source, "my name is Ada").await;
    let through = first.last().unwrap()["seq"].as_u64().unwrap();
    send_and_finish(&mut fx.client, &source, "my dog is called Byron").await;

    let fork = fx
        .client
        .call(
            "sessions.fork",
            json!({"session_id": source, "through_seq": through}),
        )
        .await
        .unwrap();
    let fork_id = fork["id"].as_str().unwrap().to_string();
    let events = all_events(&mut fx.client, &fork_id).await;
    assert_eq!(turns_finished(&events), 1, "only the first turn is copied");
    let copied = serde_json::to_string(&events).unwrap();
    assert!(copied.contains("my name is Ada"));
    assert!(!copied.contains("Byron"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fork_continues_with_the_source_history() {
    let mut fx = composer_fixture().await;
    let source = create_session(&mut fx.client, &fx.project, "Names", "accept_edits").await;
    let source_events = send_and_finish(&mut fx.client, &source, "my name is Ada").await;

    let fork = fx
        .client
        .call("sessions.fork", json!({"session_id": source}))
        .await
        .unwrap();
    let fork_id = fork["id"].as_str().unwrap().to_string();
    assert_eq!(fork["forked_from"], source.as_str());
    assert_eq!(fork["title"], "Names (fork)");
    assert_eq!(fork["preset"], "accept_edits");
    let source_info = fx
        .client
        .call("sessions.get", json!({"session_id": source}))
        .await
        .unwrap();
    for field in ["model", "provider", "effort", "cwd", "engine"] {
        assert_eq!(fork[field], source_info["session"][field], "{field}");
    }
    assert!(fork.get("parent_id").is_none() && fork.get("side_of").is_none());
    assert_eq!(fork["state"], "idle");
    // Seeding does not start a turn.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        turns_finished(&all_events(&mut fx.client, &fork_id).await),
        1
    );

    let events = send_and_finish(&mut fx.client, &fork_id, "what is my name?").await;
    let request = fx.model.requests.lock().unwrap().last().unwrap().clone();
    let text = request_text(&request);
    assert!(text.contains("my name is Ada"), "{text}");
    assert!(text.contains(&format!(
        "This session was forked from session {source} (\"Names\")"
    )));
    assert!(
        events
            .iter()
            .any(|event| event["text"] == "Your name is Ada.")
    );
    // The source is untouched.
    assert_eq!(settled(&mut fx.client, &source).await, source_events);

    let titled = fx
        .client
        .call(
            "sessions.fork",
            json!({"session_id": source, "title": "Try B"}),
        )
        .await
        .unwrap();
    assert_eq!(titled["title"], "Try B");
    assert_eq!(titled["title_source"], "user");
    fx.daemon.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_linked_subtask_is_told_to_report_and_its_parent_hears_when_it_ends() {
    let mut fx = composer_fixture().await;
    let parent = create_session(&mut fx.client, &fx.project, "Lead", "ask").await;
    let task = fx
        .client
        .call(
            "sessions.create",
            json!({"cwd": fx.project, "title": "Check the tests", "report_to": parent}),
        )
        .await
        .unwrap();
    let task_id = task["id"].as_str().unwrap().to_string();
    assert_eq!(task["report_to"], parent.as_str());
    send_and_finish(&mut fx.client, &task_id, "run the tests").await;

    // The parent gets the idle notice and runs a turn on it.
    let parent_events = events_until(&mut fx.client, &parent, "the idle notice", |events| {
        messages_from(events, "system").iter().any(|message| {
            message["text"]
                .as_str()
                .unwrap_or_default()
                .starts_with(&format!(
                    "<session-idle session=\"{task_id}\" title=\"Check the tests\""
                ))
        }) && turns_finished(events) == 1
    })
    .await;
    assert_eq!(turns_finished(&parent_events), 1);
    // The subtask's first request carried the note.
    let requests = fx.model.requests.lock().unwrap().clone();
    let first = requests
        .iter()
        .find(|body| request_text(body).contains("run the tests"))
        .unwrap();
    assert!(request_text(first).contains(&format!(
        "This session was started by session {parent} (\"Lead\") as a subtask"
    )));
    // One-shot: a second turn of the subtask does not notify again.
    send_and_finish(&mut fx.client, &task_id, "again").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let notices = messages_from(&settled(&mut fx.client, &parent).await, "system").len();
    assert_eq!(notices, 1);
    fx.daemon.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn files_search_commands_and_compact_round_trip() {
    let mut fx = composer_fixture().await;
    let root = fx.project.clone();
    for path in [
        "src/parser.rs",
        "src/parse/mod.rs",
        "docs/guide.md",
        "build/out.rs",
        ".claude/commands/review.md",
        ".claude/commands/git/sync.md",
    ] {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "x").unwrap();
    }
    std::fs::write(root.join(".gitignore"), "build/\n").unwrap();
    std::fs::write(
        root.join(".claude/commands/review.md"),
        "---\ndescription: Review the diff\nargument-hint: [path]\n---\nReview $ARGUMENTS now.\n",
    )
    .unwrap();

    let found = fx
        .client
        .call(
            "files.search",
            json!({"cwd": root, "query": "pars", "limit": 10}),
        )
        .await
        .unwrap();
    assert_eq!(
        found,
        json!({"items": [
            {"path": "src/parse/", "kind": "dir"},
            {"path": "src/parser.rs", "kind": "file"},
            {"path": "src/parse/mod.rs", "kind": "file"}
        ], "truncated": false})
    );
    let top = fx
        .client
        .call("files.search", json!({"cwd": root, "query": ""}))
        .await
        .unwrap();
    let names: Vec<&str> = top["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["path"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec![".claude/", "docs/", "src/", ".gitignore"]);
    let inside = fx
        .client
        .call("files.search", json!({"cwd": root, "query": "src/"}))
        .await
        .unwrap();
    assert_eq!(inside["items"][0]["path"], "src/parse/");
    assert_eq!(inside["items"][1]["path"], "src/parser.rs");

    let listed = fx
        .client
        .call("commands.list", json!({"cwd": root}))
        .await
        .unwrap();
    assert_eq!(
        listed["commands"][1],
        json!({"name": "review", "description": "Review the diff", "argument_hint": "[path]",
               "source": "project", "path": root.join(".claude").join("commands").join("review.md")})
    );
    assert_eq!(listed["commands"][0]["name"], "git:sync");
    let expanded = fx
        .client
        .call(
            "commands.expand",
            json!({"cwd": root, "name": "review", "arguments": "src/"}),
        )
        .await
        .unwrap();
    assert_eq!(expanded, json!({"text": "Review src/ now."}));
    let error = fx
        .client
        .call("commands.expand", json!({"cwd": root, "name": "nope"}))
        .await
        .unwrap_err();
    assert_eq!(error["code"], "not_found");

    // Compaction: refused with nothing to compact, done after a real conversation.
    let id = create_session(&mut fx.client, &root, "Compact me", "ask").await;
    let error = fx
        .client
        .call("sessions.compact", json!({"session_id": id}))
        .await
        .unwrap_err();
    assert_eq!(error["code"], "conflict", "{error}");
    send_and_finish(
        &mut fx.client,
        &id,
        &"please remember these facts about the project ".repeat(80),
    )
    .await;
    send_and_finish(&mut fx.client, &id, "and one more").await;
    let done = fx
        .client
        .call("sessions.compact", json!({"session_id": id}))
        .await
        .unwrap();
    assert_eq!(done, json!({}));
    let events = all_events(&mut fx.client, &id).await;
    let compacted = events
        .iter()
        .find(|event| event["type"] == "compacted")
        .expect("a compacted event");
    assert_eq!(compacted["summary"], SUMMARY);
    // The next turn starts from the summary.
    send_and_finish(&mut fx.client, &id, "go on").await;
    let request = fx.model.requests.lock().unwrap().last().unwrap().clone();
    let text = request_text(&request);
    assert!(text.contains("<compacted-summary>"));
    assert!(!text.contains("please remember these facts"));
    fx.daemon.shutdown(true).await;
}

/// Holds a turn open on an approval: "run the build" asks to run a command; anything
/// else is answered with "ok".
async fn held_turn_fixture() -> Fixture {
    let responder: Responder = Arc::new(|body| {
        if last_role(body) == "tool" {
            return text_reply("Done.");
        }
        if last_of_role(body, "user").contains("run the build") {
            unique_tool_reply("shell", json!({"command": "echo built"}))
        } else {
            text_reply("ok")
        }
    });
    fixture_on(fake_model_with(responder, no_title()).await).await
}

async fn send_with(client: &mut Client, session_id: &str, text: &str, delivery: &str) -> String {
    let sent = client
        .call(
            "sessions.send",
            json!({"session_id": session_id, "text": text, "delivery": delivery}),
        )
        .await
        .unwrap();
    sent["inbox_id"].as_str().expect("an inbox id").to_string()
}

async fn pending(client: &mut Client, session_id: &str) -> Vec<Value> {
    client
        .call("inbox.list", json!({"session_id": session_id}))
        .await
        .unwrap()["items"]
        .as_array()
        .unwrap()
        .clone()
}

fn texts(items: &[Value]) -> Vec<&str> {
    items
        .iter()
        .map(|item| item["text"].as_str().unwrap())
        .collect()
}

fn user_message_seq(events: &[Value], text: &str) -> Option<u64> {
    messages_from(events, "user")
        .into_iter()
        .find(|event| event["text"] == text)
        .map(|event| event["seq"].as_u64().unwrap())
}

/// While a turn waits for approval, queued messages are listed in order; one is
/// cancelled and never reaches the model, one is promoted and joins the running turn,
/// the last waits for the next turn. Every change is announced with `inbox.changed`.
#[tokio::test(flavor = "multi_thread")]
async fn pending_messages_can_be_listed_cancelled_and_promoted_during_a_turn() {
    let mut fx = held_turn_fixture().await;
    let id = create_session(&mut fx.client, &fx.project, "Queue", "ask").await;
    fx.client
        .call("events.subscribe", json!({"session_id": id}))
        .await
        .unwrap();
    assert!(pending(&mut fx.client, &id).await.is_empty());
    fx.client
        .call(
            "sessions.send",
            json!({"session_id": id, "text": "run the build"}),
        )
        .await
        .unwrap();
    let asked = fx.client.event("approval_requested").await;

    let later = send_with(&mut fx.client, &id, "after the build, tidy up", "queue").await;
    let dropped = send_with(&mut fx.client, &id, "never mind this one", "queue").await;
    let urgent = send_with(&mut fx.client, &id, "use the release profile", "queue").await;
    let notes = fx
        .client
        .notes_until(|frame| {
            frame["method"] == "inbox.changed"
                && frame["params"]["items"].as_array().unwrap().len() == 3
        })
        .await;
    let changed = &notes.last().unwrap()["params"];
    assert_eq!(changed["session_id"], id.as_str());
    let items = pending(&mut fx.client, &id).await;
    assert_eq!(changed["items"], Value::Array(items.clone()));
    assert_eq!(
        texts(&items),
        [
            "after the build, tidy up",
            "never mind this one",
            "use the release profile"
        ]
    );
    for item in &items {
        assert_eq!(item["delivery"], "queue", "{item}");
        assert_eq!(item["source"]["kind"], "user", "{item}");
        assert!(item["created_at"].as_i64().unwrap() > 0, "{item}");
    }
    assert_eq!(items[0]["id"], later.as_str());

    // Cancel hands the item back and it is gone; a second cancel is too late.
    let cancelled = fx
        .client
        .call("inbox.cancel", json!({"session_id": id, "id": dropped}))
        .await
        .unwrap();
    assert_eq!(cancelled["text"], "never mind this one");
    assert_eq!(cancelled["id"], dropped.as_str());
    let notes = fx
        .client
        .notes_until(|frame| frame["method"] == "inbox.changed")
        .await;
    assert_eq!(
        texts(notes.last().unwrap()["params"]["items"].as_array().unwrap()),
        ["after the build, tidy up", "use the release profile"]
    );
    for (method, params) in [
        ("inbox.cancel", json!({"session_id": id, "id": dropped})),
        ("inbox.promote", json!({"session_id": id, "id": dropped})),
        ("inbox.cancel", json!({"session_id": id, "id": "inb_nope"})),
        ("inbox.promote", json!({"session_id": id, "id": "inb_nope"})),
        (
            "inbox.cancel",
            json!({"session_id": "ses_nope", "id": later}),
        ),
        ("inbox.list", json!({"session_id": "ses_nope"})),
    ] {
        let error = fx.client.call(method, params).await.unwrap_err();
        assert_eq!(error["code"], "not_found", "{method}: {error}");
    }

    // "Send now": the item becomes a steer message, still pending until the turn's
    // next step.
    let promoted = fx
        .client
        .call("inbox.promote", json!({"session_id": id, "id": urgent}))
        .await
        .unwrap();
    assert_eq!(promoted["delivery"], "steer");
    let items = pending(&mut fx.client, &id).await;
    assert_eq!(
        items
            .iter()
            .map(|item| item["delivery"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["queue", "steer"]
    );

    fx.client
        .call(
            "approvals.respond",
            json!({"session_id": id, "approval_id": asked["approval"]["id"], "decision": "allow_once"}),
        )
        .await
        .unwrap();
    let events = events_until(&mut fx.client, &id, "both turns", |events| {
        turns_finished(events) == 2
    })
    .await;
    let first_end = events
        .iter()
        .find(|event| event["type"] == "turn_finished")
        .unwrap()["seq"]
        .as_u64()
        .unwrap();
    let tool_result = tool_results(&events)[0]["seq"].as_u64().unwrap();
    let urgent_seq = user_message_seq(&events, "use the release profile").expect("promoted");
    assert!(
        tool_result < urgent_seq && urgent_seq < first_end,
        "the promoted message joins the running turn: {events:#?}"
    );
    let later_seq = user_message_seq(&events, "after the build, tidy up").expect("queued");
    assert!(later_seq > first_end, "{events:#?}");
    assert!(user_message_seq(&events, "never mind this one").is_none());
    settled(&mut fx.client, &id).await;
    assert!(
        fx.model
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|body| !request_text(body).contains("never mind this one"))
    );
    assert!(pending(&mut fx.client, &id).await.is_empty());
    // The last announcement is the empty list.
    let notes = fx
        .client
        .notes_until(|frame| {
            frame["method"] == "inbox.changed"
                && frame["params"]["items"].as_array().unwrap().is_empty()
        })
        .await;
    assert!(!notes.is_empty());
    fx.daemon.shutdown(true).await;
}

/// An idle session's message is taken at once, so its inbox lists empty and the id is
/// too late to promote; a client that does not watch the session hears nothing about
/// its inbox.
#[tokio::test(flavor = "multi_thread")]
async fn an_unwatched_session_gets_no_inbox_notices_and_lists_an_empty_inbox_when_idle() {
    let mut fx = composer_fixture().await;
    let id = create_session(&mut fx.client, &fx.project, "Quiet", "ask").await;
    let events = send_and_finish(&mut fx.client, &id, "hello").await;
    assert!(user_message_seq(&events, "hello").is_some());
    assert!(pending(&mut fx.client, &id).await.is_empty());
    let error = fx
        .client
        .call("inbox.promote", json!({"session_id": id, "id": "inb_gone"}))
        .await
        .unwrap_err();
    assert_eq!(error["code"], "not_found");
    while let Ok(frame) = fx.client.notes.try_recv() {
        assert_ne!(frame["method"], "inbox.changed", "{frame}");
    }
    fx.daemon.shutdown(true).await;
}

// ---------------------------------------------------------------------------
// sessions.rewind

async fn rewind(client: &mut Client, session_id: &str, through_seq: u64) -> Result<Value, Value> {
    client
        .call(
            "sessions.rewind",
            json!({"session_id": session_id, "through_seq": through_seq}),
        )
        .await
}

/// The last turn request's text.
fn last_request(model: &FakeModel) -> String {
    request_text(model.requests.lock().unwrap().last().unwrap())
}

/// Rewinding to before the second message: the next request carries the first exchange
/// and not the second; watchers get the `rewound` event; a fork afterwards does not copy
/// the rewound part; a rewind to before the first message gives a generated title back
/// to the next first message.
#[tokio::test(flavor = "multi_thread")]
async fn a_rewind_leaves_the_undone_exchange_out_of_the_next_request_and_of_forks() {
    let mut fx = composer_fixture().await;
    let id = create_session(&mut fx.client, &fx.project, "Names", "ask").await;
    fx.client
        .call("events.subscribe", json!({"session_id": id}))
        .await
        .unwrap();
    send_and_finish(&mut fx.client, &id, "my name is Ada").await;
    let events = send_and_finish(&mut fx.client, &id, "my dog is called Byron").await;
    let second = user_message_seq(&events, "my dog is called Byron").unwrap();
    let last_seq = events.last().unwrap()["seq"].as_u64().unwrap();

    let rewound = rewind(&mut fx.client, &id, second - 1).await.unwrap();
    assert_eq!(rewound["type"], "rewound");
    assert_eq!(rewound["through_seq"], second - 1);
    assert_eq!(rewound["seq"], last_seq + 1);
    assert_eq!(rewound["agent_path"], json!(["main"]));
    let notified = fx.client.event("rewound").await;
    assert_eq!(notified, rewound);
    // The log keeps everything: nothing was deleted or renumbered.
    let log = all_events(&mut fx.client, &id).await;
    assert_eq!(log.len() as u64, last_seq + 1);
    assert_eq!(&log[..events.len()], &events[..]);

    send_and_finish(&mut fx.client, &id, "what do you know about me?").await;
    let text = last_request(&fx.model);
    assert!(text.contains("my name is Ada"), "{text}");
    assert!(!text.contains("Byron"), "{text}");

    let fork = fx
        .client
        .call("sessions.fork", json!({"session_id": id}))
        .await
        .unwrap();
    let copied = all_events(&mut fx.client, fork["id"].as_str().unwrap()).await;
    let copied = serde_json::to_string(&copied).unwrap();
    assert!(copied.contains("my name is Ada") && copied.contains("what do you know"));
    assert!(!copied.contains("Byron") && !copied.contains("rewound"));

    // Back to before the first message: the generated title goes back to a placeholder,
    // so the next first message names the session again. A user's title would stay.
    let untitled = fx
        .client
        .call(
            "sessions.create",
            json!({"cwd": fx.project, "preset": "ask"}),
        )
        .await
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    send_and_finish(&mut fx.client, &untitled, "fix the login page").await;
    let named = fx
        .client
        .call("sessions.get", json!({"session_id": untitled}))
        .await
        .unwrap();
    assert_eq!(named["session"]["title_source"], "auto");
    rewind(&mut fx.client, &untitled, 0).await.unwrap();
    let reset = fx
        .client
        .call("sessions.get", json!({"session_id": untitled}))
        .await
        .unwrap();
    assert_eq!(reset["session"]["title_source"], "placeholder");
    assert_eq!(reset["session"]["title"], named["session"]["title"]);
    rewind(&mut fx.client, &id, 0).await.unwrap();
    let kept = fx
        .client
        .call("sessions.get", json!({"session_id": id}))
        .await
        .unwrap();
    assert_eq!(kept["session"]["title"], "Names");
    assert_eq!(kept["session"]["title_source"], "user");
    fx.daemon.shutdown(true).await;
}

/// Refused while a turn waits for an approval (and so while it runs), for a point at or
/// past the end of the log, with nothing left to undo, for unknown and side sessions.
#[tokio::test(flavor = "multi_thread")]
async fn a_rewind_is_refused_mid_turn_and_for_points_it_cannot_reach() {
    let mut fx = held_turn_fixture().await;
    let id = create_session(&mut fx.client, &fx.project, "Rewind", "ask").await;
    fx.client
        .call("events.subscribe", json!({"session_id": id}))
        .await
        .unwrap();
    let events = send_and_finish(&mut fx.client, &id, "hello").await;
    let end = events.last().unwrap()["seq"].as_u64().unwrap();

    fx.client
        .call(
            "sessions.send",
            json!({"session_id": id, "text": "run the build"}),
        )
        .await
        .unwrap();
    let asked = fx.client.event("approval_requested").await;
    let error = rewind(&mut fx.client, &id, end).await.unwrap_err();
    assert_eq!(error["code"], "conflict", "{error}");
    assert!(error["message"].as_str().unwrap().contains("turn"));
    fx.client
        .call(
            "approvals.respond",
            json!({"session_id": id, "approval_id": asked["approval"]["id"], "decision": "reject"}),
        )
        .await
        .unwrap();
    let events = settled(&mut fx.client, &id).await;
    let last = events.last().unwrap()["seq"].as_u64().unwrap();

    for through in [last, last + 5] {
        let error = rewind(&mut fx.client, &id, through).await.unwrap_err();
        assert_eq!(error["code"], "invalid_params", "{through}: {error}");
    }
    // Rewinding twice to the same point: the second has nothing left to undo.
    rewind(&mut fx.client, &id, end).await.unwrap();
    let error = rewind(&mut fx.client, &id, end).await.unwrap_err();
    assert_eq!(error["code"], "invalid_params", "{error}");
    // Nothing of the refused calls reached the log.
    let after = all_events(&mut fx.client, &id).await;
    assert_eq!(after.len() as u64, last + 1);

    let error = rewind(&mut fx.client, "ses_nope", 0).await.unwrap_err();
    assert_eq!(error["code"], "not_found");
    let side = fx
        .client
        .call("sessions.side", json!({"session_id": id, "text": "why?"}))
        .await
        .unwrap();
    let side_id = side["id"].as_str().unwrap().to_string();
    settled(&mut fx.client, &side_id).await;
    let error = rewind(&mut fx.client, &side_id, 1).await.unwrap_err();
    assert_eq!(error["code"], "invalid_params", "{error}");
    fx.daemon.shutdown(true).await;
}

/// Compaction then a rewind to before it: the summary is undone with it and the next
/// request carries the full history again. A rewind then a compaction: the summary is
/// made from what is left, never from the undone part.
#[tokio::test(flavor = "multi_thread")]
async fn rewinds_and_compactions_compose_in_either_order() {
    let mut fx = composer_fixture().await;
    let facts = "please remember these facts about the project ".repeat(80);

    let id = create_session(&mut fx.client, &fx.project, "Compact first", "ask").await;
    send_and_finish(&mut fx.client, &id, &facts).await;
    send_and_finish(&mut fx.client, &id, "and one more").await;
    fx.client
        .call("sessions.compact", json!({"session_id": id}))
        .await
        .unwrap();
    let events = all_events(&mut fx.client, &id).await;
    let compacted = events
        .iter()
        .find(|event| event["type"] == "compacted")
        .unwrap()["seq"]
        .as_u64()
        .unwrap();
    rewind(&mut fx.client, &id, compacted - 1).await.unwrap();
    send_and_finish(&mut fx.client, &id, "go on").await;
    let text = last_request(&fx.model);
    assert!(!text.contains("<compacted-summary>"), "{text}");
    assert!(text.contains("please remember these facts") && text.contains("and one more"));

    let id = create_session(&mut fx.client, &fx.project, "Rewind first", "ask").await;
    send_and_finish(&mut fx.client, &id, &facts).await;
    let events = send_and_finish(&mut fx.client, &id, "the secret is Zanzibar").await;
    let secret = user_message_seq(&events, "the secret is Zanzibar").unwrap();
    rewind(&mut fx.client, &id, secret - 1).await.unwrap();
    send_and_finish(&mut fx.client, &id, "and one more").await;
    let before = fx.model.requests.lock().unwrap().len();
    fx.client
        .call("sessions.compact", json!({"session_id": id}))
        .await
        .unwrap();
    let summary_request = request_text(&fx.model.requests.lock().unwrap()[before]);
    assert!(summary_request.contains("please remember these facts"));
    assert!(!summary_request.contains("Zanzibar"), "{summary_request}");
    send_and_finish(&mut fx.client, &id, "go on").await;
    let text = last_request(&fx.model);
    assert!(
        text.contains("<compacted-summary>") && !text.contains("Zanzibar"),
        "{text}"
    );
    fx.daemon.shutdown(true).await;
}

/// The real `write` and `edit` tools, then a rewind of files and conversation, then one of
/// files only: the disk follows, the next request says what happened, and the model has
/// no tool that rewinds.
#[tokio::test(flavor = "multi_thread")]
async fn a_rewind_takes_back_what_the_edit_tools_wrote() {
    let ids = Arc::new(Mutex::new(PathBuf::new()));
    let shared = ids.clone();
    let responder: Responder = Arc::new(move |body| {
        if last_role(body) == "tool" {
            return text_reply("done");
        }
        let path = shared.lock().unwrap().join("notes.txt");
        let asked = last_of_role(body, "user");
        if asked.contains("write it") {
            unique_tool_reply("write", json!({"path": path, "content": "first\n"}))
        } else if asked.contains("edit it") {
            unique_tool_reply(
                "edit",
                json!({"path": path, "old_string": "first", "new_string": "second"}),
            )
        } else {
            text_reply("ok")
        }
    });
    let mut fx = fixture_on(fake_model_with(responder, no_title()).await).await;
    *ids.lock().unwrap() = fx.project.clone();
    let file = fx.project.join("notes.txt");
    let read = || std::fs::read_to_string(&file).unwrap();
    let id = create_session(&mut fx.client, &fx.project, "Files", "accept_edits").await;
    send_and_finish(&mut fx.client, &id, "write it").await;
    assert_eq!(read(), "first\n");
    let events = send_and_finish(&mut fx.client, &id, "edit it").await;
    assert_eq!(read(), "second\n");
    let point = user_message_seq(&events, "edit it").unwrap() - 1;

    let params = |restore: &str, through: u64| json!({"session_id": id, "through_seq": through, "restore": restore});
    let result = fx
        .client
        .call("sessions.rewind", params("both", point))
        .await
        .unwrap();
    assert_eq!(result["files"]["files"][0]["action"], "restore", "{result}");
    assert_eq!(read(), "first\n");
    let events = send_and_finish(&mut fx.client, &id, "go on").await;
    let text = last_request(&fx.model);
    assert!(
        !text.contains("edit it") && !text.contains("took"),
        "{text}"
    );

    // The file guard makes the model read the restored file again before it edits.
    send_and_finish(&mut fx.client, &id, "edit it").await;
    assert_eq!(read(), "first\n");

    // Undo the restore, files only: the conversation stays and the model is told.
    let restored = events
        .iter()
        .find(|event| event["type"] == "files_restored")
        .unwrap()["seq"]
        .as_u64()
        .unwrap();
    fx.client
        .call("sessions.rewind", params("files", restored - 1))
        .await
        .unwrap();
    assert_eq!(read(), "second\n");
    send_and_finish(&mut fx.client, &id, "go on").await;
    let text = last_request(&fx.model);
    assert!(text.contains("The user took files back"), "{text}");

    let requests = fx.model.requests.lock().unwrap().clone();
    for tool in requests
        .iter()
        .flat_map(|body| body["tools"].as_array().unwrap())
    {
        let name = tool["function"]["name"].as_str().unwrap();
        assert!(
            !name.contains("rewind") && !name.contains("restore"),
            "{name}"
        );
    }
    fx.daemon.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_session_opens_at_its_latest_turns_and_pages_back_by_turn() {
    let mut fx = composer_fixture().await;
    let id = create_session(&mut fx.client, &fx.project, "Long", "ask").await;
    for index in 0..8 {
        send_and_finish(&mut fx.client, &id, &format!("question {index}")).await;
    }
    let all = all_events(&mut fx.client, &id).await;
    let is_user = |event: &Value| event["type"] == "message" && event["source"]["kind"] == "user";

    // Without a tail the whole log replays and nothing is earlier.
    let full = fx
        .client
        .call("events.subscribe", json!({"session_id": id}))
        .await
        .unwrap();
    assert_eq!(full["from_seq"], 1, "{full}");
    assert_eq!(full["has_earlier"], false);

    // A tail replays from the start of a turn, never in the middle of one.
    let want = all.len() / 3;
    let tail = fx
        .client
        .call("events.subscribe", json!({"session_id": id, "tail": want}))
        .await
        .unwrap();
    let from = tail["from_seq"].as_u64().unwrap();
    assert!(from > 1 && tail["has_earlier"] == true, "{tail}");
    assert!(
        is_user(&all[from as usize - 1]),
        "starts at a user message: {tail}"
    );
    assert!(
        all.len() - (from as usize - 1) <= want,
        "no more than asked: {tail}"
    );

    // Pages of history, back to the first event: together exactly the log, in order, each
    // starting a turn.
    let mut before = from;
    let mut pages: Vec<Vec<Value>> = Vec::new();
    loop {
        let page = fx
            .client
            .call(
                "events.list",
                json!({"session_id": id, "before_seq": before, "limit": want}),
            )
            .await
            .unwrap();
        let events = page["events"].as_array().unwrap().clone();
        assert!(!events.is_empty(), "{page}");
        assert!(
            is_user(&events[0]),
            "a page starts at a turn: {}",
            events[0]
        );
        assert!(events.last().unwrap()["seq"].as_u64().unwrap() < before);
        before = events[0]["seq"].as_u64().unwrap();
        let more = page["has_more"] == true;
        pages.push(events);
        if !more {
            break;
        }
    }
    assert_eq!(before, 1, "the last page reaches the start of the log");
    let mut joined: Vec<Value> = pages.into_iter().rev().flatten().collect();
    joined.extend(all[from as usize - 1..].iter().cloned());
    assert_eq!(joined, all);

    // An empty session has nothing to replay.
    let empty = create_session(&mut fx.client, &fx.project, "Empty", "ask").await;
    let none = fx
        .client
        .call("events.subscribe", json!({"session_id": empty, "tail": 50}))
        .await
        .unwrap();
    assert_eq!(none["from_seq"], 1);
    assert_eq!(none["has_earlier"], false);
}

/// The run of a schedule, once it is no longer running.
async fn finished_run(client: &mut Client) -> Value {
    for _ in 0..200 {
        let list = client.call("schedules.list", json!({})).await.unwrap();
        let run = list["schedules"][0]["runs"][0].clone();
        if run["status"] != "running" {
            return run;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the run did not finish");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scheduled_run_refuses_what_its_preset_does_not_cover_instead_of_asking() {
    let mut fx = fixture(vec![
        tool_reply("shell", json!({"command": "echo hello > out.txt"})),
        text_reply("I could not write it."),
        tool_reply("shell", json!({"command": "echo hello > out.txt"})),
        text_reply("Done."),
    ])
    .await;
    let mut spec = json!({
        "name": "Nightly check", "prompt": "write the file", "cwd": fx.project,
        "preset": "ask", "enabled": true,
        "rule": {"kind": "daily", "hour": 9, "minute": 0},
    });
    let refused = fx.client.call("schedules.save", spec.clone()).await;
    assert!(refused.is_err(), "nobody would be there to answer");
    spec["preset"] = json!("accept_edits");
    let saved = fx.client.call("schedules.save", spec).await.unwrap();
    assert!(saved["next_run_at"].as_i64().unwrap() > 0);

    // The client is listening, and still is not asked.
    fx.client.call("events.subscribe", json!({})).await.unwrap();
    let run = fx
        .client
        .call("schedules.run", json!({"id": saved["id"]}))
        .await
        .unwrap();
    let id = run["session_id"].as_str().unwrap().to_string();
    let run = finished_run(&mut fx.client).await;
    assert_eq!(run["status"], "succeeded", "{run}");
    assert_eq!(run["denied"], 1, "{run}");
    assert!(!fx.project.join("out.txt").exists());

    let session = fx
        .client
        .call("sessions.get", json!({"session_id": id}))
        .await
        .unwrap();
    assert_eq!(session["session"]["title"], "Nightly check");
    assert_eq!(session["session"]["emoji"], "⏰");

    // Once the user writes to it, it asks again.
    fx.client
        .call(
            "sessions.send",
            json!({"session_id": id, "text": "try again"}),
        )
        .await
        .unwrap();
    let asked = loop {
        let asked = fx.client.event("approval_requested").await;
        let answered = fx
            .client
            .call(
                "approvals.respond",
                json!({"session_id": id, "approval_id": asked["approval"]["id"], "decision": "allow_once"}),
            )
            .await
            .unwrap();
        if answered["status"] != "already_answered" {
            break asked;
        }
    };
    assert_eq!(asked["approval"]["tool"], "shell");
}

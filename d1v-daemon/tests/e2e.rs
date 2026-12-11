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
    net::{TcpListener, UnixStream, unix::OwnedWriteHalf},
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

async fn fake_model(replies: Vec<String>, titler: TitleReply) -> FakeModel {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let title_requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let seen_titles = title_requests.clone();
    tokio::spawn(async move {
        let mut replies = replies.into_iter();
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
                seen.lock().unwrap().push(body);
                replies
                    .next()
                    .unwrap_or_else(|| text_reply("(script exhausted)"))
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
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let model = fake_model(replies, titler).await;
    std::fs::write(
        home.path().join("providers.json"),
        json!({"default":"fake","profiles":[{"id":"fake","name":"Fake",
            "base_url": format!("http://127.0.0.1:{}/v1", model.port),
            "api_key":"k","models":["fake-model"]}]})
        .to_string(),
    )
    .unwrap();
    let config = DaemonConfig {
        paths: Paths::new(home.path()),
        default_model: "fake-model".into(),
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
    let stream = UnixStream::connect(fx.daemon.paths.socket()).await.unwrap();
    let (read, mut write) = stream.into_split();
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
    let mut app = Client::connect(&fx.daemon.paths.socket()).await;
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
    let mut client = Client::connect(&daemon.paths.socket()).await;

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

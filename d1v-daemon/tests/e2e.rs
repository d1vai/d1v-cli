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

/// A model that answers each request with the next scripted reply.
struct FakeModel {
    port: u16,
    requests: Arc<Mutex<Vec<Value>>>,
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
            seen.lock()
                .unwrap()
                .push(serde_json::from_slice(&body).unwrap_or(Value::Null));
            let reply = replies
                .next()
                .unwrap_or_else(|| text_reply("(script exhausted)"));
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{reply}"
            );
            let _ = stream.write_all(response.as_bytes()).await;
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

async fn fixture(replies: Vec<String>) -> Fixture {
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let model = fake_model(replies).await;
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
    fx.client.event("turn_finished").await;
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

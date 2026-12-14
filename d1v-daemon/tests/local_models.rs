//! Local and LAN models, end to end over the socket, with no internet and no key: a
//! keyless OpenAI-compatible server on 127.0.0.1 (standing in for Ollama, LM Studio or a
//! vLLM box on the LAN) is added with `providers.save`, its models are discovered with
//! `providers.test` and `models.list` (`GET /v1/models`), and a session runs on it. Before
//! that, the account's default project (PAI) is unreachable and the turn fails at once
//! with a message pointing at local models.

use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use d1v_core::Paths;
use d1v_daemon::{Daemon, DaemonConfig};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, UnixStream, unix::OwnedWriteHalf},
    sync::mpsc,
};

// ---------------------------------------------------------------------------------------
// A keyless local model server

const MODEL_LIST: &str = r#"{"object":"list","data":[{"id":"llama3.2:3b","object":"model"},{"id":"qwen2.5-coder:7b","object":"model"}]}"#;

struct LocalServer {
    port: u16,
    /// Request heads (request line and headers), in order.
    heads: Arc<Mutex<Vec<String>>>,
    /// Bodies of chat requests, in order.
    chats: Arc<Mutex<Vec<Value>>>,
}

impl LocalServer {
    fn base(&self) -> String {
        format!("http://127.0.0.1:{}/v1", self.port)
    }
}

fn text_reply(text: &str) -> String {
    let chunks = [
        json!({"choices":[{"index":0,"delta":{"role":"assistant","content":text}}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],
               "usage":{"prompt_tokens":10,"completion_tokens":5}}),
    ];
    let mut body = String::new();
    for chunk in chunks {
        body.push_str(&format!("data: {chunk}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    body
}

/// Serves `GET /v1/models` and `POST /v1/chat/completions` like Ollama does: no key
/// needed, and a request that carries one anyway is refused, so the test notices.
async fn local_server() -> LocalServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let chats = Arc::new(Mutex::new(Vec::new()));
    let (seen_heads, seen_chats) = (heads.clone(), chats.clone());
    tokio::spawn(async move {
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
            seen_heads.lock().unwrap().push(head.clone());
            let request_line = head.lines().next().unwrap_or_default().to_string();
            let has_key = head.to_lowercase().contains("authorization:");
            let response = if has_key {
                "HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    .to_string()
            } else if request_line.starts_with("GET /v1/models ") {
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{MODEL_LIST}",
                    MODEL_LIST.len()
                )
            } else if request_line.starts_with("POST /v1/chat/completions ") {
                let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                seen_chats.lock().unwrap().push(body);
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{}",
                    text_reply("Hello from a local model.")
                )
            } else {
                "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    .to_string()
            };
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });
    LocalServer { port, heads, chats }
}

/// A local port nothing listens on: connecting is refused at once, like a cloud
/// endpoint while the Mac is offline (no request leaves this machine).
async fn closed_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    port
}

// ---------------------------------------------------------------------------------------
// The client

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

    /// Every notification up to and including the first one that satisfies `done`.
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

    async fn event(&mut self, kind: &str) -> Value {
        let frames = self
            .notes_until(|frame| frame["method"] == "event" && frame["params"]["type"] == kind)
            .await;
        frames.last().unwrap()["params"].clone()
    }
}

async fn create_and_subscribe(client: &mut Client, params: Value) -> String {
    let session = client.call("sessions.create", params).await.unwrap();
    let id = session["id"].as_str().unwrap().to_string();
    client
        .call("events.subscribe", json!({"session_id": id}))
        .await
        .unwrap();
    id
}

async fn start(home: &Path) -> (Daemon, Client) {
    let config = DaemonConfig {
        paths: Paths::new(home),
        default_model: "kimi-k2.6".into(),
        ..DaemonConfig::default()
    };
    let daemon = Daemon::start(config).await.unwrap();
    let client = Client::connect(&daemon.paths.socket()).await;
    (daemon, client)
}

#[tokio::test(flavor = "multi_thread")]
async fn an_offline_account_default_fails_fast_then_a_keyless_local_model_runs_the_session() {
    let server = local_server().await;
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (daemon, mut client) = start(home.path()).await;

    // Signed in earlier: the account's default project (PAI), now unreachable.
    client
        .call(
            "account.set_default_env",
            json!({"project_id": "prj_default", "pai_api_key": "sk-fake-not-sent",
                   "base_url": format!("http://127.0.0.1:{}/v1", closed_port().await)}),
        )
        .await
        .unwrap();
    let id = create_and_subscribe(&mut client, json!({"cwd": project.path()})).await;
    let started = Instant::now();
    client
        .call("sessions.send", json!({"session_id": id, "text": "hello"}))
        .await
        .unwrap();
    let error = client.event("error").await;
    let message = error["message"].as_str().unwrap_or_default();
    assert!(message.contains("can't be reached"), "{error}");
    assert!(message.contains("Model Providers"), "{error}");
    assert_eq!(client.event("turn_finished").await["outcome"], "failed");
    // Not the hour of unreachable retries: one attempt and done.
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "took {:?}",
        started.elapsed()
    );

    // The model's list, keyless, as the app's editor asks for it.
    let tested = client
        .call(
            "providers.test",
            json!({"base_url": server.base(), "protocol": "auto"}),
        )
        .await
        .unwrap();
    assert_eq!(tested["ok"], true, "{tested}");
    let tested_ids: Vec<&str> = tested["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| model["id"].as_str().unwrap())
        .collect();
    assert_eq!(tested_ids, ["llama3.2:3b", "qwen2.5-coder:7b"]);

    // Added without a key and made the default for folders without one.
    let saved = client
        .call(
            "providers.save",
            json!({"name": "Ollama", "base_url": format!("{}/", server.base()),
                   "protocol": "auto", "models": [], "make_default": true}),
        )
        .await
        .unwrap();
    let provider = saved["id"].as_str().unwrap().to_string();

    // `models.list` discovers the endpoint's models and names it the default.
    let listed = client
        .call("models.list", json!({"cwd": project.path()}))
        .await
        .unwrap();
    let ollama = listed["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == provider.as_str())
        .unwrap_or_else(|| panic!("{listed}"))
        .clone();
    assert_eq!(ollama["available"], true, "{ollama}");
    assert_eq!(ollama["base_url"], server.base(), "{ollama}");
    assert_eq!(ollama["models"][0]["id"], "llama3.2:3b", "{ollama}");
    assert_eq!(listed["default"]["provider"], provider.as_str(), "{listed}");
    assert_eq!(listed["default"]["model"], "llama3.2:3b", "{listed}");

    // The same session, which names no model, now runs on the default local model.
    client
        .call("sessions.send", json!({"session_id": id, "text": "again"}))
        .await
        .unwrap();
    let finished = client.event("turn_finished").await;
    assert_eq!(finished["outcome"], "completed", "{finished}");

    // A session that picks the other local model by name.
    let picked = create_and_subscribe(
        &mut client,
        json!({"cwd": project.path(), "provider": provider, "model": "qwen2.5-coder:7b"}),
    )
    .await;
    client
        .call("sessions.send", json!({"session_id": picked, "text": "hi"}))
        .await
        .unwrap();
    let finished = client.event("turn_finished").await;
    assert_eq!(finished["outcome"], "completed", "{finished}");

    let chats = server.chats.lock().unwrap().clone();
    let used: Vec<&str> = chats
        .iter()
        .filter_map(|body| body["model"].as_str())
        .collect();
    assert!(used.contains(&"llama3.2:3b"), "{used:?}");
    assert!(used.contains(&"qwen2.5-coder:7b"), "{used:?}");
    // No key went to the local server, ever (it would have answered 400).
    for head in server.heads.lock().unwrap().iter() {
        assert!(!head.to_lowercase().contains("authorization:"), "{head}");
    }
    // And the providers file holds no key for it.
    let file = std::fs::read_to_string(home.path().join("providers.json")).unwrap();
    let file: Value = serde_json::from_str(&file).unwrap();
    assert_eq!(file["profiles"][0]["api_key"], "", "{file}");
    daemon.shutdown(true).await;
}

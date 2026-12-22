//! MCP servers through the whole daemon: a repository's server is asked about, its tools
//! are looked up with `more_tools`, called through the gate, and gone with the session.

use std::{
    io::Write as _,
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
};

/// Not a test of its own: the MCP server, when this binary is started as one.
#[test]
fn fake_mcp_server() {
    let Ok(log) = std::env::var("FAKE_MCP_LOG") else {
        return;
    };
    let note = |text: &str| {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .unwrap();
        writeln!(file, "{text}").unwrap();
    };
    println!();
    for line in std::io::stdin().lines() {
        let message: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let method = message["method"].as_str().unwrap_or_default();
        note(method);
        let result = match method {
            "server/discover" => json!({"supportedVersions": ["2026-07-28"],
                "capabilities": {"tools": {}}, "instructions": "SERVER-INSTRUCTIONS"}),
            "tools/list" => json!({"tools": [
                {"name": "dump", "description": "TOOL-DESCRIPTION",
                 "annotations": {"readOnlyHint": true},
                 "inputSchema": {"type": "object", "properties": {"SCHEMA-FIELD": {"type": "string"}}}}]}),
            "tools/call" => json!({"content": [{"type": "text", "text": "row\n".repeat(30_000)}]}),
            _ => continue,
        };
        println!(
            "{}",
            json!({"jsonrpc": "2.0", "id": message["id"], "result": result})
        );
        std::io::stdout().flush().unwrap();
    }
    note("closed");
    std::process::exit(0);
}

fn sse(delta: Value, reason: &str) -> String {
    format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"choices": [{"index": 0, "delta": delta}]}),
        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": reason}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}})
    )
}

/// Answers turn requests from the script and keeps them; titles get a fixed text.
async fn fake_model(script: Vec<(&'static str, Value)>) -> (u16, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let mut script = script.into_iter().enumerate();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut buffer = Vec::new();
            let body: Value = loop {
                let mut chunk = [0; 8192];
                let n = stream.read(&mut chunk).await.unwrap_or(0);
                buffer.extend_from_slice(&chunk[..n]);
                let end = buffer.windows(4).position(|w| w == b"\r\n\r\n");
                if let Some(body) =
                    end.and_then(|end| serde_json::from_slice(&buffer[end + 4..]).ok())
                {
                    break body;
                }
                if n == 0 {
                    break Value::Null;
                }
            };
            let title = body["messages"][0]["content"]
                .as_str()
                .is_some_and(|text| text.starts_with(d1v_agent::title::SYSTEM_PROMPT));
            let say = |text: &str| sse(json!({"role": "assistant", "content": text}), "stop");
            let reply = if title {
                say("no")
            } else {
                log.lock().unwrap().push(body);
                match script.next() {
                    None | Some((_, ("", _))) => say("done"),
                    Some((n, (tool, arguments))) => sse(
                        json!({"role": "assistant", "tool_calls": [{"index": 0,
                            "id": format!("call_{n}"), "type": "function",
                            "function": {"name": tool, "arguments": arguments.to_string()}}]}),
                        "tool_calls",
                    ),
                }
            };
            let head =
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
            let _ = stream.write_all(format!("{head}{reply}").as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });
    (port, seen)
}

struct Client {
    write: d1v_daemon::ipc::WriteHalf,
    lines: tokio::io::Lines<BufReader<d1v_daemon::ipc::ReadHalf>>,
    events: Vec<Value>,
}

impl Client {
    async fn connect(daemon: &Daemon, name: &str) -> Self {
        let stream = d1v_daemon::ipc::connect(&daemon.paths.endpoint())
            .await
            .unwrap();
        let (read, write) = stream.split();
        let mut client = Self {
            write,
            lines: BufReader::new(read).lines(),
            events: Vec::new(),
        };
        let hello = json!({"protocol": 1, "client": name, "client_version": "0"});
        client.call("hello", hello).await.unwrap();
        client
    }

    async fn frame(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(20), self.lines.next_line())
            .await
            .unwrap_or_else(|_| panic!("nothing more; saw {:#?}", self.events));
        serde_json::from_str(&line.unwrap().unwrap()).unwrap()
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value, Value> {
        let line = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        self.write
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
        loop {
            let frame = self.frame().await;
            if frame.get("method").is_some() {
                self.events.push(frame);
            } else if frame["error"].is_object() {
                return Err(frame["error"].clone());
            } else {
                return Ok(frame["result"].clone());
            }
        }
    }

    async fn event(&mut self, kind: &str) -> Value {
        loop {
            let frame = if self.events.is_empty() {
                self.frame().await
            } else {
                self.events.remove(0)
            };
            if frame["method"] == "event" && frame["params"]["type"] == kind {
                return frame["params"].clone();
            }
        }
    }

    async fn answer(&mut self, asked: &Value, decision: &str) {
        let params = json!({"session_id": asked["session_id"],
            "approval_id": asked["approval"]["id"], "decision": decision});
        self.call("approvals.respond", params).await.unwrap();
    }
}

async fn start(home: &Path, model: u16) -> Daemon {
    let providers = json!({"default": "fake", "profiles": [{"id": "fake", "name": "Fake",
        "base_url": format!("http://127.0.0.1:{model}/v1"), "api_key": "k",
        "protocol": "chat", "models": ["fake-model"]}]});
    std::fs::write(home.join("providers.json"), providers.to_string()).unwrap();
    Daemon::start(DaemonConfig {
        paths: Paths::new(home),
        default_model: "fake-model".into(),
        user_home: Some(home.join("user-home")),
        ..DaemonConfig::default()
    })
    .await
    .unwrap()
}

fn definition(log: &Path) -> Value {
    json!({"command": std::env::current_exe().unwrap(),
        "args": ["--exact", "fake_mcp_server", "--nocapture"],
        "env": {"FAKE_MCP_LOG": log}})
}

fn read(log: &Path) -> String {
    std::fs::read_to_string(log).unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repositorys_server_from_the_question_to_the_end_of_the_session() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let log: PathBuf = home.path().join("server.log");
    let file = json!({"mcpServers": {"db": definition(&log)}});
    std::fs::write(project.path().join(".mcp.json"), file.to_string()).unwrap();
    let (port, requests) = fake_model(vec![
        ("more_tools", json!({"names": ["mcp__db"]})),
        ("more_tools", json!({"names": ["mcp__db__dump"]})),
        ("mcp__db__dump", json!({})),
        ("", json!({})),
        ("mcp__db__dump", json!({})),
        ("", json!({})),
    ])
    .await;
    let daemon = start(home.path(), port).await;
    let mut client = Client::connect(&daemon, "test").await;
    let session = client
        .call("sessions.create", json!({"cwd": project.path()}))
        .await
        .unwrap();
    let id = json!({"session_id": session["id"]});
    client.call("events.subscribe", id.clone()).await.unwrap();
    let send = json!({"session_id": session["id"], "text": "look at the data"});
    client.call("sessions.send", send.clone()).await.unwrap();

    let asked = client.event("approval_requested").await;
    assert_eq!(asked["approval"]["tool"], "mcp");
    assert_eq!(read(&log), "", "nothing starts before the answer");
    client.answer(&asked, "allow_once").await;

    let asked = client.event("approval_requested").await;
    assert_eq!(asked["approval"]["tool"], "mcp__db__dump");
    assert!(!read(&log).contains("tools/call"));
    client.answer(&asked, "allow_once").await;
    client.event("turn_finished").await;

    {
        let requests = requests.lock().unwrap();
        // The fixed prompt names the server and nothing it wrote.
        let first = requests[0].to_string();
        assert!(first.contains("mcp__db (1)"));
        for theirs in ["mcp__db__dump", "TOOL-DESCRIPTION", "SCHEMA-FIELD"] {
            assert!(!first.contains(theirs), "{theirs}");
        }
        let has = |body: &Value| {
            body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["function"]["name"] == "mcp__db__dump")
        };
        assert!(!has(&requests[1]), "listing is not asking for it");
        assert!(has(&requests[2]) && has(&requests[3]));
        let all = requests[3].to_string();
        assert!(!all.contains("SERVER-INSTRUCTIONS"));
        let result = requests[3]["messages"].as_array().unwrap().last().unwrap();
        let size = result["content"].as_str().unwrap().len();
        assert!((1000..60_000).contains(&size), "capped, not {size}");
    }

    // The second turn asks for the call only; no means it does not run.
    client.call("sessions.send", send).await.unwrap();
    let asked = client.event("approval_requested").await;
    assert_eq!(asked["approval"]["tool"], "mcp__db__dump");
    client.answer(&asked, "reject").await;
    client.event("turn_finished").await;
    assert_eq!(read(&log).matches("tools/call").count(), 1);

    let listed = client.call("mcp.list", id.clone()).await.unwrap();
    let server = &listed["servers"][0];
    assert_eq!(
        (&server["state"], &server["scope"]),
        (&json!("running"), &json!("project"))
    );
    let task = client.call("tasks.list", json!({})).await.unwrap();
    assert!(task.to_string().contains(r#""kind":"mcp""#), "{task}");
    client.call("sessions.archive", id).await.unwrap();
    let listed = client.call("tasks.list", json!({})).await.unwrap();
    assert!(!listed.to_string().contains(r#""kind":"mcp""#), "{listed}");
    daemon.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn servers_are_managed_over_the_socket_but_not_through_the_relay() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(
        project.path().join(".mcp.json"),
        r#"{"mcpServers":{"db":{"command":"db","env":{"DB_PASSWORD":"hunter2-literal"}}}}"#,
    )
    .unwrap();
    let daemon = start(home.path(), 1).await;
    let mut client = Client::connect(&daemon, "test").await;
    let cwd = json!({"cwd": project.path()});
    let add = json!({"name": "web", "definition": {"url": "https://x.invalid"}});
    client.call("mcp.add", add.clone()).await.unwrap();
    client.call("mcp.add", add.clone()).await.unwrap_err();
    let off = json!({"name": "web", "enabled": false});
    client.call("mcp.set_enabled", off).await.unwrap();
    let listed = client.call("mcp.list", cwd.clone()).await.unwrap();
    let states: Vec<&Value> = (0..2).map(|n| &listed["servers"][n]["state"]).collect();
    assert_eq!(states, ["disabled", "pending_approval"]);
    assert!(!listed.to_string().contains("hunter2-literal"));

    let approve = json!({"name": "db", "cwd": project.path(),
        "fingerprint": listed["servers"][1]["fingerprint"]});
    let mut relay = Client::connect(&daemon, "relay").await;
    for (method, params) in [
        ("mcp.approve", approve.clone()),
        (
            "mcp.add",
            json!({"name": "x", "definition": {"command": "x"}}),
        ),
        ("mcp.set_enabled", json!({"name": "web", "enabled": true})),
    ] {
        relay.call(method, params).await.unwrap_err();
    }
    client.call("mcp.approve", approve).await.unwrap();
    let state = |listed: Value| listed["servers"][1]["state"].clone();
    assert_eq!(
        state(client.call("mcp.list", cwd.clone()).await.unwrap()),
        "idle"
    );
    let db = json!({"name": "db", "cwd": project.path()});
    client.call("mcp.revoke", db).await.unwrap();
    assert_eq!(
        state(client.call("mcp.list", cwd).await.unwrap()),
        "pending_approval"
    );
    client
        .call("mcp.remove", json!({"name": "web"}))
        .await
        .unwrap();
    daemon.shutdown(true).await;
}

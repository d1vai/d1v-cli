//! Session options of the "new session" bar over the socket: worktrees, model and
//! effort, permission presets changed mid-turn, `models.list`, and the project
//! environment (`env.status`, `env.merge`). A scripted model behind a local HTTP server
//! answers chat requests and `GET /models`.

use std::{
    path::{Path, PathBuf},
    process::Command,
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

// ---------------------------------------------------------------------------------------
// The fake model

struct FakeModel {
    port: u16,
    /// Bodies of chat requests, in order.
    requests: Arc<Mutex<Vec<Value>>>,
    /// Request lines of `GET .../models`.
    listings: Arc<Mutex<Vec<String>>>,
}

impl FakeModel {
    fn base(&self) -> String {
        format!("http://127.0.0.1:{}/v1", self.port)
    }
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

fn tool_reply(call_id: &str, name: &str, arguments: Value) -> String {
    sse(&[
        json!({"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{
            "index":0,"id":call_id,"type":"function",
            "function":{"name":name,"arguments":arguments.to_string()}}]}}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],
               "usage":{"prompt_tokens":10,"completion_tokens":5}}),
    ])
}

const MODEL_LIST: &str = r#"{"object":"list","data":[{"id":"fake-model"},{"id":"o4-mini","name":"o4 mini"},{"id":"kimi-k2.6"}]}"#;

async fn fake_model(replies: Vec<String>) -> FakeModel {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let listings = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let seen_listings = listings.clone();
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
            let request_line = head.lines().next().unwrap_or_default().to_string();
            let response = if request_line.starts_with("GET ") {
                let ok = request_line.contains("/models ")
                    && head.to_lowercase().contains("authorization: bearer");
                seen_listings.lock().unwrap().push(request_line);
                if ok {
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{MODEL_LIST}",
                        MODEL_LIST.len()
                    )
                } else {
                    "HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        .to_string()
                }
            } else {
                let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                seen.lock().unwrap().push(body);
                let reply = replies
                    .next()
                    .unwrap_or_else(|| text_reply("(script exhausted)"));
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{reply}"
                )
            };
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });
    FakeModel {
        port,
        requests,
        listings,
    }
}

// ---------------------------------------------------------------------------------------
// The client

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

fn is_event(frame: &Value, kind: &str) -> bool {
    frame["method"] == "event" && frame["params"]["type"] == kind
}

// ---------------------------------------------------------------------------------------
// The fixture

struct Fixture {
    daemon: Daemon,
    client: Client,
    model: FakeModel,
    home: PathBuf,
    project: PathBuf,
    _home: tempfile::TempDir,
    _project: tempfile::TempDir,
}

/// A daemon whose default profile `fake` speaks Chat Completions to the fake model. A
/// second profile `listed` has no model list, so `models.list` asks the endpoint.
async fn fixture(replies: Vec<String>) -> Fixture {
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let model = fake_model(replies).await;
    std::fs::write(
        home.path().join("providers.json"),
        json!({"default":"fake","profiles":[
            {"id":"fake","name":"Fake","base_url": model.base(),"protocol":"chat",
             "api_key":"k","models":["fake-model","o4-mini"]},
            {"id":"listed","name":"Listed","base_url": model.base(),"protocol":"chat",
             "api_key":"k2"},
            {"id":"nokey","name":"No key","base_url": model.base(),
             "api_key_env":"D1V_TEST_UNSET_KEY_VARIABLE"},
        ]})
        .to_string(),
    )
    .unwrap();
    let config = DaemonConfig {
        paths: Paths::new(home.path()),
        default_model: "fake-model".into(),
        ..DaemonConfig::default()
    };
    let daemon = Daemon::start(config).await.unwrap();
    let client = Client::connect(&daemon.paths.endpoint()).await;
    Fixture {
        daemon,
        client,
        model,
        home: d1v_core::paths::simplify_verbatim(home.path().canonicalize().unwrap()),
        project: d1v_core::paths::simplify_verbatim(project.path().canonicalize().unwrap()),
        _home: home,
        _project: project,
    }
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

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// A repository with one commit and a `web` subdirectory.
fn init_repo(dir: &Path) {
    git(dir, &["init", "--quiet", "-b", "main"]);
    std::fs::create_dir_all(dir.join("web")).unwrap();
    std::fs::write(dir.join("web/index.html"), "<p>hi</p>\n").unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "--quiet", "-m", "init"]);
}

// ---------------------------------------------------------------------------------------
// Tests

#[tokio::test(flavor = "multi_thread")]
async fn worktree_sessions_run_inside_their_worktree_and_archive_safely() {
    let mut fx = fixture(vec![
        tool_reply("call_w1", "shell", json!({"command": "pwd > where.txt"})),
        text_reply("Done."),
    ])
    .await;
    init_repo(&fx.project);
    let web = fx.project.join("web");

    let (session, id) = create_and_subscribe(
        &mut fx.client,
        json!({"cwd": web, "title": "Isolated work", "worktree": true,
               "preset": "full_access"}),
    )
    .await;
    let top = fx.home.join("worktrees").join(&id);
    println!("SessionInfo example: {session:#}");
    assert_eq!(session["worktree"], true);
    assert_eq!(session["cwd"], json!(top.join("web")));
    assert_eq!(session["project_root"], json!(fx.project));
    assert_eq!(session["branch"], "d1v/isolated-work");
    assert!(
        top.join("web/index.html").is_file(),
        "the worktree is checked out"
    );
    assert_eq!(
        git(&top, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "d1v/isolated-work"
    );

    fx.client
        .call(
            "sessions.send",
            json!({"session_id": id, "text": "where are you?"}),
        )
        .await
        .unwrap();
    let result = fx.client.event("tool_result").await;
    assert_eq!(result["status"], "ok", "{result}");
    fx.client.event("turn_finished").await;
    let written = std::fs::read_to_string(top.join("web/where.txt")).unwrap();
    // Windows: Git Bash's `pwd` prints an MSYS path (`/c/...`, or `/tmp/...` for the
    // temp folder); `cygpath -w` turns it back.
    #[cfg(windows)]
    let written = {
        let out = std::process::Command::new(&d1v_core::Shell::system().program)
            .args(["-c", &format!("cygpath -w '{}'", written.trim())])
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    assert_eq!(
        PathBuf::from(written.trim()).canonicalize().unwrap(),
        top.join("web").canonicalize().unwrap()
    );
    assert!(
        !web.join("where.txt").exists(),
        "the original checkout is untouched"
    );

    // After the turn the git metadata refresh keeps the original project root.
    let got = fx
        .client
        .call("sessions.get", json!({"session_id": id}))
        .await
        .unwrap();
    assert_eq!(got["session"]["project_root"], json!(fx.project));
    assert_eq!(got["session"]["branch"], "d1v/isolated-work");

    // Dirty (an untracked file): archived, but the worktree stays.
    let archived = fx
        .client
        .call("sessions.archive", json!({"session_id": id}))
        .await
        .unwrap();
    assert_eq!(archived["state"], "archived");
    assert_eq!(archived["worktree_kept"], true);
    assert_eq!(archived["path"], json!(top));
    assert!(top.join("web/where.txt").is_file());

    // A clean worktree is removed, and its branch with it.
    let clean = fx
        .client
        .call(
            "sessions.create",
            json!({"cwd": fx.project, "title": "Clean one", "worktree": true}),
        )
        .await
        .unwrap();
    let clean_id = clean["id"].as_str().unwrap().to_string();
    let clean_top = fx.home.join("worktrees").join(&clean_id);
    assert_eq!(clean["cwd"], json!(clean_top));
    assert!(clean_top.is_dir());
    let archived = fx
        .client
        .call("sessions.archive", json!({"session_id": clean_id}))
        .await
        .unwrap();
    assert_eq!(archived["worktree_kept"], false);
    assert!(archived.get("path").is_none());
    assert!(!clean_top.exists());
    assert!(
        !git(&fx.project, &["branch", "--list", "d1v/clean-one"]).contains("clean-one"),
        "the branch without commits is deleted"
    );

    // A worktree with a commit of its own is kept.
    let committed = fx
        .client
        .call(
            "sessions.create",
            json!({"cwd": fx.project, "title": "Committed", "worktree": true}),
        )
        .await
        .unwrap();
    let committed_id = committed["id"].as_str().unwrap().to_string();
    let committed_top = fx.home.join("worktrees").join(&committed_id);
    std::fs::write(committed_top.join("new.txt"), "x").unwrap();
    git(&committed_top, &["add", "."]);
    git(&committed_top, &["commit", "--quiet", "-m", "work"]);
    let archived = fx
        .client
        .call("sessions.archive", json!({"session_id": committed_id}))
        .await
        .unwrap();
    assert_eq!(archived["worktree_kept"], true);
    assert!(committed_top.join("new.txt").is_file());

    // Not a git repository: refused.
    let plain = tempfile::tempdir().unwrap();
    let error = fx
        .client
        .call(
            "sessions.create",
            json!({"cwd": plain.path().canonicalize().unwrap(), "title": "x", "worktree": true}),
        )
        .await
        .unwrap_err();
    assert_eq!(error["code"], "invalid_params", "{error}");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("not inside a git repository")
    );
    fx.daemon.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn preset_applies_immediately_but_model_switch_waits_for_next_turn() {
    let mut fx = fixture(vec![
        tool_reply("call_p1", "shell", json!({"command": "echo one > one.txt"})),
        tool_reply("call_p2", "shell", json!({"command": "echo two > two.txt"})),
        text_reply("Both written."),
        text_reply("Next turn."),
    ])
    .await;
    let (session, id) = create_and_subscribe(
        &mut fx.client,
        json!({"cwd": fx.project, "title": "Preset switch", "preset": "ask",
               "provider": "fake", "model": "fake-model"}),
    )
    .await;
    assert!(session.get("effort").is_none());
    fx.client
        .call(
            "sessions.send",
            json!({"session_id": id, "text": "write both"}),
        )
        .await
        .unwrap();

    let asked = fx.client.event("approval_requested").await;
    // While the first call waits: full access, another model, high effort.
    let updated = fx
        .client
        .call(
            "sessions.update",
            json!({"session_id": id, "preset": "full_access", "model": "o4-mini",
                   "effort": "high"}),
        )
        .await
        .unwrap();
    assert_eq!(updated["preset"], "full_access");
    assert_eq!(updated["model"], "o4-mini");
    assert_eq!(updated["effort"], "high");
    fx.client
        .call(
            "approvals.respond",
            json!({"session_id": id, "approval_id": asked["approval"]["id"],
                   "decision": "allow_once"}),
        )
        .await
        .unwrap();

    let frames = fx
        .client
        .notes_until(|frame| is_event(frame, "turn_finished"))
        .await;
    let changed: Vec<&Value> = frames
        .iter()
        .filter(|frame| frame["method"] == "session.changed" && frame["params"]["id"] == id)
        .collect();
    assert!(
        changed
            .iter()
            .any(|frame| frame["params"]["preset"] == "full_access"
                && frame["params"]["effort"] == "high"),
        "session.changed carries the new options: {changed:#?}"
    );
    assert!(
        !frames
            .iter()
            .any(|frame| is_event(frame, "approval_requested")),
        "the second command ran without asking"
    );
    let results: Vec<&Value> = frames
        .iter()
        .filter(|frame| is_event(frame, "tool_result"))
        .collect();
    assert_eq!(results.len(), 2);
    assert!(
        results
            .iter()
            .all(|frame| frame["params"]["status"] == "ok")
    );
    assert!(fx.project.join("one.txt").is_file());
    assert!(fx.project.join("two.txt").is_file());

    let requests = fx.model.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0]["model"], "fake-model");
    assert!(requests[0].get("reasoning_effort").is_none());
    assert_eq!(requests[1]["model"], "fake-model");
    assert_eq!(requests[2]["model"], "fake-model");
    fx.client
        .call("sessions.send", json!({"session_id":id,"text":"continue"}))
        .await
        .unwrap();
    fx.client.event("turn_finished").await;
    let requests = fx.model.requests.lock().unwrap().clone();
    assert_eq!(requests[3]["model"], "o4-mini");
    assert_eq!(requests[3]["reasoning_effort"], "high");
    fx.daemon.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn effort_from_creation_reaches_the_request_and_unsupported_models_get_none() {
    let mut fx = fixture(vec![text_reply("Hi."), text_reply("Hi again.")]).await;
    let (session, id) = create_and_subscribe(
        &mut fx.client,
        json!({"cwd": fx.project, "title": "Effort", "provider": "fake",
               "model": "o4-mini", "effort": "low"}),
    )
    .await;
    assert_eq!(session["effort"], "low");
    assert_eq!(session["worktree"], false);
    fx.client
        .call("sessions.send", json!({"session_id": id, "text": "hi"}))
        .await
        .unwrap();
    fx.client.event("turn_finished").await;

    // A model without reasoning: the effort stays on the session but is not sent.
    fx.client
        .call(
            "sessions.update",
            json!({"session_id": id, "model": "fake-model"}),
        )
        .await
        .unwrap();
    fx.client
        .call("sessions.send", json!({"session_id": id, "text": "again"}))
        .await
        .unwrap();
    fx.client.event("turn_finished").await;
    let requests = fx.model.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["model"], "o4-mini");
    assert_eq!(requests[0]["reasoning_effort"], "low");
    assert_eq!(requests[1]["model"], "fake-model");
    assert!(requests[1].get("reasoning_effort").is_none());
    fx.daemon.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn models_list_and_the_project_environment() {
    let mut fx = fixture(vec![]).await;
    let cwd = fx.project.to_string_lossy().into_owned();

    // No .env yet: PAI is listed but unavailable, profiles are listed.
    let listed = fx
        .client
        .call("models.list", json!({"cwd": cwd}))
        .await
        .unwrap();
    let providers = listed["providers"].as_array().unwrap();
    assert_eq!(providers.len(), 4);
    let pai = &providers[0];
    assert_eq!(pai["id"], Value::Null);
    assert_eq!(pai["kind"], "pai");
    assert_eq!(pai["available"], false);
    assert!(pai["reason"].as_str().unwrap().contains("D1V_PAI_API_KEY"));
    assert!(!pai["models"].as_array().unwrap().is_empty());
    let fake = &providers[1];
    assert_eq!(fake["id"], "fake");
    assert_eq!(fake["kind"], "profile");
    assert_eq!(fake["available"], true);
    assert_eq!(fake["reason"], Value::Null);
    assert_eq!(fake["protocol"], "chat");
    assert_eq!(
        fake["models"],
        json!([
            {"id":"fake-model","name":null,"supports_effort":false},
            {"id":"o4-mini","name":null,"supports_effort":true},
        ])
    );
    // A profile without a model list asks the endpoint.
    let from_endpoint = &providers[2];
    assert_eq!(from_endpoint["id"], "listed");
    assert_eq!(
        from_endpoint["models"],
        json!([
            {"id":"fake-model","name":null,"supports_effort":false},
            {"id":"o4-mini","name":"o4 mini","supports_effort":true},
            {"id":"kimi-k2.6","name":null,"supports_effort":false},
        ])
    );
    let missing = &providers[3];
    assert_eq!(missing["available"], false);
    assert!(
        missing["reason"]
            .as_str()
            .unwrap()
            .contains("D1V_TEST_UNSET_KEY_VARIABLE")
    );
    // Without PAI the default is the default profile.
    assert_eq!(
        listed["default"],
        json!({"provider": "fake", "model": "fake-model"})
    );
    assert_eq!(fx.model.listings.lock().unwrap().len(), 1);

    // env.status / env.merge round trip.
    let status = fx
        .client
        .call("env.status", json!({"cwd": cwd}))
        .await
        .unwrap();
    assert_eq!(
        status,
        json!({"env_file": false, "project_id": null, "has_pai_key": false, "keys": []})
    );
    std::fs::write(
        fx.project.join(".env"),
        "# mine\nLOCAL=1\nD1V_PROJECT_ID=old\n",
    )
    .unwrap();
    let merged = fx
        .client
        .call(
            "env.merge",
            json!({"cwd": cwd, "mode": "fill", "variables": [
                {"key": "D1V_PAI_API_KEY", "value": "pai-test-key"},
                {"key": "D1V_PAI_BASE_URL", "value": fx.model.base()},
                {"key": "D1V_PROJECT_ID", "value": "prj_new"},
            ]}),
        )
        .await
        .unwrap();
    println!("env.merge example: {merged:#}");
    assert_eq!(
        merged,
        json!({"added": ["D1V_PAI_API_KEY", "D1V_PAI_BASE_URL"], "replaced": [],
               "kept": ["D1V_PROJECT_ID"]})
    );
    let merged = fx
        .client
        .call(
            "env.merge",
            json!({"cwd": cwd, "mode": "replace", "variables": [
                {"key": "D1V_PROJECT_ID", "value": "prj_new"},
            ]}),
        )
        .await
        .unwrap();
    assert_eq!(
        merged,
        json!({"added": [], "replaced": ["D1V_PROJECT_ID"], "kept": []})
    );
    let status = fx
        .client
        .call("env.status", json!({"cwd": cwd}))
        .await
        .unwrap();
    assert_eq!(
        status,
        json!({"env_file": true, "project_id": "prj_new", "has_pai_key": true,
               "keys": ["LOCAL", "D1V_PROJECT_ID", "D1V_PAI_API_KEY", "D1V_PAI_BASE_URL"]})
    );
    assert!(!status.to_string().contains("pai-test-key"));
    let text = std::fs::read_to_string(fx.project.join(".env")).unwrap();
    assert!(
        text.starts_with("# mine\nLOCAL=1\nD1V_PROJECT_ID=prj_new\n"),
        "{text}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(fx.project.join(".env"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    assert!(d1v_core::secure::is_private(&fx.project.join(".env")).unwrap());

    // Now PAI is available, lists the endpoint's models and is the default.
    let listed = fx
        .client
        .call("models.list", json!({"cwd": cwd}))
        .await
        .unwrap();
    println!("models.list example (with PAI): {listed:#}");
    let pai = &listed["providers"][0];
    assert_eq!(pai["available"], true);
    assert_eq!(pai["reason"], Value::Null);
    assert_eq!(pai["models"][1]["id"], "o4-mini");
    assert_eq!(
        listed["default"],
        json!({"provider": null, "model": "fake-model"})
    );
    // The PAI key is new, so one more listing, and PAI's public catalog is asked for
    // once (this endpoint has none); the profile's list came from the cache.
    let requests = || -> (usize, usize) {
        let lines = fx.model.listings.lock().unwrap();
        let public = lines
            .iter()
            .filter(|line| line.contains("/api/public/models "))
            .count();
        (lines.len() - public, public)
    };
    assert_eq!(requests(), (2, 1));
    fx.client
        .call("models.list", json!({"cwd": cwd}))
        .await
        .unwrap();
    assert_eq!(requests(), (2, 1));

    // No folder: PAI unavailable with its own reason.
    let listed = fx
        .client
        .call("models.list", json!({"cwd": null}))
        .await
        .unwrap();
    assert_eq!(listed["providers"][0]["available"], false);
    println!("models.list example: {listed:#}");
    println!("env.status example: {status:#}");
    fx.daemon.shutdown(true).await;
}

// ---------------------------------------------------------------------------------------
// Importing conversations from other agents

fn transcript_line(kind: &str, text: &str, at: &str, cwd: &Path) -> String {
    let message = if kind == "user" {
        json!({"role": "user", "content": text})
    } else {
        json!({"role": "assistant", "model": "m", "content": [{"type": "text", "text": text}]})
    };
    format!(
        "{}\n",
        json!({"type": kind, "isSidechain": false, "message": message, "timestamp": at,
               "cwd": cwd.to_string_lossy(), "gitBranch": "main"})
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn imported_conversations_continue_and_import_only_what_is_new() {
    let model = fake_model(vec![text_reply("Continuing.")]).await;
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let project_dir = d1v_core::paths::simplify_verbatim(project.path().canonicalize().unwrap());
    let daemon_home = tempfile::tempdir().unwrap();
    std::fs::write(
        daemon_home.path().join("providers.json"),
        json!({"default":"fake","profiles":[{"id":"fake","name":"Fake","base_url": model.base(),
            "protocol":"chat","api_key":"k","models":["fake-model"]}]})
        .to_string(),
    )
    .unwrap();
    let folder = home.path().join(".claude/projects/-work-app");
    std::fs::create_dir_all(folder.join("abc/subagents")).unwrap();
    let file = folder.join("abc.jsonl");
    let mut lines = String::new();
    for index in 0..12 {
        lines.push_str(&transcript_line(
            "user",
            &format!("question {index}"),
            &format!("2026-12-01T10:{index:02}:00Z"),
            &project_dir,
        ));
        lines.push_str(&transcript_line(
            "assistant",
            &format!("answer {index}"),
            &format!("2026-12-01T10:{index:02}:30Z"),
            &project_dir,
        ));
    }
    lines.push_str(&format!(
        "{}\n",
        json!({"type":"custom-title","customTitle":"Build the app","sessionId":"abc"})
    ));
    std::fs::write(&file, &lines).unwrap();
    std::fs::write(folder.join("abc/subagents/agent-1.jsonl"), &lines).unwrap();

    let daemon = Daemon::start(DaemonConfig {
        paths: Paths::new(daemon_home.path()),
        default_model: "fake-model".into(),
        user_home: Some(home.path().to_path_buf()),
        ..DaemonConfig::default()
    })
    .await
    .unwrap();
    let mut client = Client::connect(&daemon.paths.endpoint()).await;

    let scan = client
        .call("sessions.import_scan", json!({"source": "claude_code"}))
        .await
        .unwrap();
    let candidates = scan["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 1, "{scan}");
    assert_eq!(candidates[0]["source_id"], "abc");
    assert_eq!(candidates[0]["title"], "Build the app");
    assert!(candidates[0].get("session_id").is_none());

    let imported = client
        .call(
            "sessions.import",
            json!({"source": "claude_code", "source_ids": ["abc", "missing"]}),
        )
        .await
        .unwrap();
    let results = imported["results"].as_array().unwrap();
    assert_eq!(results[0]["status"], "created", "{imported}");
    assert_eq!(results[0]["messages"], 20);
    assert_eq!(results[1]["status"], "failed");
    let id = results[0]["session_id"].as_str().unwrap().to_string();
    let session = client
        .call("sessions.get", json!({"session_id": id}))
        .await
        .unwrap();
    assert_eq!(session["session"]["title"], "Build the app");
    assert_eq!(
        session["session"]["cwd"],
        project_dir.to_string_lossy().as_ref()
    );

    // The conversation continues: the model sees the imported exchanges.
    client
        .call("events.subscribe", json!({"session_id": id}))
        .await
        .unwrap();
    client
        .call(
            "sessions.send",
            json!({"session_id": id, "text": "And now?"}),
        )
        .await
        .unwrap();
    // Subscribing replays the imported turns first: wait for the new one.
    let mut asked = false;
    let frames = client
        .notes_until(|frame| {
            asked |= frame["params"]["text"] == "And now?";
            asked && is_event(frame, "turn_finished")
        })
        .await;
    let request = model
        .requests
        .lock()
        .unwrap()
        .last()
        .cloned()
        .unwrap_or_else(|| panic!("no model request; saw {frames:#?}"));
    let sent = request["messages"].to_string();
    assert!(
        sent.contains("question 2") && sent.contains("answer 11"),
        "{sent}"
    );
    assert!(
        !sent.contains("question 1\""),
        "only the last 20 messages: {sent}"
    );

    // Nothing new: unchanged, and the scan says so.
    let again = client
        .call(
            "sessions.import",
            json!({"source": "claude_code", "source_ids": ["abc"]}),
        )
        .await
        .unwrap();
    assert_eq!(again["results"][0]["status"], "unchanged", "{again}");

    // Two new messages at the source: only those are appended, to the same session.
    let mut more = lines.clone();
    more.push_str(&transcript_line(
        "user",
        "question 12",
        "2026-12-02T09:00:00Z",
        &project_dir,
    ));
    more.push_str(&transcript_line(
        "assistant",
        "answer 12",
        "2026-12-02T09:00:30Z",
        &project_dir,
    ));
    tokio::time::sleep(Duration::from_millis(20)).await;
    std::fs::write(&file, more).unwrap();
    let scan = client
        .call("sessions.import_scan", json!({"source": "claude_code"}))
        .await
        .unwrap();
    assert_eq!(scan["candidates"][0]["session_id"], id.as_str());
    assert_eq!(scan["candidates"][0]["new_messages"], 2, "{scan}");
    let update = client
        .call(
            "sessions.import",
            json!({"source": "claude_code", "source_ids": ["abc"]}),
        )
        .await
        .unwrap();
    assert_eq!(update["results"][0]["status"], "updated", "{update}");
    assert_eq!(update["results"][0]["session_id"], id.as_str());
    assert_eq!(update["results"][0]["messages"], 2);
    let events = client
        .call("events.list", json!({"session_id": id}))
        .await
        .unwrap();
    let texts: Vec<String> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["type"] == "message" && event["source"]["kind"] == "user")
        .map(|event| event["text"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        texts
            .iter()
            .filter(|text| text.as_str() == "question 11")
            .count(),
        1
    );
    assert_eq!(texts.last().map(String::as_str), Some("question 12"));
    daemon.shutdown(true).await;
}

/// `bare` is chosen at creation, stored, and goes with the conversation into a fork.
#[tokio::test(flavor = "multi_thread")]
async fn a_bare_session_stays_bare_and_so_do_its_forks() {
    let mut fx = fixture(vec![]).await;
    let cwd = fx.project.clone();
    let plain = fx
        .client
        .call("sessions.create", json!({"cwd": cwd}))
        .await
        .unwrap();
    assert!(plain.get("bare").is_none(), "sent only when true: {plain}");
    let bare = fx
        .client
        .call("sessions.create", json!({"cwd": cwd, "bare": true}))
        .await
        .unwrap();
    assert_eq!(bare["bare"], true);
    let stored = fx
        .client
        .call("sessions.get", json!({"session_id": bare["id"]}))
        .await
        .unwrap();
    assert_eq!(stored["session"]["bare"], true);
    let fork = fx
        .client
        .call("sessions.fork", json!({"session_id": bare["id"]}))
        .await
        .unwrap();
    assert_eq!(fork["bare"], true);
    fx.daemon.shutdown(true).await;
}

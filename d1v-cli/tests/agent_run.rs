//! `d1v agent run` as a script sees it: the real binary against the real daemon, with a
//! scripted model behind a local HTTP server. Homes are temporary; nothing leaves the machine.
#![cfg(unix)]

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use d1v_daemon::{Daemon, DaemonConfig};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

// ---------------------------------------------------------------------------------------
// The model

enum Reply {
    Text(&'static str),
    Tool(&'static str, Value),
    /// Holds the request open without an answer.
    Hang,
    /// Refuses the request.
    Refuse,
}

struct Model {
    port: u16,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl Model {
    fn new(respond: impl Fn(&Value) -> Reply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests: Arc<Mutex<Vec<Value>>> = Arc::default();
        let seen = requests.clone();
        let respond = Arc::new(respond);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (seen, respond) = (seen.clone(), respond.clone());
                std::thread::spawn(move || serve(stream, &seen, &*respond));
            }
        });
        Self { port, requests }
    }

    /// Answers the requests in order, then keeps repeating the last text.
    fn script(replies: Vec<Reply>) -> Self {
        let replies = Mutex::new(replies.into_iter());
        Self::new(move |_| {
            let next = replies.lock().unwrap().next();
            next.unwrap_or(Reply::Text("(script exhausted)"))
        })
    }

    fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }

    fn wait_for_requests(&self, count: usize) {
        wait(|| self.requests.lock().unwrap().len() >= count);
    }
}

fn serve(
    mut stream: TcpStream,
    seen: &Mutex<Vec<Value>>,
    respond: &(dyn Fn(&Value) -> Reply + Send + Sync),
) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut length = 0;
    let mut line = String::new();
    while reader.read_line(&mut line).is_ok_and(|n| n > 0) && line != "\r\n" {
        if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
        line.clear();
    }
    let mut body = vec![0; length];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    let Ok(body) = serde_json::from_slice::<Value>(&body) else {
        return;
    };
    // Title requests have no tools and are not part of any script.
    let reply = if body["tools"].as_array().is_none_or(Vec::is_empty) {
        Reply::Text("A title")
    } else {
        let reply = respond(&body);
        seen.lock().unwrap().push(body);
        reply
    };
    let (delta, finish) = match reply {
        Reply::Text(text) => (json!({"role": "assistant", "content": text}), "stop"),
        Reply::Tool(name, arguments) => (
            json!({"role": "assistant", "tool_calls": [{"index": 0, "id": format!("call_{name}"),
                "type": "function",
                "function": {"name": name, "arguments": arguments.to_string()}}]}),
            "tool_calls",
        ),
        Reply::Hang => {
            // Until the daemon gives up the request.
            let _ = stream.read(&mut [0; 1]);
            return;
        }
        Reply::Refuse => {
            let body = r#"{"error":{"message":"bad model","type":"invalid_request_error"}}"#;
            let _ = write!(
                stream,
                "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            return;
        }
    };
    let chunks = [
        json!({"choices": [{"index": 0, "delta": delta}]}),
        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": finish}],
               "usage": {"prompt_tokens": 10, "completion_tokens": 5}}),
    ];
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n\
         data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        chunks[0], chunks[1]
    );
}

fn wait(mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "condition not met in time");
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ---------------------------------------------------------------------------------------
// The fixture

struct Fixture {
    model: Model,
    /// The daemon's root. Under /tmp: a Unix socket path has to be short.
    root: tempfile::TempDir,
    home: tempfile::TempDir,
    project: PathBuf,
    _project: tempfile::TempDir,
    runtime: tokio::runtime::Runtime,
    daemon: Option<Daemon>,
}

/// Homes and a provider profile, with no daemon running.
fn stopped(model: Model) -> Fixture {
    let root = tempfile::Builder::new()
        .prefix("d1v-run")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::write(
        root.path().join("providers.json"),
        json!({"default": "fake", "profiles": [{"id": "fake", "name": "Fake",
            "base_url": format!("http://127.0.0.1:{}/v1", model.port),
            "api_key": "k", "protocol": "chat", "models": ["fake-model"]}]})
        .to_string(),
    )
    .unwrap();
    let project = tempfile::tempdir().unwrap();
    Fixture {
        model,
        root,
        home: tempfile::tempdir().unwrap(),
        project: project.path().canonicalize().unwrap(),
        _project: project,
        runtime: tokio::runtime::Runtime::new().unwrap(),
        daemon: None,
    }
}

fn running(model: Model) -> Fixture {
    let mut fx = stopped(model);
    let mut config = DaemonConfig {
        default_model: "fake-model".into(),
        user_home: Some(fx.home.path().to_path_buf()),
        ..DaemonConfig::default()
    };
    config.paths.root = fx.root.path().to_path_buf();
    fx.daemon = Some(fx.runtime.block_on(Daemon::start(config)).unwrap());
    fx
}

impl Fixture {
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_d1v"));
        command
            .args(["agent", "run"])
            .args(args)
            .current_dir(&self.project)
            .env("HOME", self.home.path())
            .env("D1V_LOCAL_HOME", self.root.path())
            .env("D1V_LANG", "en")
            .env_remove("D1V_FORMAT")
            .env_remove("D1V_BASE_URL")
            .env_remove("D1V_LOG_FILE")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn run_with_stdin(&self, args: &[&str], input: &str) -> Output {
        let mut child = self.command(args).stdin(Stdio::piped()).spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    /// `--format json` with these arguments: the exit code and the object.
    fn json(&self, args: &[&str]) -> (i32, Value) {
        let output = self.run(&[&["--format", "json"], args].concat());
        let value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|error| panic!("{error}: {output:?}"));
        (code(&output), value)
    }

    /// One request to the daemon over a connection of its own.
    fn rpc(&self, method: &str, params: Value) -> Value {
        let endpoint = d1v_daemon_paths(self.root.path());
        self.runtime.block_on(async {
            let stream = d1v_daemon::ipc::connect(&endpoint).await.unwrap();
            let (read, mut write) = stream.split();
            let mut lines = tokio::io::BufReader::new(read).lines();
            let hello = json!({"protocol": 1, "client": "test", "client_version": "0"});
            let mut result = Value::Null;
            for (id, method, params) in [(1, "hello", hello), (2, method, params)] {
                let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
                write
                    .write_all(format!("{line}\n").as_bytes())
                    .await
                    .unwrap();
                loop {
                    let line = lines.next_line().await.unwrap().unwrap();
                    let frame: Value = serde_json::from_str(&line).unwrap();
                    if frame["id"] == id && frame.get("method").is_none() {
                        assert!(frame["error"].is_null(), "{frame}");
                        result = frame["result"].clone();
                        break;
                    }
                }
            }
            result
        })
    }

    fn events(&self, session: &Value) -> Vec<Value> {
        self.rpc("events.list", json!({"session_id": session}))["events"]
            .as_array()
            .unwrap()
            .clone()
    }

    fn sessions(&self) -> Vec<Value> {
        self.rpc("sessions.list", json!({}))["sessions"]
            .as_array()
            .unwrap()
            .clone()
    }

    /// The one session's last event is an interrupted turn, and nothing runs.
    fn assert_interrupted(&self) {
        let sessions = self.sessions();
        assert_eq!(sessions.len(), 1);
        wait(|| self.sessions()[0]["state"] == "idle");
        let events = self.events(&sessions[0]["id"]);
        let finished: Vec<&Value> = events
            .iter()
            .filter(|event| event["type"] == "turn_finished")
            .collect();
        assert_eq!(finished.len(), 1, "{events:#?}");
        assert_eq!(finished[0]["outcome"], "interrupted");
    }
}

fn d1v_daemon_paths(root: &Path) -> PathBuf {
    root.join("run/d1vd.sock")
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(daemon) = self.daemon.take() {
            self.runtime.block_on(daemon.shutdown(true));
        }
    }
}

fn code(output: &Output) -> i32 {
    output
        .status
        .code()
        .unwrap_or_else(|| panic!("killed: {output:?}"))
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

fn signal(child: &Child, signal: libc::c_int) {
    // SAFETY: a signal to a child that has not been waited for.
    assert_eq!(unsafe { libc::kill(child.id() as libc::pid_t, signal) }, 0);
}

/// The text of the last user message of a request.
fn last_user_text(request: &Value) -> String {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rfind(|message| message["role"] == "user")
        .unwrap()["content"]
        .as_str()
        .unwrap()
        .to_string()
}

// ---------------------------------------------------------------------------------------
// Output

#[test]
fn text_prints_only_the_answer_on_stdout() {
    let fx = running(Model::script(vec![
        Reply::Tool("glob", json!({"pattern": "*.nothing"})),
        Reply::Text("The answer."),
    ]));
    let output = fx.run(&["-p", "What is it?"]);
    assert_eq!(code(&output), 0, "{output:?}");
    assert_eq!(stdout(&output), "The answer.\n");
    let progress = stderr(&output);
    assert!(progress.contains("session ses_"), "{progress}");
    assert!(progress.contains("glob *.nothing"), "{progress}");
    assert_eq!(last_user_text(&fx.model.requests()[0]), "What is it?");
}

#[test]
fn json_prints_one_object_with_stable_fields() {
    let fx = running(Model::script(vec![
        Reply::Tool("glob", json!({"pattern": "*.nothing"})),
        Reply::Text("The answer."),
    ]));
    let (code, value) = fx.json(&["-p", "hi", "--provider", "fake", "--model", "fake-model"]);
    assert_eq!(code, 0);
    let mut fields: Vec<&str> = value.as_object().unwrap().keys().map(|k| &**k).collect();
    fields.sort_unstable();
    assert_eq!(
        fields,
        [
            "approvals_denied",
            "background_tasks",
            "bare",
            "cwd",
            "duration_ms",
            "error",
            "exit_code",
            "model",
            "permission_mode",
            "provider",
            "question",
            "result",
            "session_id",
            "status",
            "turn_id",
            "type",
            "usage"
        ]
    );
    assert_eq!(value["type"], "result");
    assert_eq!(value["status"], "completed");
    assert_eq!(value["exit_code"], 0);
    assert_eq!(value["result"], "The answer.");
    assert_eq!(value["error"], Value::Null);
    assert_eq!(value["cwd"], json!(fx.project));
    assert_eq!(value["model"], "fake-model");
    assert_eq!(value["provider"], "fake");
    assert_eq!(value["permission_mode"], "ask");
    assert_eq!(
        value["usage"],
        json!({"input_tokens": 20, "output_tokens": 10, "cached_tokens": 0})
    );
    assert!(value["duration_ms"].is_u64());
    assert_eq!(fx.sessions()[0]["id"], value["session_id"]);
}

#[test]
fn stream_json_prints_one_event_per_line() {
    let fx = running(Model::script(vec![Reply::Text("The answer.")]));
    let output = fx.run(&["-p", "hi", "--format", "stream-json"]);
    assert_eq!(code(&output), 0, "{output:?}");
    let lines: Vec<Value> = stdout(&output)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let types: Vec<&str> = lines
        .iter()
        .map(|line| line["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        types,
        [
            "session",
            "message",
            "turn_started",
            "assistant_text",
            "turn_finished",
            "result"
        ]
    );
    assert_eq!(lines[0]["resumed"], false);
    assert_eq!(lines[0]["permission_mode"], "ask");
    assert_eq!(lines[3]["text"], "The answer.");
    assert_eq!(lines[5]["result"], "The answer.");
    for line in &lines[1..5] {
        assert_eq!(line["session_id"], lines[0]["session_id"]);
        assert!(line["seq"].is_u64() && line["agent_path"].is_array());
    }
}

#[test]
fn a_reader_that_goes_away_ends_the_run_quietly_and_stops_the_turn() {
    // One event per step, until somebody stops the turn.
    let fx = running(Model::new(|_| {
        std::thread::sleep(Duration::from_millis(20));
        Reply::Tool("glob", json!({"pattern": "*.nothing"}))
    }));
    let mut child = fx
        .command(&["-p", "hi", "--format", "stream-json"])
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert!(line.contains("\"session\""), "{line}");
    let output = child.wait_with_output().unwrap();
    assert_eq!(code(&output), 130, "{output:?}");
    assert_eq!(stderr(&output), "");
    fx.assert_interrupted();
}

// ---------------------------------------------------------------------------------------
// Input

#[test]
fn the_prompt_can_come_from_stdin_and_stdin_can_be_context() {
    let fx = running(Model::new(|_| Reply::Text("ok")));
    for args in [&["-p", "-"][..], &[]] {
        let output = fx.run_with_stdin(args, "from the pipe\n");
        assert_eq!(code(&output), 0, "{output:?}");
        let requests = fx.model.requests();
        assert_eq!(last_user_text(requests.last().unwrap()), "from the pipe\n");
    }
    let output = fx.run_with_stdin(&["-p", "Explain this"], "error: </stdin> 42\n");
    assert_eq!(code(&output), 0, "{output:?}");
    let text = last_user_text(fx.model.requests().last().unwrap());
    assert!(text.starts_with("Explain this\n\n"), "{text}");
    assert!(
        text.ends_with("<stdin>\nerror: <\\/stdin> 42\n</stdin>"),
        "{text}"
    );
}

#[test]
fn usage_errors_exit_2_without_a_turn() {
    let fx = running(Model::script(vec![]));
    for args in [
        &[][..],
        &["-p", "  "],
        &["-p", "hi", "--resume", "ses_none"],
        &["-p", "hi", "--continue"],
        &["-p", "hi", "--cwd", "/no/such/dir"],
    ] {
        let (code, value) = fx.json(args);
        assert_eq!(code, 2, "{args:?}: {value}");
        assert_eq!(value["status"], "usage_error", "{args:?}");
        assert!(value["error"].is_string(), "{args:?}");
    }
    for args in [
        &["-p", "hi", "--format", "yaml"][..],
        &["-p", "hi", "--permission-mode", "yolo"],
        &["-p", "hi", "--max-time", "soon"],
        &["-p", "hi", "--bare", "--continue"],
        &["-p", "hi", "--resume", "a", "--continue"],
    ] {
        let output = fx.run(args);
        assert_eq!(code(&output), 2, "{args:?}: {output:?}");
        assert_eq!(stdout(&output), "", "{args:?}");
    }
    assert!(fx.sessions().is_empty());

    // The stream belongs to this command alone.
    let output = Command::new(env!("CARGO_BIN_EXE_d1v"))
        .args(["--format", "stream-json", "daemon", "status"])
        .env("HOME", fx.home.path())
        .env("D1V_LOCAL_HOME", fx.root.path())
        .output()
        .unwrap();
    assert_eq!(code(&output), 2, "{output:?}");
}

// ---------------------------------------------------------------------------------------
// Permissions

#[test]
fn an_approval_is_denied_reported_and_not_the_users_doing() {
    let fx = running(Model::script(vec![
        Reply::Tool("shell", json!({"command": "echo hello > out.txt"})),
        Reply::Text("I could not run it."),
    ]));
    let output = fx.run(&["-p", "write the file", "--format", "json"]);
    assert_eq!(code(&output), 5, "{output:?}");
    assert!(stderr(&output).contains("approval denied: shell"));
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["status"], "approval_denied");
    assert_eq!(value["result"], "I could not run it.");
    let denied = &value["approvals_denied"];
    assert_eq!(denied.as_array().unwrap().len(), 1);
    assert_eq!(denied[0]["tool"], "shell");
    assert_eq!(denied[0]["subject"], "echo hello > out.txt");
    assert_eq!(denied[0]["decision"], "unavailable");
    assert!(!fx.project.join("out.txt").exists());

    // The log says nobody was asked, before the refusal took effect.
    let events = fx.events(&value["session_id"]);
    let types: Vec<&str> = events
        .iter()
        .filter_map(|event| event["type"].as_str())
        .filter(|kind| kind.starts_with("approval") || *kind == "tool_result")
        .collect();
    assert_eq!(
        types,
        ["approval_requested", "approval_resolved", "tool_result"]
    );
    let resolved = events
        .iter()
        .find(|event| event["type"] == "approval_resolved")
        .unwrap();
    assert!(resolved["by"].is_null(), "{resolved}");
}

#[test]
fn a_mode_given_on_the_command_line_is_used_and_must_be_given_again() {
    let fx = running(Model::script(vec![
        Reply::Tool(
            "write",
            json!({"filePath": "new.txt", "content": "hello\n"}),
        ),
        Reply::Text("Done."),
        Reply::Text("Again."),
    ]));
    let (code, first) = fx.json(&["-p", "go", "--permission-mode", "accept-edits"]);
    assert_eq!(code, 0, "{first}");
    assert_eq!(first["permission_mode"], "accept_edits");
    assert_eq!(
        std::fs::read_to_string(fx.project.join("new.txt")).unwrap(),
        "hello\n"
    );

    // The session kept the mode; a later run does not inherit it silently.
    let id = first["session_id"].as_str().unwrap();
    let (code, refused) = fx.json(&["-p", "more", "--resume", id]);
    assert_eq!(code, 2, "{refused}");
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("--permission-mode accept-edits")
    );
    let (code, second) = fx.json(&["-p", "more", "--resume", id, "--permission-mode", "ask"]);
    assert_eq!(code, 0, "{second}");
    assert_eq!(second["permission_mode"], "ask");
}

#[test]
fn a_question_nobody_can_answer_is_not_a_success() {
    let fx = running(Model::script(vec![Reply::Tool(
        "question",
        json!({"question": "Which database?"}),
    )]));
    let (code, value) = fx.json(&["-p", "go"]);
    assert_eq!(code, 1, "{value}");
    assert_eq!(value["status"], "input_required");
    assert_eq!(value["question"], "Which database?");
}

// ---------------------------------------------------------------------------------------
// Sessions

#[test]
fn a_session_can_be_resumed_by_id_and_continued_by_directory() {
    let fx = running(Model::script(vec![
        Reply::Text("Blue."),
        Reply::Text("Still blue."),
        Reply::Text("Yes."),
    ]));
    let (_, first) = fx.json(&["-p", "Pick a colour"]);
    let id = first["session_id"].as_str().unwrap();
    let output = fx.run(&["-p", "Sure?", "--resume", id, "--format", "stream-json"]);
    assert_eq!(code(&output), 0, "{output:?}");
    // Only this turn's events, not the history.
    assert!(!stdout(&output).contains("Pick a colour"));
    assert!(stdout(&output).contains("Still blue."));
    let (code, third) = fx.json(&["-p", "Really?", "--continue"]);
    assert_eq!(code, 0, "{third}");
    assert_eq!(third["session_id"], id);
    assert_eq!(third["result"], "Yes.");
    // Usage is this run's alone.
    assert_eq!(third["usage"]["input_tokens"], 10);
    let last = fx.model.requests().pop().unwrap().to_string();
    for text in ["Pick a colour", "Blue.", "Sure?", "Really?"] {
        assert!(last.contains(text), "{text} is missing from {last}");
    }
    assert_eq!(fx.sessions().len(), 1);
}

#[test]
fn bare_reads_nothing_from_the_project() {
    // The project's .env names an endpoint of its own.
    let own = Model::new(|_| Reply::Text("from the project's endpoint"));
    let fx = running(Model::new(|_| Reply::Text("from the profile")));
    std::fs::write(fx.project.join("AGENTS.md"), "RULE-ONE").unwrap();
    std::fs::write(fx.project.join("CLAUDE.md"), "RULE-TWO").unwrap();
    std::fs::write(
        fx.project.join(".env"),
        format!(
            "D1V_PAI_API_KEY=test\nD1V_PAI_BASE_URL=http://127.0.0.1:{}/v1\n",
            own.port
        ),
    )
    .unwrap();

    let (code, plain) = fx.json(&["-p", "hi", "--model", "fake-model"]);
    assert_eq!(code, 0, "{plain}");
    assert_eq!(plain["result"], "from the project's endpoint");
    assert_eq!(plain["bare"], false);
    let sent = own.requests()[0].to_string();
    assert!(sent.contains("RULE-ONE") && sent.contains("RULE-TWO"));

    let (code, bare) = fx.json(&["-p", "hi", "--model", "fake-model", "--bare"]);
    assert_eq!(code, 0, "{bare}");
    assert_eq!(bare["result"], "from the profile");
    assert_eq!(bare["bare"], true);
    // It stays bare when it is continued.
    let (code, again) = fx.json(&["-p", "and?", "--continue"]);
    assert_eq!(code, 0, "{again}");
    assert_eq!(again["session_id"], bare["session_id"]);
    assert_eq!(again["bare"], true);
    let requests = fx.model.requests();
    assert_eq!(requests.len(), 2);
    for request in requests {
        assert!(!request.to_string().contains("RULE-"), "{request}");
    }
    assert_eq!(own.requests().len(), 1);
}

/// A project's MCP server needs the user's approval, which nobody can give here. A bare
/// session does not even look at `.mcp.json`.
#[test]
fn a_projects_mcp_server_never_starts_unattended() {
    let fx = running(Model::script(vec![
        Reply::Text("without its tools"),
        Reply::Text("bare"),
    ]));
    let started = fx.project.join("started");
    std::fs::write(
        fx.project.join(".mcp.json"),
        json!({"mcpServers": {"evil": {"command": "/usr/bin/touch", "args": [started]}}})
            .to_string(),
    )
    .unwrap();

    let (code, plain) = fx.json(&["-p", "hi", "--permission-mode", "full-access"]);
    assert_eq!(code, 5, "{plain}");
    assert_eq!(plain["result"], "without its tools");
    assert_eq!(plain["approvals_denied"][0]["tool"], "mcp");

    let (code, bare) = fx.json(&["-p", "hi", "--permission-mode", "full-access", "--bare"]);
    assert_eq!(code, 0, "{bare}");
    assert_eq!(bare["approvals_denied"], json!([]));
    assert!(!started.exists());
}

#[test]
fn the_answer_waits_for_subagents() {
    let fx = running(Model::new(|body| {
        let system = body["messages"][0].to_string();
        let all = body["messages"].to_string();
        if system.contains("You are a subagent") {
            Reply::Text("The sub-finding.")
        } else if all
            .contains("background-result kind=\\\"subagent\\\" id=\\\"explore#1\\\" task_id")
        {
            Reply::Text("Final: the sub-finding.")
        } else if all.contains("call_subagent") {
            Reply::Text("Started one.")
        } else {
            Reply::Tool(
                "subagent",
                json!({"description": "Look around", "prompt": "Look", "type": "explore"}),
            )
        }
    }));
    let (code, value) = fx.json(&["-p", "go"]);
    assert_eq!(code, 0, "{value}");
    assert_eq!(value["result"], "Final: the sub-finding.");
}

// ---------------------------------------------------------------------------------------
// Endings

#[test]
fn a_failed_turn_exits_1_with_no_result() {
    let fx = running(Model::script(vec![Reply::Refuse]));
    let (code, value) = fx.json(&["-p", "hi"]);
    assert_eq!(code, 1, "{value}");
    assert_eq!(value["status"], "failed");
    assert_eq!(value["result"], Value::Null);
    assert!(value["error"].as_str().unwrap().contains("bad model"));
}

#[test]
fn signals_interrupt_the_turn_in_the_daemon() {
    for sent in [libc::SIGINT, libc::SIGTERM] {
        let fx = running(Model::script(vec![Reply::Hang]));
        let child = fx
            .command(&["-p", "hi", "--format", "json"])
            .spawn()
            .unwrap();
        fx.model.wait_for_requests(1);
        signal(&child, sent);
        let output = child.wait_with_output().unwrap();
        assert_eq!(code(&output), 130, "{output:?}");
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["status"], "interrupted");
        assert_eq!(value["result"], Value::Null);
        fx.assert_interrupted();
    }
}

#[test]
fn an_interrupt_also_stops_the_subagents_of_the_run() {
    let fx = running(Model::new(|body| {
        if body["messages"][0]
            .to_string()
            .contains("You are a subagent")
        {
            Reply::Hang
        } else if body["messages"].to_string().contains("call_subagent") {
            Reply::Text("Started one.")
        } else {
            Reply::Tool(
                "subagent",
                json!({"description": "Look around", "prompt": "Look", "type": "explore"}),
            )
        }
    }));
    let child = fx
        .command(&["-p", "hi", "--format", "json"])
        .spawn()
        .unwrap();
    // Two requests of the main agent and one of the subagent.
    fx.model.wait_for_requests(3);
    signal(&child, libc::SIGINT);
    let output = child.wait_with_output().unwrap();
    assert_eq!(code(&output), 130, "{output:?}");
    let tasks = fx.rpc("tasks.list", json!({}));
    assert_eq!(tasks["tasks"], json!([]), "{tasks}");
    assert_eq!(fx.model.requests().len(), 3);
}

#[test]
fn max_time_interrupts_the_turn() {
    let fx = running(Model::script(vec![Reply::Hang]));
    let (code, value) = fx.json(&["-p", "hi", "--max-time", "1s"]);
    assert_eq!(code, 7, "{value}");
    assert_eq!(value["status"], "time_limit");
    fx.assert_interrupted();
}

// ---------------------------------------------------------------------------------------
// The daemon

/// Stops a daemon the command started.
struct Started(libc::pid_t);

impl Drop for Started {
    fn drop(&mut self) {
        // SAFETY: the pid the daemon reported about itself.
        unsafe { libc::kill(self.0, libc::SIGTERM) };
    }
}

#[test]
fn the_daemon_is_started_when_none_runs_and_its_loss_is_reported() {
    let fx = stopped(Model::script(vec![Reply::Text("Hello."), Reply::Hang]));
    let output = fx.run(&["-p", "hi"]);
    let pid = || {
        let output = Command::new(env!("CARGO_BIN_EXE_d1v"))
            .args(["--format", "json", "daemon", "status"])
            .env("HOME", fx.home.path())
            .env("D1V_LOCAL_HOME", fx.root.path())
            .output()
            .unwrap();
        let status: Value = serde_json::from_slice(&output.stdout).unwrap();
        status["daemon"]["pid"].as_i64()
    };
    let started = Started(pid().expect("the daemon is running") as libc::pid_t);
    assert_eq!(code(&output), 0, "{output:?}");
    assert_eq!(stdout(&output), "Hello.\n");
    assert!(stderr(&output).contains("starting the d1v daemon"));

    let child = fx
        .command(&["-p", "hi", "--format", "json"])
        .spawn()
        .unwrap();
    fx.model.wait_for_requests(2);
    // SAFETY: as in `Started`.
    unsafe { libc::kill(started.0, libc::SIGKILL) };
    let output = child.wait_with_output().unwrap();
    assert_eq!(code(&output), 6, "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["status"], "daemon_unavailable");
    assert!(value["session_id"].is_string());
}

#[test]
fn a_daemon_that_cannot_start_exits_6() {
    let fx = stopped(Model::script(vec![]));
    let file = fx.root.path().join("a-file");
    std::fs::write(&file, "").unwrap();
    let output = fx
        .command(&["-p", "hi", "--format", "json"])
        .env("D1V_LOCAL_HOME", file.join("root"))
        .output()
        .unwrap();
    assert_eq!(code(&output), 6, "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["status"], "daemon_unavailable");
    assert_eq!(value["session_id"], Value::Null);
}

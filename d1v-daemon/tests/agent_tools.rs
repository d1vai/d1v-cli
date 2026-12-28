//! D1V's own tools for whole-turn agents: a real daemon, a fake agent, and the server the agent
//! would start.
#![cfg(unix)]

mod fake_agent;

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

use fake_agent::World;
use serde_json::{Value, json};

/// Goes on when the test says so.
const HOLD: &str = r#"while [ ! -e "$HOME/go" ]; do [ -d "$HOME" ] || exit; sleep 0.05; done; rm "$HOME/go"
"#;

/// The server as an agent uses it.
struct Mcp {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
}

impl Mcp {
    fn start(server: &Value) -> Self {
        let args = server["args"].as_array().unwrap();
        let mut child = Command::new(server["command"].as_str().unwrap())
            .args(args.iter().map(|arg| arg.as_str().unwrap()))
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut mcp = Self {
            input: child.stdin.take(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
        };
        // Newer clients ask this first and go on with the handshake when it is not known.
        mcp.send(json!({"jsonrpc":"2.0","id":"d","method":"server/discover","params":{}}));
        assert_eq!(mcp.read()["error"]["code"], -32601);
        let hello = mcp.call("initialize", json!({"protocolVersion":"2025-06-18"}));
        assert_eq!(hello["protocolVersion"], "2025-06-18");
        mcp.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        mcp
    }

    fn send(&mut self, frame: Value) {
        writeln!(self.input.as_mut().unwrap(), "{frame}").unwrap();
    }

    fn read(&mut self) -> Value {
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc":"2.0","id":7,"method":method,"params":params}));
        let reply = self.read();
        assert_eq!(reply["id"], 7);
        reply["result"].clone()
    }

    fn ask(&mut self, tool: &str, arguments: Value) {
        self.send(
            json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":tool,"arguments":arguments}}),
        );
    }

    fn names(&mut self) -> Vec<String> {
        let list = self.call("tools/list", json!({}));
        let tools = list["tools"].as_array().unwrap().iter();
        tools
            .map(|tool| tool["name"].as_str().unwrap().to_owned())
            .collect()
    }

    fn exited(&mut self) -> bool {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            if self.child.try_wait().unwrap().is_some() {
                return true;
            }
            sleep(Duration::from_millis(20));
        }
        false
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn text(reply: &Value) -> String {
    let text = reply["result"]["content"][0]["text"].as_str();
    text.unwrap_or_else(|| panic!("{reply}")).to_owned()
}

fn go(world: &World) {
    fs::write(world.home.join("go"), "").unwrap();
}

fn started(world: &mut World, script: &str) -> Mcp {
    world.send(&format!("{script}{HOLD}"));
    world.wait("tool_started", 1);
    Mcp::start(&world.servers()[0])
}

/// As Antigravity reports and asks about a call of ours.
fn step(tool: &str, arguments: Value) -> String {
    let call = |status: &str| {
        json!({"sessionUpdate":"tool_call","toolCallId":"c1","name":"call_mcp_tool",
            "kind":"execute","title":format!("MCP Tool {tool}"),"status":status,
            "rawInput":{"ServerName":"d1v","ToolName":tool,"Arguments":arguments}})
    };
    format!(
        "ask '{}'\nupdate '{}'\n",
        call("pending"),
        call("in_progress")
    )
}

const ENDED: &str = r#"update '{"sessionUpdate":"tool_call_update","toolCallId":"c1","status":"completed","content":[{"type":"content","content":{"type":"text","text":"ok"}}]}'
"#;

#[test]
fn a_call_is_asked_once_recorded_once_and_ends_with_the_turn() {
    let mut world = World::new();
    world.create("ask");
    let file = world.work.join("made").display().to_string();
    let arguments = json!({"command":format!("touch {file}"),"summary":"Makes a file"});
    let mut mcp = started(
        &mut world,
        &format!("{}{HOLD}{ENDED}", step("task_start", arguments.clone())),
    );
    // The agent's own question got its yes without the user.
    assert!(world.of("approval_requested").is_empty());
    let server = &world.servers()[0];
    assert_eq!(server["name"], "d1v");
    assert_eq!(server["env"], json!([]));
    let path = server["args"][1].as_str().unwrap().to_owned();
    let secret = fs::read_to_string(&path).unwrap();
    let secret: Value = serde_json::from_str(&secret).unwrap();
    let key = secret["key"].as_str().unwrap().to_owned();
    assert!(key.len() > 60 && !server.to_string().contains(&key));
    let mode = std::os::unix::fs::PermissionsExt::mode(&fs::metadata(&path).unwrap().permissions());
    assert_eq!(mode & 0o777, 0o600);

    // There is no other session, no client with tools and so no browser.
    assert_eq!(
        mcp.names(),
        ["task_start", "task_output", "task_stop", "connect_browser"]
    );
    mcp.ask("task_start", arguments);
    let asked = world.wait("approval_requested", 1);
    let approval = &asked[0]["approval"];
    assert_eq!(approval["tool"], "shell");
    assert_eq!(approval["call_id"], "c1");
    assert!(!world.work.join("made").exists());
    world.answer(&asked[0], "allow_once");
    let reply = mcp.read();
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let start = Instant::now();
    while !world.work.join("made").exists() {
        assert!(start.elapsed() < Duration::from_secs(10));
        sleep(Duration::from_millis(20));
    }
    go(&world);
    sleep(Duration::from_millis(300));
    go(&world);
    world.wait("turn_finished", 1);
    let calls = world.of("tool_call");
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0]["name"], "shell");
    assert_eq!(calls[0]["arguments"]["run_in_background"], true);
    assert_eq!(calls[0]["arguments"]["description"], "Makes a file");
    assert_eq!(world.of("tool_result").len(), 1);
    assert_eq!(world.of("approval_requested").len(), 1);

    // The key is worth nothing after the turn, whoever kept it.
    assert!(!std::path::Path::new(&path).exists());
    let refused = world
        .client
        .try_call("agent_tools.list", json!({"key":key}))
        .unwrap_err();
    assert!(refused["message"].as_str().unwrap().contains("over"));
    mcp.ask("task_start", json!({"command":"true"}));
    let reply = mcp.read();
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    // The server ends when the agent closes it.
    mcp.input = None;
    assert!(mcp.exited());
}

#[test]
fn a_refusal_ends_the_turn_and_a_dropped_call_takes_its_question_back() {
    let mut world = World::new();
    world.create("ask");
    let arguments = json!({"command":"touch made"});
    let mut mcp = started(&mut world, &step("task_start", arguments.clone()));
    // The agent gives up on the call: nobody is asked any more, and the turn goes on.
    mcp.ask("task_start", arguments.clone());
    let asked = world.wait("approval_requested", 1);
    mcp.send(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":8}}));
    let resolved = world.wait("approval_resolved", 1);
    assert_eq!(resolved[0]["decision"], "cancelled");
    let params = json!({"session_id":world.session});
    let session = world.client.call("sessions.get", params.clone());
    assert_eq!(session["session"]["state"], "running");
    let late = json!({"session_id":world.session,"approval_id":asked[0]["approval"]["id"],
        "decision":"allow_once"});
    world.client.call("approvals.respond", late);

    // With a word, the refusal reaches the agent.
    mcp.ask("task_start", arguments.clone());
    let asked = world.wait("approval_requested", 2);
    let answer = json!({"session_id":world.session,"approval_id":asked[1]["approval"]["id"],
        "decision":"reject","feedback":"use another name"});
    world.client.call("approvals.respond", answer);
    assert!(text(&mcp.read()).contains("use another name"));
    assert!(world.of("turn_finished").is_empty());

    // Without one, it ends the turn.
    mcp.ask("task_start", arguments);
    let asked = world.wait("approval_requested", 3);
    world.answer(&asked[2], "reject");
    let ended = world.wait("turn_finished", 1);
    assert_eq!(ended[0]["outcome"], "interrupted");
    assert_eq!(world.of("tool_result")[0]["status"], "denied");
    assert!(!world.work.join("made").exists());
    let session = world.client.call("sessions.get", params);
    assert_eq!(session["session"]["state"], "idle");
}

#[test]
fn connect_browser_leaves_a_card_for_the_app() {
    let mut world = World::new();
    world.create("read_only");
    let mut mcp = started(
        &mut world,
        &format!("{}{HOLD}{ENDED}", step("connect_browser", json!({}))),
    );
    assert_eq!(mcp.names(), ["connect_browser"]);
    mcp.ask("connect_browser", json!({}));
    assert!(text(&mcp.read()).contains("Connect browser"));
    go(&world);
    sleep(Duration::from_millis(300));
    go(&world);
    world.wait("turn_finished", 1);
    assert!(world.of("approval_requested").is_empty());
    assert_eq!(world.of("tool_call")[0]["name"], "connect_browser");
    assert_eq!(
        world.of("tool_result")[0]["detail"],
        json!({"connect_browser": true})
    );
}

#[test]
fn a_read_only_session_gets_what_only_looks_or_nothing() {
    let mut world = World::new();
    world.create("read_only");
    let mut app = world.connect();
    // With a browser connected there is nothing left to offer.
    app.call(
        "providers.register",
        json!({"provider":"chrome","tools":[]}),
    );
    world.turn("");
    assert_eq!(world.servers(), Vec::<Value>::new());

    // A client brings its tools, and there is another session to talk to.
    let tool = |name: &str, read_only: bool| {
        json!({"name":name,"description":name,"read_only":read_only,
            "parameters":{"type":"object","properties":{"url":{"type":"string"}}}})
    };
    app.call(
        "providers.register",
        json!({"provider":"browser","tools":[tool("page_text", true), tool("page_open", false)]}),
    );
    let first = world.session.clone();
    world.create("read_only");
    let arguments = json!({"url":"http://localhost"});
    let mut mcp = started(&mut world, &step("page_text", arguments.clone()));
    let mut names = mcp.names();
    names.sort();
    assert_eq!(
        names,
        ["page_text", "session_read", "session_send", "sessions_list"]
    );
    // It is called for this session, and the picture arrives.
    mcp.ask("page_text", arguments);
    let request = loop {
        let frame = app.next();
        if frame["method"] == "provider.call" {
            break frame;
        }
    };
    assert_eq!(request["params"]["session_id"], world.session);
    app.reply(
        &request["id"],
        json!({"ok":true,"output":"Hello","image":"aGk=","image_mime":"image/png"}),
    );
    let reply = mcp.read();
    assert_eq!(text(&reply), "Hello");
    assert_eq!(reply["result"]["content"][1]["data"], "aGk=");
    // What is not offered cannot be called either.
    mcp.ask("page_open", json!({"url":"x"}));
    assert_eq!(mcp.read()["result"]["isError"], true);
    mcp.ask("task_start", json!({"command":"touch made"}));
    assert_eq!(mcp.read()["result"]["isError"], true);
    assert!(!world.work.join("made").exists());
    mcp.ask("sessions_list", json!({}));
    let list = text(&mcp.read());
    assert!(list.contains(first.as_str().unwrap()), "{list}");
    assert!(!list.contains(world.session.as_str().unwrap()), "{list}");
    assert!(world.of("approval_requested").is_empty());
    assert_eq!(world.of("tool_call")[0]["name"], "page_text");
    go(&world);
    world.wait("turn_finished", 1);
}

#[test]
fn side_handoff_previews_the_exact_message_and_wakes_only_the_parent() {
    let mut world = World::new();
    world.create("ask");
    let parent = world.session.clone();
    let tool = "send_to_parent";
    let message = "Show quota reset time on hover";
    let args = json!({"message":message});
    fs::write(
        world.home.join("turn"),
        format!("{}{HOLD}{ENDED}", step(tool, args.clone())),
    )
    .unwrap();
    let side = world.client.call(
        "sessions.side",
        json!({"session_id":parent,"text":"Please pass this on"}),
    );
    world.session = side["id"].clone();
    let mut watcher = world.connect();
    watcher.call("events.subscribe", json!({"session_id":world.session}));
    world.wait("tool_started", 1);
    let mut mcp = Mcp::start(&world.servers()[0]);
    assert_eq!(mcp.names(), [tool, "connect_browser"]);
    mcp.ask(tool, args);
    let asked = world.wait("approval_requested", 1);
    let approval = &asked[0]["approval"];
    assert_eq!(approval["subject"], message);
    assert_eq!(approval["local_only"], true);
    assert!(approval["grant_pattern"].is_null());
    fs::write(world.home.join("turn"), "").unwrap();
    world.answer(&asked[0], "allow_once");
    let reply = mcp.read();
    assert!(text(&reply).contains("Delivered"), "{reply}");
    go(&world);
    world.session = parent;
    let messages = world.wait("message", 1);
    assert_eq!(messages[0]["text"], message);
    assert_eq!(messages[0]["source"]["kind"], "session");
    assert_eq!(messages[0]["source"]["session_id"], side["id"]);
}

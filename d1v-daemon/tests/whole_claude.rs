//! A real daemon and a fake `claude`. No account or network required.
#![cfg(unix)]

use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

/// Speaks Claude Code's stream of JSON. What it does depends on the message.
const CLAUDE: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$HOME/args"
env | grep '^CLAUDE' >> "$HOME/env"
say() { printf '%s\n' "$1"; }
part() { say '{"type":"'"$1"'","parent_tool_use_id":null,"message":{"content":['"$2"']},"tool_use_result":'"${3:-null}"'}'; }
while [ $# -gt 0 ]; do
  case "$1" in --resume) resume=$2;; --mcp-config) cat "$2" >> "$HOME/servers";; esac
  shift
done
if [ -n "$resume" ] && [ -e "$HOME/forgotten" ]; then
  say '{"type":"result","subtype":"error_during_execution","is_error":true}'
  exit 1
fi
while read -r line; do
  printf '%s\n' "$line" >> "$HOME/frames"
  case "$line" in
    *'"subtype":"initialize"'*)
      say '{"type":"control_response","response":{"subtype":"success","request_id":"d1v-initialize","response":{"models":[]}}}';;
    *'"subtype":"interrupt"'*) echo stopped >> "$HOME/stopped";;
    *'"type":"user"'*)
      case "$line" in
        *'log out'*)
          say '{"type":"assistant","error":"authentication_failed","parent_tool_use_id":null,"message":{"content":[{"type":"text","text":"Not logged in · Please run /login"}]}}'
          say '{"type":"result","subtype":"success","is_error":true,"result":"Not logged in · Please run /login"}'; continue;;
        *'wait for ever'*)
          part assistant '{"type":"tool_use","id":"t9","name":"Bash","input":{"command":"sleep 999"}}'; continue;;
        *'write it'*)
          say '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"Hm."}}}'
          say '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Writing."}}}'
          part assistant '{"type":"text","text":"Writing."}'
          tool='{"file_path":"'"$PWD"'/a.txt","content":"hi\n"}'
          part assistant '{"type":"tool_use","id":"t1","name":"Write","input":'"$tool"'}'
          say '{"type":"control_request","request_id":"q1","request":{"subtype":"can_use_tool","tool_name":"Write","input":'"$tool"',"tool_use_id":"t1","permission_suggestions":[{"type":"setMode","mode":"acceptEdits","destination":"session"}]}}'
          read -r answer; printf '%s\n' "$answer" >> "$HOME/answers"
          if [ -e "$HOME/more" ]; then read -r added; printf '%s\n' "$added" >> "$HOME/frames"; say "${added%\}}"',"isReplay":true}'; fi
          case "$answer" in
            *'"behavior":"allow"'*)
              part user '{"type":"tool_result","tool_use_id":"t1","content":"File created"}' '{"type":"create","filePath":"'"$PWD"'/a.txt","content":"hi\n","originalFile":null}';;
            *) part user '{"type":"tool_result","tool_use_id":"t1","content":"no","is_error":true}';;
          esac;;
      esac
      part assistant '{"type":"text","text":"Done."}'
      say '{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","result":"Done.","usage":{"input_tokens":1,"cache_creation_input_tokens":4,"cache_read_input_tokens":10,"output_tokens":2}}';;
  esac
done
"#;

fn call(socket: &mut BufReader<UnixStream>, method: &str, params: Value) -> Value {
    let request = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
    writeln!(socket.get_mut(), "{request}").unwrap();
    for line in socket.lines() {
        let response: Value = serde_json::from_str(&line.unwrap()).unwrap();
        if response["id"] == 1 {
            assert!(response.get("error").is_none(), "{method}: {response}");
            return response["result"].clone();
        }
    }
    panic!("no reply to {method}")
}

struct Fixture {
    home: tempfile::TempDir,
    daemon: Child,
    path: PathBuf,
    socket: BufReader<UnixStream>,
    /// Approvals are only asked while a client watches the session.
    watchers: Vec<BufReader<UnixStream>>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

impl Fixture {
    fn new() -> Self {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let bin = home.path().join(".local/bin");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(home.path().join("work")).unwrap();
        fs::write(bin.join("claude"), CLAUDE).unwrap();
        fs::set_permissions(bin.join("claude"), fs::Permissions::from_mode(0o700)).unwrap();
        let (daemon, path) = Self::start(home.path());
        let socket = Self::connect(&path);
        Self {
            home,
            daemon,
            path,
            socket,
            watchers: vec![],
        }
    }

    /// As the daemon runs: a session's process waits for its next message.
    fn keeping() -> Self {
        let mut test = Self::new();
        let _ = test.daemon.kill();
        let _ = test.daemon.wait();
        (test.daemon, test.path) = Self::start_keeping(test.home.path(), "600");
        test.socket = Self::connect(&test.path);
        test
    }

    fn start(home: &Path) -> (Child, PathBuf) {
        Self::start_keeping(home, "0")
    }

    fn start_keeping(home: &Path, idle: &str) -> (Child, PathBuf) {
        let root = home.join("local");
        let daemon = Command::new(env!("CARGO_BIN_EXE_d1vd"))
            .env_clear()
            .env("HOME", home)
            .env("PATH", "/usr/bin:/bin")
            .env("D1V_AGENT_IDLE_SECS", idle)
            .env("D1V_LOCAL_HOME", &root)
            // As when the daemon was started from a Claude Code session.
            .env("CLAUDECODE", "1")
            .env("CLAUDE_CODE_ENTRYPOINT", "cli")
            .env("CLAUDE_CONFIG_DIR", home.join("mine"))
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let path = d1v_core::Paths::new(&root).socket();
        let start = Instant::now();
        while UnixStream::connect(&path).is_err() {
            assert!(start.elapsed() < Duration::from_secs(15));
            sleep(Duration::from_millis(20));
        }
        (daemon, path)
    }

    fn connect(path: &Path) -> BufReader<UnixStream> {
        let stream = UnixStream::connect(path).unwrap();
        let timeout = Some(Duration::from_secs(15));
        stream.set_read_timeout(timeout).unwrap();
        let mut socket = BufReader::new(stream);
        let hello = json!({"protocol":1,"client":"test","client_version":"0"});
        call(&mut socket, "hello", hello);
        socket
    }

    fn restart(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        (self.daemon, self.path) = Self::start(self.home.path());
        self.socket = Self::connect(&self.path);
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        call(&mut self.socket, method, params)
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.home.path().join(name)).unwrap_or_default()
    }

    /// The arguments of the last start.
    fn args(&self) -> String {
        self.read("args").lines().last().unwrap().into()
    }

    fn session(&mut self, model: &str, preset: &str) -> Value {
        let cwd = self.home.path().join("work");
        let create =
            json!({"cwd":cwd,"title":"T","provider":"agent:claude","model":model,"preset":preset});
        let id = self.call("sessions.create", create)["id"].clone();
        let mut watcher = Self::connect(&self.path);
        call(&mut watcher, "events.subscribe", json!({"session_id":id}));
        self.watchers.push(watcher);
        id
    }

    fn send(&mut self, id: &Value, text: &str) {
        self.call("sessions.send", json!({"session_id":id,"text":text}));
    }

    /// The session's events of a kind, once there are this many.
    fn wait(&mut self, id: &Value, kind: &str, count: usize) -> Vec<Value> {
        let start = Instant::now();
        loop {
            let session = self.call("events.list", json!({"session_id":id,"limit":500}));
            let events = session["events"].as_array().unwrap().iter();
            let found: Vec<Value> = events
                .filter(|event| event["type"] == kind)
                .cloned()
                .collect();
            if found.len() >= count {
                return found;
            }
            assert!(start.elapsed() < Duration::from_secs(20), "{session}");
            sleep(Duration::from_millis(30));
        }
    }
}

#[test]
fn claude_code_asks_through_us_and_goes_on() {
    let mut test = Fixture::new();
    let id = test.session("haiku", "ask");
    test.send(&id, "write it");
    let approval = test.wait(&id, "approval_requested", 1)[0]["approval"].clone();
    assert_eq!(approval["tool"], "write");
    assert_eq!(approval["subject"], "a.txt");
    assert!(approval["diff"].as_str().unwrap().contains("+hi"));
    assert_eq!(test.read("answers"), "", "nothing runs before the answer");
    let answer = json!({"session_id":id,"approval_id":approval["id"],"decision":"allow_once"});
    test.call("approvals.respond", answer);
    let ended = test.wait(&id, "turn_finished", 1)[0].clone();
    assert_eq!(ended["outcome"], "completed");
    assert_eq!(ended["usage"]["input_tokens"], 15);
    assert_eq!(ended["usage"]["cached_tokens"], 10);
    let said = test.wait(&id, "assistant_text", 2);
    let said: Vec<&Value> = said.iter().map(|event| &event["text"]).collect();
    assert_eq!(said, ["Writing.", "Done."]);
    assert_eq!(test.wait(&id, "reasoning", 1)[0]["text"], "Hm.");
    let results = test.wait(&id, "tool_result", 1);
    assert_eq!((results.len(), &results[0]["status"]), (1, &json!("ok")));
    let diff = results[0]["detail"]["diff"].as_str().unwrap();
    assert!(diff.contains("+hi"), "{diff}");

    let args = test.args();
    assert!(args.contains("--permission-mode default") && args.contains("--model haiku"));
    assert!(!args.contains("--system-prompt") && !args.contains("--strict-mcp-config"));
    let session = args.split("--session-id ").nth(1).unwrap();
    let session = session.split(' ').next().unwrap().to_owned();
    let env = test.read("env");
    assert!(!env.contains("CLAUDECODE") && !env.contains("ENTRYPOINT"));
    assert!(env.contains("CLAUDE_CONFIG_DIR="));

    // The next message continues the conversation, also after the daemon has restarted.
    test.restart();
    test.send(&id, "and now?");
    test.wait(&id, "turn_finished", 2);
    assert!(test.args().contains(&format!("--resume {session}")));
    let frames = test.read("frames");
    let last = frames
        .lines()
        .rfind(|line| line.contains(r#""type":"user""#));
    let last = last.unwrap();
    assert!(last.contains("and now?") && !last.contains("write it"));

    // One it does not have any more starts anew, with what was said.
    fs::write(test.home.path().join("forgotten"), "").unwrap();
    test.send(&id, "still there?");
    let ended = test.wait(&id, "turn_finished", 3)[2].clone();
    assert_eq!(ended["outcome"], "completed");
    assert!(test.args().contains("--session-id"));
    let frames = test.read("frames");
    assert!(frames.lines().last().unwrap().contains("and now?"));
}

#[test]
fn a_refusal_with_a_comment_goes_on_in_the_same_turn() {
    let mut test = Fixture::new();
    let id = test.session("haiku", "ask");
    test.send(&id, "write it");
    let approval = test.wait(&id, "approval_requested", 1)[0]["approval"]["id"].clone();
    let answer = json!({"session_id":id,"approval_id":approval,"decision":"reject","feedback":"call it b.txt"});
    test.call("approvals.respond", answer);
    let ended = test.wait(&id, "turn_finished", 1)[0].clone();
    assert_eq!(ended["outcome"], "completed");
    assert_eq!(test.wait(&id, "tool_result", 1)[0]["status"], "denied");
    let answer = test.read("answers");
    assert!(answer.contains(r#""behavior":"deny""#) && answer.contains("call it b.txt"));
    // It is not asked a second time.
    assert_eq!(test.read("frames").matches(r#""type":"user""#).count(), 1);
}

#[test]
fn each_preset_starts_it_accordingly() {
    let mut test = Fixture::new();
    let id = test.session("default", "accept_edits");
    test.send(&id, "write it");
    test.wait(&id, "turn_finished", 1);
    assert!(test.read("answers").contains(r#""behavior":"allow""#));
    // Its own mode of that name lets some commands through.
    assert!(test.args().contains("--permission-mode default"));
    assert!(!test.args().contains("--model"));

    let id = test.session("default", "read_only");
    test.send(&id, "write it");
    test.wait(&id, "turn_finished", 1);
    let answers = test.read("answers");
    assert!(answers.lines().last().unwrap().contains("read-only"));
    let args = test.args();
    assert!(args.contains("--tools=Read,") && args.contains("--strict-mcp-config"));
    assert!(args.contains(",Bash,") && args.contains(r#""disableAllHooks":true"#));

    let id = test.session("default", "full_access");
    test.send(&id, "write it");
    test.wait(&id, "turn_finished", 1);
    assert!(test.args().contains("--permission-mode bypassPermissions"));
}

#[test]
fn a_missing_sign_in_and_a_stop_are_understood() {
    let mut test = Fixture::new();
    let id = test.session("haiku", "full_access");
    test.send(&id, "log out");
    test.wait(&id, "turn_finished", 1);
    let events = test.call("events.list", json!({"session_id":id,"limit":500}));
    let events = events.to_string();
    assert!(events.contains("Claude Code requires sign-in"), "{events}");
    assert!(!events.contains("/login"), "{events}");

    test.send(&id, "wait for ever");
    test.wait(&id, "tool_call", 1);
    test.call("sessions.interrupt", json!({"session_id":id}));
    let ended = test.wait(&id, "turn_finished", 2)[1].clone();
    assert_eq!(ended["outcome"], "interrupted");
    let start = Instant::now();
    while test.read("stopped").is_empty() {
        assert!(start.elapsed() < Duration::from_secs(5));
        sleep(Duration::from_millis(30));
    }
}

#[test]
fn the_next_message_goes_to_the_same_process_while_nothing_has_changed() {
    let mut test = Fixture::keeping();
    let id = test.session("haiku", "ask");
    for turn in 1..=2 {
        test.send(&id, "hello");
        test.wait(&id, "turn_finished", turn);
    }
    assert_eq!(test.read("args").lines().count(), 1);
    // Another model or other permissions need another process, which goes on with the talk.
    for (turn, change) in [json!({"model":"sonnet"}), json!({"preset":"read_only"})]
        .into_iter()
        .enumerate()
    {
        let mut params = change;
        params["session_id"] = id.clone();
        test.call("sessions.update", params);
        test.send(&id, "hello");
        test.wait(&id, "turn_finished", turn + 3);
        assert_eq!(test.read("args").lines().count(), turn + 2);
        assert!(test.args().contains("--resume "));
    }
}

#[test]
fn a_kept_process_stops_with_its_session_and_with_the_daemon() {
    let running = |test: &Fixture| {
        let found = Command::new("pgrep")
            // However the path to it is spelled, the folder's own name is in it.
            .args([
                "-f",
                &format!(
                    "{}/.local/bin/claude",
                    test.home.path().file_name().unwrap().to_string_lossy()
                ),
            ])
            .output()
            .unwrap();
        !found.stdout.is_empty()
    };
    let gone = |test: &Fixture| {
        let start = Instant::now();
        while running(test) {
            assert!(start.elapsed() < Duration::from_secs(10), "still running");
            sleep(Duration::from_millis(50));
        }
    };
    let mut test = Fixture::keeping();
    let id = test.session("haiku", "ask");
    test.send(&id, "hello");
    test.wait(&id, "turn_finished", 1);
    assert!(running(&test));
    test.wait(&id, "assistant_text", 1);
    test.call("sessions.archive", json!({"session_id":id}));
    gone(&test);

    let id = test.session("haiku", "ask");
    test.send(&id, "hello");
    test.wait(&id, "turn_finished", 1);
    assert!(running(&test), "the second is not kept");
    let stop = Command::new("kill")
        .arg(test.daemon.id().to_string())
        .status();
    assert!(stop.unwrap().success());
    gone(&test);
}

#[test]
fn what_is_added_to_a_running_turn_reaches_it_once() {
    let mut test = Fixture::keeping();
    // The fake waits for one more message before it ends the turn.
    fs::write(test.home.path().join("more"), "").unwrap();
    let id = test.session("haiku", "ask");
    test.send(&id, "write it");
    let approval = test.wait(&id, "approval_requested", 1)[0]["approval"].clone();
    let added = json!({"session_id":id,"text":"and hurry","delivery":"steer"});
    test.call("sessions.send", added);
    let answer = json!({"session_id":id,"approval_id":approval["id"],"decision":"allow_once"});
    test.call("approvals.respond", answer);
    // Recorded once it is on its way to the agent.
    test.wait(&id, "message", 2);
    test.wait(&id, "turn_finished", 1);
    test.send(&id, "and now?");
    test.wait(&id, "turn_finished", 2);
    assert_eq!(test.read("frames").matches("and hurry").count(), 1);
}

/// Planning holds a session in full access to reading, until the plan is approved.
#[test]
fn a_session_plans_and_then_works_with_its_own_permissions() {
    let mut test = Fixture::keeping();
    let id = test.session("default", "full_access");
    let plan = |on: bool| json!({"session_id":id,"plan":on});
    let session = test.call("sessions.update", plan(true));
    assert_eq!(
        (&session["plan"], &session["preset"]),
        (&json!(true), &json!("full_access"))
    );
    test.send(&id, "add a button");
    test.wait(&id, "turn_finished", 1);
    assert!(test.args().contains("--tools=Read,") && !test.args().contains("bypassPermissions"));
    let asked = test.read("frames");
    let asked = asked.lines().last().unwrap();
    assert!(
        asked.contains("add a button") && asked.contains("<proposed_plan>"),
        "{asked}"
    );
    assert_eq!(test.wait(&id, "turn_started", 1)[0]["plan"], true);

    assert!(
        test.call("sessions.update", plan(false))
            .get("plan")
            .is_none()
    );
    test.send(&id, "carry it out");
    test.wait(&id, "turn_finished", 2);
    assert!(!test.args().contains("--tools=Read,"), "{}", test.args());
    assert!(test.args().contains("--resume"));
    let asked = test.read("frames");
    let asked = asked.lines().last().unwrap();
    assert!(
        asked.contains("carry it out") && asked.contains("turned off"),
        "{asked}"
    );
    assert!(!asked.contains("<proposed_plan>"));
    assert!(test.wait(&id, "turn_started", 2)[1].get("plan").is_none());

    // Not in the middle of a turn, which keeps what it started with.
    test.send(&id, "wait for ever");
    test.wait(&id, "tool_call", 1);
    let request = json!({"jsonrpc":"2.0","id":7,"method":"sessions.update","params":plan(true)});
    writeln!(test.socket.get_mut(), "{request}").unwrap();
    let mut reply = String::new();
    while !reply.contains(r#""id":7"#) {
        reply.clear();
        test.socket.read_line(&mut reply).unwrap();
    }
    assert!(reply.contains("running turn"), "{reply}");
}

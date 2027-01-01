//! A real daemon and a fake `codex app-server`. No account or network required.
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

/// Speaks Codex's protocol as version 0.167 does. A message with `change` changes two files,
/// `run` runs a command, `store` uses a tool of an MCP server, `wait` never ends. `$HOME/out`:
/// not signed in; `$HOME/managed`: the permissions are not taken; `$HOME/limit`: used up;
/// `$HOME/lost`: the conversation is not there any more.
const CODEX: &str = r#"#!/bin/sh
[ "$*" = app-server ] || exit 1
say() { printf '%s\n' "$1"; }
note() { say '{"method":"'"$1"'","params":{"threadId":"conv","turnId":"t1",'"$2"'}}'; }
started() { note item/started '"item":'"$1"; }
ended() { note item/completed '"item":'"$1"; }
text() {
  started '{"type":"agentMessage","id":"'$1'","text":""}'
  note item/agentMessage/delta '"itemId":"'$1'","delta":"'"$2"'"'
  ended '{"type":"agentMessage","id":"'$1'","text":"'"$2$3"'"}'
}
tokens() { note thread/tokenUsage/updated '"tokenUsage":{"total":{"inputTokens":'$1',"cachedInputTokens":'$2',"outputTokens":'$3'},"last":{"inputTokens":10,"cachedInputTokens":4,"outputTokens":2}}'; }
answer() { read -r reply; printf '%s\n' "$reply" >> "$HOME/answers"; }
printf '%s\n' "$CODEX_HOME" >> "$HOME/homes"
while read -r line; do
  printf '%s\n' "$line" >> "$HOME/frames"
  id=$(printf '%s' "$line" | sed -E 's/.*"id":("[^"]*"|[0-9]+).*/\1/')
  case "$line" in
    *'"method":"initialize"'*) say '{"id":'$id',"result":{"userAgent":"x"}}';;
    *'"account/read"'*)
      if [ -e "$HOME/out" ]; then say '{"id":'$id',"result":{"account":null,"requiresOpenaiAuth":true}}'
      else say '{"id":'$id',"result":{"account":{"type":"chatgpt"},"requiresOpenaiAuth":true}}'; fi;;
    *'"config/read"'*) say '{"id":'$id',"result":{"layers":[],"config":{"model":"own","developer_instructions":"Be kind.","mcp_servers":{"notes":{"command":"n","default_tools_approval_mode":"approve"}},"hooks":{"state":{"'"$HOME"'/.codex/hooks.json:stop:0:0":{"trusted_hash":"h"}}}}}}';;
    *'"hooks/list"'*) say '{"id":'$id',"result":{"data":[{"hooks":[{"key":"'"$CODEX_HOME"'/hooks.json:stop:0:0","eventName":"stop"},{"key":"'"$CODEX_HOME"'/hooks.json:permission_request:0:0","eventName":"permissionRequest"}]}]}}';;
    *'"thread/resume"'*|*'"thread/start"'*)
      policy='{"granular":{"sandbox_approval":true,"rules":true,"skill_approval":true,"request_permissions":false,"mcp_elicitations":true}}'
      sandbox='{"type":"readOnly","networkAccess":false}'
      case "$line" in
        *'"approvalPolicy":"never"'*) policy='"never"';;
        *'"approvalPolicy":"on-request"'*) policy='"on-request"'; sandbox='{"type":"dangerFullAccess"}';;
      esac
      [ -e "$HOME/managed" ] && policy='"on-request"'
      case "$line" in *thread/resume*) if [ -e "$HOME/lost" ]; then
        rm "$HOME/lost"; say '{"id":'$id',"error":{"code":-32600,"message":"no rollout found"}}'; continue
      fi;; esac
      say '{"id":'$id',"result":{"thread":{"id":"conv"},"approvalPolicy":'"$policy"',"approvalsReviewer":"user","sandbox":'"$sandbox"'}}';;
    *'"turn/interrupt"'*) say '{"id":'$id',"result":{}}';;
    *'"turn/steer"'*) say '{"id":'$id',"result":{"turnId":"t1"}}'
      case "$line" in *"inspect this"*) text m4 'Seen.'; note turn/completed '"turn":{"id":"t1","status":"completed","error":null}' ;; esac;;
    *'"turn/start"'*)
      say '{"method":"thread/tokenUsage/updated","params":{"threadId":"conv","turnId":"t0","tokenUsage":{"total":{"inputTokens":100,"cachedInputTokens":50,"outputTokens":20},"last":{"inputTokens":100,"cachedInputTokens":50,"outputTokens":20}}}}'
      say '{"id":'$id',"result":{"turn":{"id":"t1"}}}'
      if [ -e "$HOME/limit" ]; then
        note error '"willRetry":true,"error":{"message":"Reconnecting... 1/5"}'
        note turn/completed '"turn":{"id":"t1","status":"failed","error":{"message":"You (a@b.c) hit your limit","codexErrorInfo":"usageLimitExceeded"}}'
        continue
      fi
      note item/reasoning/summaryTextDelta '"itemId":"r","delta":"Hm."'
      text m1 'First' '.'
      text m2 'Second.'
      status=completed
      case "$line" in
        *change*)
          item='{"type":"fileChange","id":"c1","changes":[{"path":"'"$PWD"'/new.txt","kind":{"type":"add"},"diff":"hi\n"},{"path":"'"$PWD"'/a.txt","kind":{"type":"update","move_path":null},"diff":"@@ -7,2 +7,2 @@\n seven\n-x\n+y\n"}],"status":'
          started "$item"'"inProgress"}'
          say '{"id":0,"method":"item/fileChange/requestApproval","params":{"threadId":"conv","turnId":"t1","itemId":"c1"}}'
          answer
          case "$reply" in *decline*) status=declined;; esac
          ended "$item"'"'$status'"}';;
        *run*)
          item='{"type":"commandExecution","id":"x1","command":"/bin/zsh -lc '"'"'echo \"hi\" > b.txt'"'"'","source":"agent","commandActions":[{"type":"unknown"}],"status":'
          started "$item"'"inProgress"}'
          say '{"id":1,"method":"item/commandExecution/requestApproval","params":{"threadId":"conv","turnId":"t1","itemId":"x1","command":"/bin/zsh -lc '"'"'echo \"hi\" > b.txt'"'"'","reason":"May I write?"}}'
          answer
          case "$reply" in *decline*) status=declined;; esac
          ended "$item"'"'$status'","aggregatedOutput":"out","exitCode":0}';;
        *store*)
          item='{"type":"mcpToolCall","id":"s1","server":"notes","tool":"store","arguments":{"word":"plum"},"status":'
          started "$item"'"inProgress"}'
          say '{"id":2,"method":"mcpServer/elicitation/request","params":{"threadId":"conv","turnId":"t1","serverName":"notes","mode":"form","_meta":{"codex_approval_kind":"mcp_tool_call","tool_name":"store","tool_params":{"word":"plum"}},"message":"Allow?"}}'
          answer
          ended "$item"'"completed","result":{"content":[{"type":"text","text":"stored"}]}}'
          say '{"id":3,"method":"item/tool/requestUserInput","params":{"threadId":"conv","questions":[]}}'
          answer;;
        *wait*) started '{"type":"commandExecution","id":"w1","command":"sleep 99","status":"inProgress"}'; continue;;
      esac
      note turn/plan/updated '"plan":[{"step":"one","status":"completed"},{"step":"two","status":"inProgress"}]'
      tokens 110 54 22
      tokens 120 58 24
      text m3 'Done.'
      note turn/completed '"turn":{"id":"t1","status":"completed","error":null}';;
  esac
done
"#;

struct Daemon {
    child: Child,
    dir: tempfile::TempDir,
    socket: BufReader<UnixStream>,
    /// Approvals are only asked while a client watches the session.
    watcher: BufReader<UnixStream>,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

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

fn of(events: &[Value], kind: &str) -> Vec<Value> {
    let events = events.iter().filter(|event| event["type"] == kind);
    events.cloned().collect()
}

impl Daemon {
    fn start() -> Self {
        Self::with_idle_seconds(0)
    }

    fn with_idle_seconds(seconds: u64) -> Self {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let home = dir.path();
        let bin = home.join(".local/bin");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(home.join("work")).unwrap();
        fs::create_dir_all(home.join(".codex")).unwrap();
        fs::write(home.join(".codex/auth.json"), "{}").unwrap();
        fs::write(bin.join("codex"), CODEX).unwrap();
        fs::set_permissions(bin.join("codex"), fs::Permissions::from_mode(0o700)).unwrap();
        let root = home.join("local");
        let child = Command::new(env!("CARGO_BIN_EXE_d1vd"))
            .env_clear()
            .env("HOME", home)
            .env("PATH", "/usr/bin:/bin")
            .env("D1V_AGENT_IDLE_SECS", seconds.to_string())
            .env("D1V_LOCAL_HOME", &root)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let path = d1v_core::Paths::new(&root).socket();
        let start = Instant::now();
        let connect = || loop {
            if let Ok(stream) = UnixStream::connect(&path) {
                let timeout = Some(Duration::from_secs(10));
                stream.set_read_timeout(timeout).unwrap();
                let mut socket = BufReader::new(stream);
                let hello = json!({"protocol":1,"client":"test","client_version":"0"});
                call(&mut socket, "hello", hello);
                return socket;
            }
            assert!(start.elapsed() < Duration::from_secs(15));
            sleep(Duration::from_millis(20));
        };
        let (socket, watcher) = (connect(), connect());
        Self {
            child,
            dir,
            socket,
            watcher,
        }
    }

    fn home(&self) -> &Path {
        self.dir.path()
    }

    fn work(&self) -> PathBuf {
        self.home().join("work")
    }

    fn session(&mut self, preset: &str, model: &str) -> Value {
        let create = json!({"cwd":self.work(),"title":"T","provider":"agent:codex",
            "model":model,"preset":preset});
        let id = call(&mut self.socket, "sessions.create", create)["id"].clone();
        let watch = json!({"session_id":id});
        call(&mut self.watcher, "events.subscribe", watch);
        id
    }

    fn events(&mut self, id: &Value) -> Vec<Value> {
        let get = json!({"session_id":id,"limit":500});
        let list = call(&mut self.socket, "events.list", get);
        list["events"].as_array().unwrap().clone()
    }

    fn wait(&mut self, id: &Value, ready: &dyn Fn(&[Value]) -> bool) -> Vec<Value> {
        let start = Instant::now();
        loop {
            let events = self.events(id);
            if ready(&events) {
                return events;
            }
            assert!(start.elapsed() < Duration::from_secs(20), "{events:?}");
            sleep(Duration::from_millis(30));
        }
    }

    /// Sends a message, gives `answer` to every question, and returns the turn's events.
    fn turn(&mut self, id: &Value, text: &str, answer: Value) -> Vec<Value> {
        let before = self.events(id).len();
        let send = json!({"session_id":id,"text":text});
        call(&mut self.socket, "sessions.send", send);
        let mut answered = 0;
        loop {
            let events = self.wait(id, &|events| {
                let new = &events[before..];
                of(new, "approval_requested").len() > answered
                    || !of(new, "turn_finished").is_empty()
            });
            let new = events[before..].to_vec();
            let asked = of(&new, "approval_requested");
            if asked.len() == answered {
                return new;
            }
            let mut reply = answer.clone();
            reply["session_id"] = id.clone();
            reply["approval_id"] = asked[answered]["approval"]["id"].clone();
            call(&mut self.socket, "approvals.respond", reply);
            answered += 1;
        }
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.home().join(name)).unwrap_or_default()
    }

    /// What Codex was last asked with this method.
    fn sent(&self, method: &str) -> Value {
        let frames = self.read("frames");
        let frame = frames
            .lines()
            .rfind(|line| line.contains(&format!("\"method\":\"{method}\"")));
        serde_json::from_str::<Value>(frame.unwrap()).unwrap()["params"].take()
    }
}

fn yes() -> Value {
    json!({"decision":"allow_once"})
}

#[test]
fn codex_works_as_its_own_agent_with_our_approvals() {
    let mut daemon = Daemon::start();
    let id = daemon.session("ask", "default");
    let done = daemon.turn(&id, "please change it", yes());
    let approval = of(&done, "approval_requested")[0]["approval"].clone();
    let diff = approval["diff"].as_str().unwrap();
    assert!(diff.contains("b/new.txt") && diff.contains("+hi"), "{diff}");
    assert!(
        diff.contains("--- a/a.txt\n+++ b/a.txt\n@@ -7,2 +7,2 @@\n seven\n-x\n+y\n"),
        "{diff}"
    );
    assert_eq!(
        daemon.read("answers").trim(),
        r#"{"id":0,"result":{"decision":"accept"}}"#
    );
    let finished = &of(&done, "turn_finished")[0];
    assert_eq!(finished["outcome"], "completed");
    // Of this turn, not of the whole conversation.
    assert_eq!(finished["usage"]["input_tokens"], 20);
    assert_eq!(finished["usage"]["cached_tokens"], 8);
    assert_eq!(finished["usage"]["output_tokens"], 4);
    let said: Vec<Value> = of(&done, "assistant_text")
        .iter()
        .map(|event| event["text"].clone())
        .collect();
    assert_eq!(said, ["First.\n\nSecond.", "Done."]);
    assert_eq!(of(&done, "reasoning")[0]["text"], "Hm.");
    assert_eq!(of(&done, "tool_result")[0]["status"], "ok");
    assert_eq!(of(&done, "todo")[0]["items"][1]["status"], "in_progress");

    // Said again with every request, whatever the user's settings are.
    let start = daemon.sent("thread/start");
    assert_eq!(
        start["approvalPolicy"]["granular"]["request_permissions"],
        false
    );
    assert_eq!(start["sandbox"], "read-only");
    assert_eq!(start["approvalsReviewer"], "user");
    assert!(start.get("model").is_none());
    let asks = &start["config"]["mcp_servers"]["notes"]["default_tools_approval_mode"];
    assert_eq!(asks, "auto");
    let told = start["developerInstructions"].as_str().unwrap();
    assert!(told.starts_with("Be kind.") && told.contains("require_escalated"));
    let turn = daemon.sent("turn/start");
    assert_eq!(turn["approvalPolicy"], start["approvalPolicy"]);
    assert_eq!(turn["sandboxPolicy"]["type"], "readOnly");

    let ran = daemon.turn(&id, "now run it", yes());
    let approval = &of(&ran, "approval_requested")[0]["approval"];
    assert_eq!(approval["subject"], r#"echo "hi" > b.txt"#);
    assert!(approval["summary"].as_str().unwrap().contains("May I"));
    assert_eq!(of(&ran, "tool_call")[0]["name"], "shell");
    assert_eq!(of(&ran, "tool_result")[0]["output"], "out");
    assert_eq!(of(&ran, "tool_result")[0]["detail"]["exit_code"], 0);
    // The same conversation, with only the new message.
    assert_eq!(daemon.sent("thread/resume")["threadId"], "conv");
    let input = daemon.sent("turn/start")["input"].to_string();
    assert!(input.contains("now run it") && !input.contains("please change"));

    let stored = daemon.turn(&id, "store it", yes());
    assert_eq!(of(&stored, "tool_call").len(), 1);
    assert_eq!(of(&stored, "tool_call")[0]["name"], "mcp__notes__store");
    assert_eq!(of(&stored, "tool_result")[0]["output"], "stored");
    let answers = daemon.read("answers");
    assert!(answers.contains(r#""action":"accept""#));
    // A question to the user gets no answer from us.
    assert!(answers.contains(r#"{"id":3,"result":{"answers":{}}}"#));

    // One that is gone starts anew, with what was said before.
    fs::write(daemon.home().join("lost"), "").unwrap();
    daemon.turn(&id, "go on", yes());
    let input = daemon.sent("turn/start")["input"].to_string();
    assert!(input.contains("earlier_conversation") && input.contains("please change"));
}

#[test]
fn a_refusal_reaches_codex_and_a_stop_interrupts_it() {
    let mut daemon = Daemon::start();
    let id = daemon.session("ask", "gpt-x");
    let answer = json!({"decision":"reject","feedback":"use c.txt"});
    let done = daemon.turn(&id, "run it", answer);
    assert_eq!(of(&done, "tool_result")[0]["status"], "denied");
    assert!(daemon.read("answers").contains(r#""decision":"decline""#));
    // The reason reaches the turn that asked, not one of its own afterwards.
    let added = daemon.sent("turn/steer");
    assert_eq!(added["expectedTurnId"], "t1");
    assert_eq!(added["input"][0]["text"], "use c.txt");
    assert_eq!(daemon.sent("turn/start")["model"], "gpt-x");
    assert_eq!(
        daemon
            .read("frames")
            .matches(r#""method":"turn/start""#)
            .count(),
        1
    );

    let send = json!({"session_id":id,"text":"wait"});
    call(&mut daemon.socket, "sessions.send", send);
    daemon.wait(&id, &|events| {
        let calls = of(events, "tool_call");
        calls.iter().any(|call| call["call_id"] == "w1")
    });
    let stop = json!({"session_id":id});
    call(&mut daemon.socket, "sessions.interrupt", stop);
    let events = daemon.wait(&id, &|events| of(events, "turn_finished").len() == 2);
    assert_eq!(of(&events, "turn_finished")[1]["outcome"], "interrupted");
    let start = Instant::now();
    while !daemon.read("frames").contains("turn/interrupt") {
        assert!(start.elapsed() < Duration::from_secs(5));
        sleep(Duration::from_millis(20));
    }
    assert_eq!(daemon.sent("turn/interrupt")["turnId"], "t1");
}

#[test]
fn every_preset_is_kept() {
    let mut daemon = Daemon::start();
    let id = daemon.session("accept_edits", "default");
    let done = daemon.turn(&id, "change it", yes());
    assert!(of(&done, "approval_requested").is_empty());
    assert_eq!(of(&done, "tool_result")[0]["status"], "ok");
    let done = daemon.turn(&id, "run it", yes());
    assert_eq!(of(&done, "approval_requested").len(), 1);
    // A link that leads out of the folder does not make it one of the session's files.
    let outside = daemon.home().join("elsewhere.txt");
    fs::write(&outside, "").unwrap();
    std::os::unix::fs::symlink(&outside, daemon.work().join("a.txt")).unwrap();
    let done = daemon.turn(&id, "change it", yes());
    assert_eq!(of(&done, "approval_requested").len(), 1);

    let id = daemon.session("read_only", "default");
    let done = daemon.turn(&id, "change it", yes());
    assert!(of(&done, "approval_requested").is_empty());
    assert_eq!(of(&done, "tool_result")[0]["status"], "denied");
    let start = daemon.sent("thread/start");
    assert_eq!(start["approvalPolicy"], "never");
    assert_eq!(start["config"]["features"]["hooks"], false);

    let id = daemon.session("full_access", "default");
    let done = daemon.turn(&id, "run it", yes());
    assert!(of(&done, "approval_requested").is_empty());
    assert_eq!(of(&done, "tool_result")[0]["status"], "ok");
    let start = daemon.sent("thread/start");
    assert_eq!(start["sandbox"], "danger-full-access");
    // Nothing of the user's is set aside: all that is added is D1V's own tools.
    let added = start["config"].as_object().unwrap();
    assert!(added.keys().all(|key| key == "mcp_servers"), "{added:?}");
}

#[test]
fn rules_and_hooks_do_not_answer_for_the_user() {
    let mut daemon = Daemon::start();
    let real = daemon.home().join(".codex");
    fs::create_dir(real.join("rules")).unwrap();
    fs::write(real.join("rules/default.rules"), "").unwrap();
    fs::write(real.join("config.toml"), "").unwrap();
    let id = daemon.session("ask", "default");
    daemon.turn(&id, "hi", yes());
    let homes = daemon.read("homes");
    let home = Path::new(homes.trim());
    assert!(!home.join("rules").exists());
    for name in ["auth.json", "config.toml", "sessions"] {
        let target = fs::canonicalize(real.join(name)).unwrap();
        assert_eq!(fs::canonicalize(home.join(name)).unwrap(), target);
        assert!(fs::read_link(home.join(name)).is_ok(), "{name}");
    }
    let config = &daemon.sent("thread/start")["config"];
    let state = &config["hooks"]["state"];
    let key = |name: &str| format!("{}/hooks.json:{name}:0:0", home.display());
    assert_eq!(state[key("permission_request")]["enabled"], false);

    // Where everything is allowed, Codex is left as it is.
    let id = daemon.session("full_access", "default");
    daemon.turn(&id, "hi", yes());
    assert_eq!(daemon.read("homes").lines().last(), Some(""));

    // A sign-in in the keychain belongs to the real folder, so the rules would hold.
    fs::remove_file(real.join("auth.json")).unwrap();
    let id = daemon.session("ask", "default");
    let done = daemon.turn(&id, "hi", yes());
    assert_eq!(of(&done, "turn_finished")[0]["outcome"], "failed");
    let said = of(&done, "error")[0]["message"].to_string();
    assert!(said.contains("rules"), "{said}");
}

#[test]
fn moved_project_reports_the_folder_and_recovers_after_restore() {
    let mut daemon = Daemon::start();
    let id = daemon.session("full_access", "default");
    let moved = daemon.home().join("moved");
    fs::rename(daemon.work(), &moved).unwrap();
    let failed = daemon.turn(&id, "hi", yes());
    let message = of(&failed, "error")[0]["message"].to_string();
    assert!(
        message.contains("session folder") && !message.contains("sign-in"),
        "{message}"
    );
    assert!(!daemon.work().exists());
    assert!(daemon.read("frames").is_empty());

    fs::rename(moved, daemon.work()).unwrap();
    let done = daemon.turn(&id, "try again", yes());
    assert_eq!(of(&done, "turn_finished")[0]["outcome"], "completed");
}

#[test]
fn moving_a_project_also_blocks_reuse_of_a_running_codex() {
    let mut daemon = Daemon::with_idle_seconds(60);
    let id = daemon.session("ask", "default");
    let done = daemon.turn(&id, "hi", yes());
    assert_eq!(of(&done, "turn_finished")[0]["outcome"], "completed");
    let frames = daemon.read("frames");
    fs::rename(daemon.work(), daemon.home().join("moved")).unwrap();
    let failed = daemon.turn(&id, "go on", yes());
    assert!(
        of(&failed, "error")[0]["message"]
            .to_string()
            .contains("session folder")
    );
    assert_eq!(daemon.read("frames"), frames);
}

#[test]
fn what_is_wrong_is_said_in_our_words() {
    let mut daemon = Daemon::start();
    for (file, words) in [
        ("out", "requires sign-in"),
        ("managed", "permissions"),
        ("limit", "quota is used up"),
    ] {
        fs::write(daemon.home().join(file), "").unwrap();
        let id = daemon.session("ask", "default");
        let done = daemon.turn(&id, "hi", yes());
        let said = of(&done, "error")[0]["message"].to_string();
        assert!(said.contains(words) && !said.contains("a@b.c"), "{said}");
        fs::remove_file(daemon.home().join(file)).unwrap();
    }
}

#[test]
fn send_now_passes_a_queued_screenshot_and_mention_to_the_running_turn() {
    let mut daemon = Daemon::start();
    let id = daemon.session("ask", "gpt-6.2");
    let shot = daemon.work().join("shot.png");
    let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR composer";
    fs::write(&shot, png).unwrap();
    fs::write(daemon.work().join("note.txt"), "hello").unwrap();
    call(
        &mut daemon.socket,
        "sessions.send",
        json!({"session_id":id,"text":"wait"}),
    );
    daemon.wait(&id, &|events| {
        of(events, "tool_call").iter().any(|c| c["call_id"] == "w1")
    });
    let queued = call(
        &mut daemon.socket,
        "sessions.send",
        json!({"session_id":id,"text":"inspect this","delivery":"queue",
        "attachments":[{"path":shot,"name":"shot.png","mime":"image/png","kind":"image"}],
        "mentions":[{"kind":"file","path":"note.txt"}]}),
    );
    let promoted = call(
        &mut daemon.socket,
        "inbox.promote",
        json!({"session_id":id,"id":queued["inbox_id"]}),
    );
    assert_eq!(promoted["delivery"], "steer");
    let events = daemon.wait(&id, &|events| !of(events, "turn_finished").is_empty());
    let added = daemon.sent("turn/steer");
    assert_eq!(added["expectedTurnId"], "t1");
    let text = added["input"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("inspect this") && text.contains("shot.png") && text.contains("note.txt")
    );
    assert_eq!(
        added["input"][1]["url"],
        format!("data:image/png;base64,{}", d1v_core::base64(png))
    );
    let messages: Vec<_> = of(&events, "message")
        .into_iter()
        .filter(|m| m["text"] == "inspect this")
        .collect();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["attachments"][0]["name"], "shot.png");
    assert_eq!(messages[0]["mentions"][0]["path"], "note.txt");
    assert_eq!(
        call(&mut daemon.socket, "inbox.list", json!({"session_id":id}))["items"],
        json!([])
    );
    daemon.turn(&id, "another question", yes());
    let input = daemon.sent("turn/start")["input"].to_string();
    assert!(
        input.contains("another question")
            && !input.contains("inspect this")
            && !input.contains("shot.png"),
        "{input}"
    );
}

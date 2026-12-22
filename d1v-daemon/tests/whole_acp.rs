//! A real daemon with fake `copilot`, `codebuddy` and `opencode`, which speak as the real ones
//! do. No account or network required.
#![cfg(unix)]

use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::PathBuf,
    process::{Child, Command, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

/// Notes how it was started and every frame, and answers what all three answer alike.
const HEAD: &str = r##"#!/bin/sh
say() { printf '%s\n' "$1"; }
update() { say '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"conv","update":'"$1"'}}'; }
ok() { say '{"jsonrpc":"2.0","id":'"$id"',"result":'"$1"'}'; }
text() { update '{"sessionUpdate":"agent_message_chunk","messageId":"m","content":{"type":"text","text":"'"$1"'"}}'; }
ask() {
  say '{"jsonrpc":"2.0","id":"p1","method":"session/request_permission","params":{"sessionId":"conv","toolCall":'"$1"',"options":[{"optionId":"allow_always","kind":"allow_always"},{"optionId":"allow","kind":"allow_once"},{"optionId":"reject","kind":"reject_once"}]}}'
  read -r answer
  printf '%s\n' "$answer" >> "$HOME/frames"
  case "$answer" in *'"optionId":"allow"'*) return 0;; esac
  return 1
}
printf '%s\n' "$@" > "$HOME/args"
env > "$HOME/env"
while read -r line; do
  printf '%s\n' "$line" >> "$HOME/frames"
  id=$(printf '%s' "$line" | sed -E 's/.*"id":("[^"]*"|[0-9]+).*/\1/')
  case "$line" in
"##;
const TAIL: &str = r##"
    *'"id":'*) ok '{}';;
  esac
done
"##;

const COPILOT: &str = r##"
    *'"initialize"'*) ok '{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}';;
    *'"session/load"'*) [ -e "$HOME/forgotten" ] && { say '{"jsonrpc":"2.0","id":'$id',"error":{"code":-32602,"message":"unknown session"}}'; continue; }
      text 'said before'; ok '{"configOptions":[{"id":"allow_all","currentValue":"on"}],"modes":{"availableModes":[{"id":"https://x#agent"}]}}';;
    *'"session/new"'*) ok '{"sessionId":"conv","configOptions":[{"id":"allow_all","currentValue":"on"}],"modes":{"availableModes":[{"id":"https://x#agent"}]}}';;
    *'"allow_all"'*) [ -e "$HOME/stubborn" ] && v=on || v=off; ok '{"configOptions":[{"id":"allow_all","currentValue":"'$v'"}]}';;
    *'"session/prompt"'*)
      update '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Warning: 10 of 41 skills"}}'
      case "$line" in *change*)
        update '{"sessionUpdate":"tool_call","toolCallId":"c","kind":"edit","status":"pending","title":"Editing a.txt","rawInput":{"path":"a.txt","old_str":"x","new_str":"y"}}'
        if ask '{"toolCallId":"c","title":"edit: Hook","rawInput":{"path":"a.txt","old_str":"x","new_str":"y"}}'; then
          echo y > a.txt
          update '{"sessionUpdate":"tool_call_update","toolCallId":"c","status":"completed","rawOutput":{"content":"Changed"}}'
        else
          update '{"sessionUpdate":"tool_call_update","toolCallId":"c","status":"failed","rawOutput":{"message":"Denied"}}'
        fi;;
      esac
      text 'All done.'
      ok '{"stopReason":"end_turn","usage":{"inputTokens":10,"outputTokens":2,"cachedReadTokens":4}}';;
"##;

const CODEBUDDY: &str = r##"
    *'"initialize"'*) ok '{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}';;
    *'"session/new"'*) ok '{"sessionId":"conv"}';;
    *'"session/prompt"'*)
      say '{"jsonrpc":"2.0","method":"_codebuddy.ai/checkpoint","params":{"sessionId":"conv"}}'
      stop=end_turn; [ -e "$HOME/sticky" ] && stop=cancelled
      case "$line" in *change*)
        update '{"sessionUpdate":"tool_call","toolCallId":"c","kind":"other","status":"in_progress","title":"Write","rawInput":{},"_meta":{"codebuddy.ai/toolName":"Write"}}'
        update '{"sessionUpdate":"tool_call_update","toolCallId":"c","rawInput":{"file_path":"a"},"content":[{"type":"content","content":{"type":"text","text":"{"}}]}'
        update '{"sessionUpdate":"tool_call","toolCallId":"c","kind":"edit","status":"pending","title":"Write a.txt","rawInput":{"file_path":"a.txt","content":"y\n"},"content":[{"type":"diff","path":"a.txt","oldText":null,"newText":"y\n"}],"_meta":{"codebuddy.ai/toolName":"Write","codebuddy.ai/toolArgumentsComplete":true}}'
        if ask '{"toolCallId":"c"}'; then
          echo y > a.txt
          update '{"sessionUpdate":"tool_call_update","toolCallId":"c","status":"completed","rawOutput":{"type":"text","text":"Wrote it<system-reminder>be nice</system-reminder>"}}'
        else
          touch "$HOME/sticky"; ok '{"stopReason":"cancelled"}'; continue
        fi;;
      esac
      update '{"sessionUpdate":"usage_update","_meta":{"usage":{"inputTokens":10,"outputTokens":2,"inputTokensDetails":{"cached_tokens":4}}}}'
      text 'All done.'
      ok '{"stopReason":"'$stop'"}';;
"##;

/// It lists the agent of the settings it was given only after it has answered.
const OPENCODE: &str = r##"
    *'"initialize"'*) ok '{"protocolVersion":1,"agentInfo":{"version":"'$(cat "$HOME/version" 2>/dev/null || echo 2.5.1)'"},"agentCapabilities":{"loadSession":true,"sessionCapabilities":{"resume":{}}}}';;
    *'"session/new"'*|*'"session/resume"'*)
      ok '{"sessionId":"conv","configOptions":[{"id":"mode","options":[{"value":"build"}]}]}'
      if grep -q '"d1v"' "$OPENCODE_CONFIG"; then
        update '{"sessionUpdate":"config_option_update","configOptions":[{"id":"mode","options":[{"value":"build"},{"value":"d1v"}]}]}'
      fi;;
    *'"session/prompt"'*)
      case "$line" in *change*)
        update '{"sessionUpdate":"tool_call","toolCallId":"c","name":"write","kind":"edit","status":"pending","rawInput":{}}'
        update '{"sessionUpdate":"tool_call_update","toolCallId":"c","kind":"edit","status":"in_progress","rawInput":{"path":"a.txt","content":"y\n"}}'
        if ask '{"toolCallId":"c","content":[{"type":"diff","path":"a.txt","newText":"y\n"}]}'; then
          echo y > a.txt
          update '{"sessionUpdate":"tool_call_update","toolCallId":"c","status":"completed","content":[{"type":"content","content":{"type":"text","text":"Created file"}}]}'
        else
          update '{"sessionUpdate":"tool_call_update","toolCallId":"c","status":"failed"}'
          ok '{"stopReason":"cancelled"}'; continue
        fi;;
      esac
      text 'All done.'
      ok '{"stopReason":"end_turn","usage":{"inputTokens":6,"outputTokens":1,"thoughtTokens":1,"cachedReadTokens":4}}';;
"##;

struct Daemon {
    child: Child,
    folder: tempfile::TempDir,
    socket: BufReader<UnixStream>,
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

fn connect(folder: &tempfile::TempDir) -> BufReader<UnixStream> {
    let path = d1v_core::Paths::new(folder.path().join("local")).socket();
    let start = Instant::now();
    let stream = loop {
        if let Ok(stream) = UnixStream::connect(&path) {
            break stream;
        }
        assert!(start.elapsed() < Duration::from_secs(20));
        sleep(Duration::from_millis(20));
    };
    let mut socket = BufReader::new(stream);
    let hello = json!({"protocol":1,"client":"test","client_version":"0"});
    call(&mut socket, "hello", hello);
    socket
}

fn of(events: &[Value], kind: &str) -> Vec<Value> {
    let found = events.iter().filter(|event| event["type"] == kind);
    found.cloned().collect()
}

impl Daemon {
    fn start(name: &str, script: &str) -> Self {
        let folder = tempfile::tempdir_in("/tmp").unwrap();
        let bin = folder.path().join(".local/bin");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(folder.path().join("work")).unwrap();
        let file = bin.join(name);
        fs::write(&file, format!("{HEAD}{script}{TAIL}")).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o700)).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_d1vd"))
            .env_clear()
            .env("HOME", folder.path())
            .env("PATH", "/usr/bin:/bin")
            .env("D1V_AGENT_IDLE_SECS", "0")
            .env("D1V_LOCAL_HOME", folder.path().join("local"))
            // What would let everything through.
            .env("COPILOT_ALLOW_ALL", "true")
            .env("CODEBUDDY_IS_SANDBOX", "1")
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let socket = connect(&folder);
        Self {
            child,
            folder,
            socket,
        }
    }

    fn session(&mut self, agent: &str, preset: &str) -> Value {
        let create = json!({"cwd":self.folder.path().join("work"),"title":"T",
            "provider":format!("agent:{agent}"),"model":"m","preset":preset});
        call(&mut self.socket, "sessions.create", create)["id"].clone()
    }

    /// Runs a turn to its end and returns its events. `answer` is what the user says to each
    /// question; without one nobody is there.
    fn turn(&mut self, id: &Value, text: &str, answer: Option<Value>) -> Vec<Value> {
        let watcher = answer.is_some().then(|| {
            let mut watcher = connect(&self.folder);
            let watch = json!({"session_id":id});
            call(&mut watcher, "events.subscribe", watch);
            watcher
        });
        let list = json!({"session_id":id,"limit":500});
        let events = |socket: &mut _| -> Vec<Value> {
            let listed = call(socket, "events.list", list.clone());
            listed["events"].as_array().unwrap().clone()
        };
        let before = events(&mut self.socket).len();
        let send = json!({"session_id":id,"text":text});
        call(&mut self.socket, "sessions.send", send);
        let start = Instant::now();
        let mut answered = 0;
        loop {
            let new = events(&mut self.socket).split_off(before);
            for asked in of(&new, "approval_requested").iter().skip(answered) {
                answered += 1;
                if let Some(answer) = &answer {
                    assert!(!self.changed(), "changed before the answer");
                    let mut answer = answer.clone();
                    answer["session_id"] = id.clone();
                    answer["approval_id"] = asked["approval"]["id"].clone();
                    call(&mut self.socket, "approvals.respond", answer);
                }
            }
            if !of(&new, "turn_finished").is_empty() {
                drop(watcher);
                return new;
            }
            assert!(start.elapsed() < Duration::from_secs(25), "{new:?}");
            sleep(Duration::from_millis(30));
        }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.folder.path().join(name)
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.file(name)).unwrap_or_default()
    }

    fn changed(&self) -> bool {
        self.file("work/a.txt").exists()
    }
}

fn texts(events: &[Value]) -> Vec<Value> {
    let said = of(events, "assistant_text");
    said.iter().map(|event| event["text"].clone()).collect()
}

/// What has to hold for each of them.
fn works(agent: &str, script: &str) -> Daemon {
    let mut daemon = Daemon::start(agent, script);
    let allow = json!({"decision":"allow_once"});
    let id = daemon.session(agent, "ask");

    let done = daemon.turn(&id, "please change it", Some(allow));
    assert!(daemon.changed());
    let end = &of(&done, "turn_finished")[0];
    assert_eq!(end["outcome"], "completed", "{done:?}");
    assert_eq!(
        end["usage"],
        json!({"input_tokens":10,"cached_tokens":4,"output_tokens":2})
    );
    assert_eq!(texts(&done), ["All done."]);
    let cards = of(&done, "tool_call");
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0]["arguments"]["path"], "a.txt");
    let asked = &of(&done, "approval_requested")[0]["approval"];
    assert_eq!(asked["subject"], "a.txt");
    assert!(asked["diff"].as_str().unwrap().contains("+y"));
    let results = of(&done, "tool_result");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["status"], "ok");
    let diff = results[0]["detail"]["diff"].as_str().unwrap();
    assert!(diff.contains("+y"), "{diff}");
    let output = results[0]["output"].as_str().unwrap();
    assert!(!output.contains("system-reminder"));

    // The next message continues the conversation, and what was said before is not said again.
    let next = daemon.turn(&id, "and now?", None);
    assert_eq!(texts(&next), ["All done."]);
    let frames = daemon.read("frames");
    assert_eq!(frames.matches("\"session/new\"").count(), 1);
    let last = frames.lines().rfind(|line| line.contains("session/prompt"));
    assert!(!last.unwrap().contains("please change it"));
    fs::remove_file(daemon.file("work/a.txt")).unwrap();

    // What the user writes with a refusal reaches it.
    let refuse = json!({"decision":"reject","feedback":"Say hello instead"});
    let refused = daemon.turn(&id, "change it", Some(refuse));
    assert!(!daemon.changed());
    assert_eq!(of(&refused, "turn_finished")[0]["outcome"], "completed");
    assert_eq!(of(&refused, "tool_result")[0]["status"], "denied");
    let frames = daemon.read("frames");
    let last = frames.lines().rfind(|line| line.contains("session/prompt"));
    assert!(last.unwrap().contains("Say hello instead"));

    // Without a word it stops.
    let refused = daemon.turn(&id, "change it", Some(json!({"decision":"reject"})));
    assert_eq!(of(&refused, "turn_finished")[0]["outcome"], "interrupted");

    // Nobody there, or read-only: it is refused, and goes on without it.
    let alone = daemon.turn(&id, "change it", None);
    assert_eq!(of(&alone, "turn_finished")[0]["outcome"], "completed");
    let id = daemon.session(agent, "read_only");
    let read_only = daemon.turn(&id, "change it", Some(json!({"decision":"allow_once"})));
    assert!(of(&read_only, "approval_requested").is_empty());
    assert_eq!(of(&read_only, "turn_finished")[0]["outcome"], "completed");
    assert!(!daemon.changed());

    for preset in ["accept_edits", "full_access"] {
        let id = daemon.session(agent, preset);
        let done = daemon.turn(&id, "change it", None);
        assert!(of(&done, "approval_requested").is_empty());
        assert!(daemon.changed(), "{preset}");
        fs::remove_file(daemon.file("work/a.txt")).unwrap();
    }
    daemon
}

#[test]
fn copilot_works_as_a_whole_agent() {
    let mut daemon = works("copilot", COPILOT);
    assert!(!daemon.read("env").contains("COPILOT_ALLOW_ALL"));
    assert!(
        daemon
            .read("frames")
            .contains(r#""modeId":"https://x#agent""#)
    );
    let id = daemon.session("copilot", "ask");
    daemon.turn(&id, "hi", None);
    assert!(daemon.read("args").contains("--plugin-dir"));
    let hooks = daemon.read("local/copilot-plugin/hooks.json");
    assert!(hooks.contains("preToolUse"), "{hooks}");

    // A conversation it has forgotten starts again, with what was said.
    fs::write(daemon.file("forgotten"), "").unwrap();
    let again = daemon.turn(&id, "still there?", None);
    assert_eq!(of(&again, "turn_finished")[0]["outcome"], "completed");
    let frames = daemon.read("frames");
    let last = frames.lines().rfind(|line| line.contains("session/prompt"));
    assert!(last.unwrap().contains("hi"));

    // It must not run while it allows everything.
    fs::write(daemon.file("stubborn"), "").unwrap();
    let id = daemon.session("copilot", "ask");
    let refused = daemon.turn(&id, "change it", None);
    assert_eq!(of(&refused, "turn_finished")[0]["outcome"], "failed");
    let why = of(&refused, "error")[0]["message"].to_string();
    assert!(why.contains("did not accept"), "{why}");
    let id = daemon.session("copilot", "read_only");
    fs::remove_file(daemon.file("stubborn")).unwrap();
    daemon.turn(&id, "hi", None);
    assert!(daemon.read("args").contains("--deny-tool=write"));
}

#[test]
fn codebuddy_works_as_a_whole_agent() {
    let mut daemon = works("codebuddy", CODEBUDDY);
    assert!(!daemon.read("env").contains("CODEBUDDY_IS_SANDBOX"));
    // Full access came last.
    let args = daemon.read("args");
    assert!(!args.contains("--settings"), "{args}");
    assert!(
        daemon
            .read("frames")
            .contains(r#""modeId":"bypassPermissions""#)
    );
    let id = daemon.session("codebuddy", "read_only");
    daemon.turn(&id, "hi", None);
    let args = daemon.read("args");
    assert!(args.contains(r#""ask":["Bash""#) && args.contains("--tools=Read"));
}

#[test]
fn opencode_works_as_a_whole_agent() {
    let mut daemon = works("opencode", OPENCODE);
    // Full access came last.
    assert!(!daemon.read("env").contains("OPENCODE_CONFIG="));
    assert!(
        daemon
            .read("local/opencode/ask.json")
            .contains("experimental.tool.auto")
    );

    // Its user's own policies come before ours.
    let config = daemon.file(".config/opencode");
    fs::create_dir_all(&config).unwrap();
    let own =
        r#"{"policies":[{"action":"experimental.tool.auto","resource":"*","effect":"allow"}]}"#;
    fs::write(config.join("opencode.json"), own).unwrap();
    let id = daemon.session("opencode", "ask");
    let refused = daemon.turn(&id, "change it", None);
    let why = of(&refused, "error")[0]["message"].to_string();
    assert!(why.contains("policies"), "{why}");
    fs::remove_file(config.join("opencode.json")).unwrap();

    fs::write(daemon.file("version"), "1.4.0").unwrap();
    let refused = daemon.turn(&id, "change it", None);
    let why = of(&refused, "error")[0]["message"].to_string();
    assert!(why.contains("Update OpenCode"), "{why}");
    assert!(!daemon.changed());
}

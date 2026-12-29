//! A real daemon and fake agents: `agy`, `dsh` and `mcode`. No account or network required.
#![cfg(unix)]

use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{fs::PermissionsExt, net::UnixStream},
    process::{Command, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

fn send(socket: &mut BufReader<UnixStream>, method: &str, params: Value) -> Value {
    let request = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
    writeln!(socket.get_mut(), "{request}").unwrap();
    for line in socket.lines() {
        let response: Value = serde_json::from_str(&line.unwrap()).unwrap();
        if response["id"] == 1 {
            return response;
        }
    }
    panic!("no reply to {method}")
}

fn call(socket: &mut BufReader<UnixStream>, method: &str, params: Value) -> Value {
    let response = send(socket, method, params);
    assert!(response.get("error").is_none(), "{method}: {response}");
    response["result"].clone()
}

const AGY: &str = r#"#!/bin/sh
[ "$1" = acp ] || exit 1
say() { printf '%s\n' "$1"; }
update() { say '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"conv","update":'"$1"'}}'; }
pwd > "$HOME/cwd"
while read -r line; do
  printf '%s\n' "$line" >> "$HOME/frames"
  id=$(printf '%s' "$line" | sed -E 's/.*"id":([0-9]+).*/\1/')
  case "$line" in
    *'"initialize"'*) say '{"jsonrpc":"2.0","id":'$id',"result":{"protocolVersion":1}}';;
    *'"session/new"'*) say '{"jsonrpc":"2.0","id":'$id',"result":{"sessionId":"conv"}}';;
    *'"session/prompt"'*)
      case "$line" in
        *break*'"}]'*) [ -e "$HOME/broken" ] || { touch "$HOME/broken"; exit 1; };;
        *change*)
          update '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Working on it."}}'
          tool='"toolCallId":"c1","kind":"edit","title":"File a.txt","locations":[{"path":"a.txt"}],"rawInput":{"Path":"a.txt","Target":"x","Replacement":"y"},"content":[{"type":"diff","path":"a.txt","oldText":"x\n","newText":"y\n"}]'
          update '{"sessionUpdate":"tool_call","status":"in_progress",'"$tool"'}'
          say '{"jsonrpc":"2.0","id":"p1","method":"session/request_permission","params":{"sessionId":"conv","toolCall":{'"$tool"'},"options":[{"optionId":"allow","kind":"allow_once"},{"optionId":"deny","kind":"reject_once"}]}}'
          read -r answer
          printf '%s\n' "$answer" >> "$HOME/answers"
          update '{"sessionUpdate":"tool_call_update","status":"completed",'"$tool"'}'
          update '{"sessionUpdate":"tool_call_update","status":"completed",'"$tool"'}'
          ;;
      esac
      update '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"All done."}}'
      say '{"jsonrpc":"2.0","id":'$id',"result":{"stopReason":"end_turn","usage":{"inputTokens":5,"outputTokens":2,"cachedReadTokens":3}}}';;
    *'"id":'*) say '{"jsonrpc":"2.0","id":'$id',"result":{}}';;
  esac
done
"#;

#[test]
fn antigravity_works_as_its_own_agent_with_our_approvals() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let home = dir.path();
    let bin = home.join(".local/bin");
    let work = home.join("work");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(&work).unwrap();
    fs::write(bin.join("agy"), AGY).unwrap();
    fs::set_permissions(bin.join("agy"), fs::Permissions::from_mode(0o700)).unwrap();
    let root = home.join("local");
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_d1vd"))
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("D1V_AGENT_IDLE_SECS", "0")
        .env("D1V_LOCAL_HOME", &root)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let result = std::panic::catch_unwind(|| {
        let start = Instant::now();
        let path = d1v_core::Paths::new(&root).socket();
        let stream = loop {
            if let Ok(stream) = UnixStream::connect(&path) {
                break stream;
            }
            assert!(start.elapsed() < Duration::from_secs(15));
            sleep(Duration::from_millis(20));
        };
        let timeout = Some(Duration::from_secs(10));
        stream.set_read_timeout(timeout).unwrap();
        let mut socket = BufReader::new(stream);
        let hello = json!({"protocol":1,"client":"test","client_version":"0"});
        call(&mut socket, "hello", hello);
        let create = json!({"cwd":work,"title":"T","provider":"agent:antigravity","model":"gemini-x","preset":"ask"});
        let id = call(&mut socket, "sessions.create", create)["id"].clone();
        // Approvals are only asked while a client watches the session. Its own connection, so
        // the events do not mix with replies.
        let mut watcher = BufReader::new(UnixStream::connect(&path).unwrap());
        call(
            &mut watcher,
            "hello",
            json!({"protocol":1,"client":"test","client_version":"0"}),
        );
        call(&mut watcher, "events.subscribe", json!({"session_id":id}));
        let get = json!({"session_id":id,"limit":500});
        // Reads the session until `ready` finds what it waits for.
        let wait = |socket: &mut BufReader<UnixStream>, ready: &dyn Fn(&Value) -> bool| loop {
            let session = call(socket, "events.list", get.clone());
            if ready(&session) {
                return session;
            }
            assert!(start.elapsed() < Duration::from_secs(25), "{session}");
            sleep(Duration::from_millis(30));
        };
        let of = |session: &Value, kind: &str| -> Vec<Value> {
            let events = session["events"].as_array().unwrap();
            events
                .iter()
                .filter(|event| event["type"] == kind)
                .cloned()
                .collect()
        };

        let text = json!({"session_id":id,"text":"please change it"});
        call(&mut socket, "sessions.send", text);
        let waiting = wait(&mut socket, &|s| !of(s, "approval_requested").is_empty());
        let approval = &of(&waiting, "approval_requested")[0]["approval"];
        assert_eq!(approval["subject"], "a.txt");
        assert!(approval["diff"].as_str().unwrap().contains("-x\n+y"));
        assert!(
            !home.join("answers").exists(),
            "nothing runs before the answer"
        );
        let answer = json!({"session_id":id,"approval_id":approval["id"],"decision":"allow_once"});
        call(&mut socket, "approvals.respond", answer);
        let done = wait(&mut socket, &|s| of(s, "turn_finished").len() == 1);
        assert_eq!(of(&done, "turn_finished")[0]["outcome"], "completed");
        assert_eq!(of(&done, "turn_finished")[0]["usage"]["input_tokens"], 8);
        assert_eq!(of(&done, "tool_call").len(), 1);
        assert_eq!(of(&done, "tool_call")[0]["name"], "edit");
        assert_eq!(of(&done, "tool_result").len(), 1);
        assert_eq!(of(&done, "tool_result")[0]["status"], "ok");
        let said: Vec<Value> = of(&done, "assistant_text")
            .iter()
            .map(|e| e["text"].clone())
            .collect();
        assert_eq!(said, ["Working on it.", "All done."]);
        assert!(
            fs::read_to_string(home.join("answers"))
                .unwrap()
                .contains(r#""optionId":"allow""#)
        );
        let cwd = fs::read_to_string(home.join("cwd")).unwrap();
        assert_eq!(
            fs::canonicalize(cwd.trim()).unwrap(),
            fs::canonicalize(&work).unwrap()
        );

        // The next message continues the same conversation and carries only itself.
        call(
            &mut socket,
            "sessions.send",
            json!({"session_id":id,"text":"and now?"}),
        );
        wait(&mut socket, &|s| of(s, "turn_finished").len() == 2);
        let frames = fs::read_to_string(home.join("frames")).unwrap();
        assert_eq!(frames.matches("session/new").count(), 1);
        assert_eq!(frames.matches("session/resume").count(), 1);
        let last = frames
            .lines()
            .rfind(|l| l.contains("session/prompt"))
            .unwrap();
        assert!(
            last.contains("and now?") && !last.contains("please change it"),
            "{last}"
        );
        // Neither D1V's prompt nor its tools reach Antigravity.
        assert!(!frames.contains("d1v_tool") && !frames.contains("run_in_background"));

        // A refused request is not asked again with the next message.
        let text = json!({"session_id":id,"text":"change it once more"});
        call(&mut socket, "sessions.send", text);
        let waiting = wait(&mut socket, &|s| of(s, "approval_requested").len() == 2);
        let approval = &of(&waiting, "approval_requested")[1]["approval"];
        let answer = json!({"session_id":id,"approval_id":approval["id"],"decision":"reject"});
        call(&mut socket, "approvals.respond", answer);
        let stopped = wait(&mut socket, &|s| of(s, "turn_finished").len() == 3);
        assert_eq!(of(&stopped, "turn_finished")[2]["outcome"], "interrupted");
        assert_eq!(of(&stopped, "tool_result")[1]["status"], "denied");
        call(
            &mut socket,
            "sessions.send",
            json!({"session_id":id,"text":"never mind"}),
        );
        wait(&mut socket, &|s| of(s, "turn_finished").len() == 4);
        let frames = fs::read_to_string(home.join("frames")).unwrap();
        let last = frames
            .lines()
            .rfind(|l| l.contains("session/prompt"))
            .unwrap();
        assert!(
            last.contains("never mind") && !last.contains("once more"),
            "{last}"
        );

        // A request that failed is not taken up by an unrelated next message.
        let text = json!({"session_id":id,"text":"break the build"});
        call(&mut socket, "sessions.send", text);
        let broken = wait(&mut socket, &|s| of(s, "turn_finished").len() == 5);
        assert_eq!(of(&broken, "turn_finished")[4]["outcome"], "failed");
        call(
            &mut socket,
            "sessions.send",
            json!({"session_id":id,"text":"hi"}),
        );
        wait(&mut socket, &|s| of(s, "turn_finished").len() == 6);
        let frames = fs::read_to_string(home.join("frames")).unwrap();
        let last = frames
            .lines()
            .rfind(|l| l.contains("session/prompt"))
            .unwrap();
        assert!(
            last.contains("failed before any reply") && last.contains("hi\""),
            "{last}"
        );

        // It keeps its own context, so there is nothing for D1V to compact.
        let refused = send(&mut socket, "sessions.compact", json!({"session_id":id}));
        assert!(refused.get("error").is_some(), "{refused}");
    });
    let _ = daemon.kill();
    let _ = daemon.wait();
    result.unwrap();
}

/// Reports a write as DeepSeek Harness does: every tool is `other`, a request for permission
/// only names the call, and the model is an option of the session.
const DSH: &str = r#"#!/bin/sh
[ "$1 $2" = "--profile acp" ] || exit 1
say() { printf '%s\n' "$1"; }
update() { say '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"conv","update":'"$1"'}}'; }
echo "$DSH_PERMISSION_MODE" >> "$HOME/modes"
[ -z "$4" ] || cat "$4" > "$HOME/patch"
account='{"group":"deepseek-account","name":"DeepSeek Account","options":[{"value":"[\"deepseek-account\",\"flash\"]","name":"Flash"}]}'
official='{"group":"deepseek-official","name":"DeepSeek API","options":[{"value":"[\"deepseek-official\",\"v4\"]","name":"v4"}]}'
state() { printf '"configOptions":[{"id":"model","currentValue":"%s","options":[%s]}]' "$1" "$2"; }
while read -r line; do
  printf '%s\n' "$line" >> "$HOME/frames"
  id=$(printf '%s' "$line" | sed -E 's/.*"id":([0-9]+).*/\1/')
  case "$line" in
    *'"initialize"'*) say '{"jsonrpc":"2.0","id":'$id',"result":{"protocolVersion":1,"agentCapabilities":{"promptCapabilities":{"image":false}}}}';;
    *'"session/new"'*) say '{"jsonrpc":"2.0","id":'$id',"result":{"sessionId":"conv",'"$(state '[\"deepseek-official\",\"v4\"]' "$official,$account")"'}}';;
    *'"session/set_config_option"'*) say '{"jsonrpc":"2.0","id":'$id',"result":{'"$(state '[\"deepseek-account\",\"flash\"]' "$account")"'}}';;
    *'"session/set_m'*) say '{"jsonrpc":"2.0","id":'$id',"error":{"code":-32601,"message":"Method not found"}}';;
    *'"session/prompt"'*)
      case "$line" in
        *broke*) say '{"jsonrpc":"2.0","id":'$id',"error":{"code":-32603,"message":"Internal error: turn failed: Insufficient Balance (request_id: r1)"}}'; continue;;
      esac
      update '{"sessionUpdate":"tool_call","toolCallId":"t1","title":"write","kind":"other","status":"in_progress","rawInput":{"file_path":"a.txt","content":"hi\n","sandbox_permissions":"workspace-write","justification":"It was asked for."}}'
      say '{"jsonrpc":"2.0","id":0,"method":"session/request_permission","params":{"sessionId":"conv","toolCall":{"toolCallId":"t1"},"options":[{"optionId":"allow-once","kind":"allow_once"},{"optionId":"reject-once","kind":"reject_once"}]}}'
      read -r answer
      printf '%s\n' "$answer" >> "$HOME/answers"
      update '{"sessionUpdate":"tool_call_update","toolCallId":"t1","status":"completed","content":[{"type":"content","content":{"type":"text","text":"Created file"}}]}'
      update '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Written."}}'
      say '{"jsonrpc":"2.0","id":'$id',"result":{"stopReason":"end_turn"}}';;
    *'"id":'*) say '{"jsonrpc":"2.0","id":'$id',"result":{}}';;
  esac
done
"#;

/// Asks as MiniMax Code does: a request for permission has an id of its own, and a question
/// with several answers is a request for permission too. It decides by itself until told to
/// ask, which it does not accept with `$HOME/stubborn`.
const MCODE: &str = r#"#!/bin/sh
[ "$1" = acp ] || exit 1
say() { printf '%s\n' "$1"; }
update() { say '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"conv","update":'"$1"'}}'; }
while read -r line; do
  printf '%s\n' "$line" >> "$HOME/frames"
  id=$(printf '%s' "$line" | sed -E 's/.*"id":([0-9]+).*/\1/')
  mode=auto
  case "$line" in
    *'"initialize"'*) say '{"jsonrpc":"2.0","id":'$id',"result":{"protocolVersion":1}}';;
    *'"session/new"'*)
      if [ -e "$HOME/out" ]; then say '{"jsonrpc":"2.0","id":'$id',"error":{"code":-32000,"message":"Authentication required"}}'
      else say '{"jsonrpc":"2.0","id":'$id',"result":{"sessionId":"conv","models":{"currentModelId":"minimax/m3","availableModels":[{"modelId":"minimax/m3","name":"MiniMax M3"}]},"configOptions":[{"id":"permissionMode","currentValue":"'$mode'"}]}}'; fi;;
    *'"session/set_config_option"'*)
      [ -e "$HOME/stubborn" ] || mode=$(printf '%s' "$line" | sed -E 's/.*"value":"([A-Za-z]+)".*/\1/')
      say '{"jsonrpc":"2.0","id":'$id',"result":{"configOptions":[{"id":"permissionMode","currentValue":"'$mode'"}]}}';;
    *'"session/prompt"'*)
      say '{"jsonrpc":"2.0","id":"q","method":"session/request_permission","params":{"sessionId":"conv","toolCall":{"toolCallId":"q1","title":"Which one?"},"options":[{"optionId":"one","kind":"allow_once"},{"optionId":"two","kind":"allow_once"},{"optionId":"none","kind":"reject_once"}]}}'
      read -r answer; printf '%s\n' "$answer" >> "$HOME/answers"
      update '{"sessionUpdate":"tool_call","toolCallId":"c1","title":"bash","name":"bash","kind":"execute","status":"in_progress","rawInput":{"command":"ls"}}'
      say '{"jsonrpc":"2.0","id":"p","method":"session/request_permission","params":{"sessionId":"conv","toolCall":{"toolCallId":"r1","title":"Lists files","name":"bash","kind":"execute","rawInput":{"command":"ls"}},"options":[{"optionId":"allow-once","kind":"allow_once"},{"optionId":"deny","kind":"reject_once"}]}}'
      read -r answer; printf '%s\n' "$answer" >> "$HOME/answers"
      update '{"sessionUpdate":"tool_call_update","toolCallId":"c1","status":"completed","rawOutput":"a.txt"}'
      update '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Done."}}'
      say '{"jsonrpc":"2.0","id":'$id',"result":{"stopReason":"end_turn"}}';;
    *'"id":'*) say '{"jsonrpc":"2.0","id":'$id',"result":{}}';;
  esac
done
"#;

/// Speaks ZCode's own protocol: the turn's end is an event, and every option of a request for
/// permission brings the answer to give. `$HOME/plan` asks for the sign-in of an account.
#[cfg(target_os = "macos")]
const ZCODE: &str = r#"#!/bin/sh
case "$*" in *"/Resources/glm/zcode.cjs app-server --stdio") ;; *) exit 1;; esac
[ "${0##*/}" = node ] && [ -n "$ZCODE_BUILTIN_PROVIDER_CONFIG_FILE" ] || exit 1
say() { printf '%s\n' "$1"; }
event() { say '{"method":"session/event","params":{"sessionId":"conv","type":"'"$1"'","payload":'"$2"'}}'; }
model='{"ref":{"providerId":"mine","modelId":"glm"},"label":"GLM","providerLabel":"Mine","reasoning":{"levels":[{"value":"low"}],"defaultLevel":"low"}}'
[ -e "$HOME/empty" ] && model=
while read -r line; do
  printf '%s\n' "$line" >> "$HOME/frames"
  id=$(printf '%s' "$line" | sed -E 's/.*"id":([0-9]+).*/\1/')
  case "$line" in
    *'"session/create"'*|*'"session/resume"'*)
      say '{"id":"s1","method":"session/requestRuntimePreferences","params":{"sessionId":"conv"}}'
      read -r answer; printf '%s\n' "$answer" >> "$HOME/frames"
      say '{"id":'$id',"result":{"session":{"sessionId":"conv"},"settings":{"model":{"available":['"$model"']}}}}';;
    *'"session/send"'*)
      say '{"id":'$id',"result":{"accepted":true}}'
      if [ -e "$HOME/plan" ]; then
        say '{"id":"h1","method":"interaction/requestProviderRuntimeHeaders","params":{"sessionId":"conv"}}'
        read -r answer
        event turn.failed '{"error":{"message":"no headers"}}'; continue
      fi
      event model.streaming '{"kind":"text_delta","delta":"Writing."}'
      event model.streaming '{"kind":"tool_call","toolCallId":"t1","toolName":"Write","input":{"file_path":"a.txt","content":"hi\n"}}'
      say '{"id":"p1","method":"interaction/requestPermission","params":{"sessionId":"conv","toolCallId":"t1","toolName":"Write","input":{"file_path":"a.txt","content":"hi\n"},"options":[{"optionId":"allow_once","kind":"allow_once","response":{"decision":"allow","reason":"once"}},{"optionId":"allow_project","kind":"allow_always","response":{"decision":"allow","reason":"always"}},{"optionId":"deny","kind":"deny","response":{"decision":"deny","reason":"no"}}]}}'
      read -r answer; printf '%s\n' "$answer" >> "$HOME/answers"
      event tool.updated '{"kind":"started","toolCallId":"t1","toolName":"Write"}'
      event tool.updated '{"kind":"result","toolCallId":"t1","result":{"success":true,"content":"Created"}}'
      event model.streaming '{"kind":"text_delta","delta":"Done."}'
      event turn.completed '{"resultType":"success","usage":{"inputTokens":50,"outputTokens":25,"cacheReadTokens":10}}';;
    *'"id":'*) say '{"id":'$id',"result":{}}';;
  esac
done
"#;

/// A daemon with one fake agent, a connection for calls and the path of its socket.
struct Fixture {
    home: tempfile::TempDir,
    daemon: std::process::Child,
    path: std::path::PathBuf,
    socket: BufReader<UnixStream>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

impl Fixture {
    fn new(name: &str, script: &str) -> Self {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let bin = home.path().join(match name {
            "ZCode" => "Applications/ZCode.app/Contents/MacOS",
            _ => ".local/bin",
        });
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(home.path().join("work")).unwrap();
        fs::write(bin.join(name), script).unwrap();
        fs::set_permissions(bin.join(name), fs::Permissions::from_mode(0o700)).unwrap();
        // The lists ask every agent there is. The ones installed on this computer take a dozen
        // seconds to settle in a new home, longer than a reply may take.
        let own = home.path().join(".local/bin");
        fs::create_dir_all(&own).unwrap();
        for other in ["claude", "codex", "copilot", "opencode", "codebuddy"] {
            fs::write(own.join(other), "#!/bin/sh\nexit 1\n").unwrap();
            fs::set_permissions(own.join(other), fs::Permissions::from_mode(0o700)).unwrap();
        }
        if name == "ZCode" {
            let resources = bin.parent().unwrap().join("Resources/glm");
            let runtime = resources.join("node-runtime/bin");
            fs::create_dir_all(&runtime).unwrap();
            fs::write(resources.join("zcode.cjs"), "").unwrap();
            fs::write(runtime.join("node"), script).unwrap();
            fs::set_permissions(runtime.join("node"), fs::Permissions::from_mode(0o700)).unwrap();
            fs::write(bin.join(name), "#!/bin/sh\nexit 1\n").unwrap();
            let config = home.path().join(".zcode/v2");
            fs::create_dir_all(&config).unwrap();
            fs::write(config.join("provider_config.json"), "{}").unwrap();
        }
        let root = home.path().join("local");
        let daemon = Command::new(env!("CARGO_BIN_EXE_d1vd"))
            .env_clear()
            .env("HOME", home.path())
            .env("PATH", "/usr/bin:/bin")
            .env("D1V_AGENT_IDLE_SECS", "0")
            .env("D1V_LOCAL_HOME", &root)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let path = d1v_core::Paths::new(&root).socket();
        let start = Instant::now();
        while UnixStream::connect(&path).is_err() {
            assert!(start.elapsed() < Duration::from_secs(15));
            sleep(Duration::from_millis(20));
        }
        let socket = Self::connect(&path);
        Self {
            home,
            daemon,
            path,
            socket,
        }
    }

    fn connect(path: &std::path::Path) -> BufReader<UnixStream> {
        let stream = UnixStream::connect(path).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        let mut socket = BufReader::new(stream);
        let hello = json!({"protocol":1,"client":"test","client_version":"0"});
        call(&mut socket, "hello", hello);
        socket
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        call(&mut self.socket, method, params)
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.home.path().join(name)).unwrap_or_default()
    }

    fn touch(&self, name: &str) {
        fs::write(self.home.path().join(name), "").unwrap();
    }

    fn session(&mut self, agent: &str, model: &str, preset: &str) -> Value {
        let cwd = self.home.path().join("work");
        let create = json!({"cwd":cwd,"title":"T","provider":format!("agent:{agent}"),"model":model,"preset":preset});
        self.call("sessions.create", create)["id"].clone()
    }

    /// The session's events of a kind, once there are this many.
    fn wait(&mut self, id: &Value, kind: &str, count: usize) -> Vec<Value> {
        let start = Instant::now();
        loop {
            let session = self.call("events.list", json!({"session_id":id,"limit":500}));
            let events = session["events"].as_array().unwrap();
            let found: Vec<Value> = events
                .iter()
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

    fn events(&mut self, id: &Value) -> String {
        self.call("events.list", json!({"session_id":id,"limit":500}))
            .to_string()
    }

    fn agent(&mut self, id: &str) -> (Value, Value) {
        let list = self.call("models.list", json!({"include_agents":true}));
        let usage = self.call("usage.list", json!({}));
        let find = |list: &Value, id: &str| {
            let mut all = list["providers"].as_array().unwrap().iter();
            all.find(|row| row["id"] == id).cloned().unwrap_or_default()
        };
        (find(&list, &format!("agent:{id}")), find(&usage, id))
    }
}

#[test]
fn deepseek_harness_asks_through_us() {
    let mut test = Fixture::new("dsh", DSH);
    let (models, usage) = test.agent("dsh");
    // The route without a key, which is only listed while selected, is not offered.
    let ids: Vec<&Value> = models["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| &model["id"])
        .collect();
    assert_eq!(ids, ["deepseek-account/flash"]);
    assert_eq!(usage["status"], "no_credentials");
    // Looking at the models leaves no conversation among the user's.
    assert!(test.read("patch").contains("session-persistence-jsonl"));

    let id = test.session("dsh", "deepseek-account/flash", "ask");
    let mut watcher = Fixture::connect(&test.path);
    call(&mut watcher, "events.subscribe", json!({"session_id":id}));
    test.call("sessions.send", json!({"session_id":id,"text":"write it"}));
    let approval = test.wait(&id, "approval_requested", 1)[0]["approval"].clone();
    assert_eq!(approval["tool"], "write");
    assert_eq!(approval["subject"], "a.txt");
    assert!(approval["diff"].as_str().unwrap().contains("+hi"));
    let summary = approval["summary"].as_str().unwrap();
    assert!(summary.contains("It was asked for."), "{summary}");
    let answer = json!({"session_id":id,"approval_id":approval["id"],"decision":"allow_once"});
    test.call("approvals.respond", answer);
    assert_eq!(
        test.wait(&id, "turn_finished", 1)[0]["outcome"],
        "completed"
    );
    assert_eq!(test.wait(&id, "tool_call", 1).len(), 1);
    assert_eq!(test.wait(&id, "tool_result", 1)[0]["status"], "ok");
    assert!(test.read("answers").contains("allow-once"));
    assert!(test.read("modes").ends_with("read-only\n"));
    assert!(
        test.read("frames")
            .contains(r#""value":"[\"deepseek-account\",\"flash\"]""#)
    );

    // Why it failed is said in our words.
    test.call("sessions.send", json!({"session_id":id,"text":"broke"}));
    test.wait(&id, "turn_finished", 2);
    let failed = test.events(&id);
    assert!(
        failed.contains("balance") && !failed.contains("request_id"),
        "{failed}"
    );

    let full = test.session("dsh", "deepseek-account/flash", "full_access");
    test.call(
        "sessions.send",
        json!({"session_id":full,"text":"write it"}),
    );
    test.wait(&full, "turn_finished", 1);
    assert!(test.read("modes").ends_with("danger-full-access\n"));
}

#[test]
fn minimax_code_runs_only_with_full_access() {
    let mut test = Fixture::new("mcode", MCODE);
    let (models, usage) = test.agent("mcode");
    assert_eq!(models["models"][1]["id"], "minimax/m3");
    assert_eq!(usage["status"], "signed_in");

    let id = test.session("mcode", "minimax/m3", "full_access");
    test.call("sessions.send", json!({"session_id":id,"text":"go"}));
    assert_eq!(
        test.wait(&id, "turn_finished", 1)[0]["outcome"],
        "completed"
    );
    // The request and the call it was about are one step.
    assert_eq!(test.wait(&id, "tool_call", 1).len(), 1);
    assert_eq!(test.wait(&id, "tool_result", 1)[0]["output"], "a.txt");
    // A question is not answered for the user.
    let answers = test.read("answers");
    assert!(
        answers.lines().next().unwrap().contains("none"),
        "{answers}"
    );
    assert!(test.read("frames").contains(r#""modelId":"minimax/m3""#));
    let frames = test.read("frames");
    let told = frames.find(r#""value":"bypassPermissions""#).unwrap();
    assert!(told < frames.find("session/prompt").unwrap());

    // It did not take the setting: nothing runs under it.
    test.touch("stubborn");
    let id = test.session("mcode", "default", "full_access");
    test.call("sessions.send", json!({"session_id":id,"text":"go"}));
    test.wait(&id, "turn_finished", 1);
    let refused = test.events(&id);
    assert!(refused.contains("nothing was run"), "{refused}");
    assert_eq!(test.read("frames").matches("session/prompt").count(), 1);

    // It deletes without asking whatever it is told, and D1V does not say otherwise.
    for preset in ["ask", "accept_edits", "read_only"] {
        let id = test.session("mcode", "default", preset);
        test.call("sessions.send", json!({"session_id":id,"text":"go"}));
        test.wait(&id, "turn_finished", 1);
        let refused = test.events(&id);
        assert!(
            refused.contains("only be used with full access"),
            "{refused}"
        );
    }
    assert_eq!(test.read("frames").matches("session/prompt").count(), 1);
}

#[test]
fn an_agent_without_a_sign_in_says_so() {
    let mut test = Fixture::new("mcode", MCODE);
    test.touch("out");
    assert_eq!(test.agent("mcode").1["status"], "no_credentials");
}

#[cfg(target_os = "macos")]
#[test]
fn zcode_asks_through_us() {
    let mut test = Fixture::new("ZCode", ZCODE);
    let (models, usage) = test.agent("zcode");
    assert_eq!(models["models"][0]["id"], "mine/glm");
    assert_eq!(models["models"].as_array().unwrap().len(), 1);
    assert_eq!(usage["status"], "signed_in");

    let id = test.session("zcode", "mine/glm", "ask");
    let mut watcher = Fixture::connect(&test.path);
    call(&mut watcher, "events.subscribe", json!({"session_id":id}));
    test.call("sessions.send", json!({"session_id":id,"text":"write it"}));
    let approval = test.wait(&id, "approval_requested", 1)[0]["approval"].clone();
    assert_eq!(approval["tool"], "write");
    assert_eq!(approval["subject"], "a.txt");
    assert!(approval["diff"].as_str().unwrap().contains("+hi"));
    let answer = json!({"session_id":id,"approval_id":approval["id"],"decision":"allow_once"});
    test.call("approvals.respond", answer);
    let ended = test.wait(&id, "turn_finished", 1)[0].clone();
    assert_eq!(ended["outcome"], "completed");
    assert_eq!(ended["usage"]["input_tokens"], 50);
    assert_eq!(ended["usage"]["cached_tokens"], 10);
    assert_eq!(test.wait(&id, "tool_call", 1).len(), 1);
    assert_eq!(test.wait(&id, "tool_result", 1)[0]["status"], "ok");
    // Once, not for the project: that would change the user's own ZCode.
    assert!(test.read("answers").contains(r#""reason":"once""#));
    let frames = test.read("frames");
    assert!(frames.contains(r#""reasoningLevel":"low""#), "{frames}");
    assert!(frames.contains(r#""mode":"build""#));
    assert!(!frames.contains("jsonrpc"));

    // A plan of an account needs ZCode's credentials, which are not read.
    test.touch("plan");
    test.call("sessions.send", json!({"session_id":id,"text":"again"}));
    test.wait(&id, "turn_finished", 2);
    assert!(test.read("frames").contains("session/resume"));
    let events = test.events(&id);
    assert!(
        events.contains("account plans only work in ZCode"),
        "{events}"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn zcode_without_a_key_needs_one() {
    let mut test = Fixture::new("ZCode", ZCODE);
    test.touch("empty");
    assert_eq!(test.agent("zcode").1["status"], "no_credentials");
}

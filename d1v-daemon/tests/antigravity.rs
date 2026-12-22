//! A real daemon and a fake `agy acp`. No Google account or network required.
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

//! A real daemon and fake CLIs. No vendor account or network required.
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

fn call(socket: &mut BufReader<UnixStream>, method: &str, params: Value) -> Value {
    let request = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
    writeln!(socket.get_mut(), "{request}").unwrap();
    for line in socket.lines() {
        let response: Value = serde_json::from_str(&line.unwrap()).unwrap();
        if response["id"] == 1 {
            assert!(response.get("error").is_none(), "{response}");
            return response["result"].clone();
        }
    }
    panic!("no reply to {method}")
}

/// Answers one message as Claude Code does.
const CLAUDE: &str = r#"#!/bin/sh
while read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      echo '{"type":"control_response","response":{"subtype":"success","request_id":"d1v-initialize","response":{}}}';;
    *'"type":"user"'*)
      printf '%s\n' "$line" >> "$HOME/claude-input"
      echo '{"type":"assistant","message":{"content":[{"type":"text","text":"answer-of-claude"}]}}'
      echo '{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn"}';;
  esac
done
"#;

/// Answers one message over the Agent Client Protocol.
const CODEBUDDY: &str = r#"#!/bin/sh
while read -r line; do
  id=$(printf '%s' "$line" | sed -E 's/.*"id":([0-9]+).*/\1/')
  result='{}'
  case "$line" in
    *'"session/new"'*) result='{"sessionId":"conv"}';;
    *'"session/prompt"'*)
      printf '%s\n' "$line" >> "$HOME/codebuddy-input"
      echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"conv","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"answer-of-codebuddy"}}}}'
      result='{"stopReason":"end_turn"}';;
  esac
  echo '{"jsonrpc":"2.0","id":'"$id"',"result":'"$result"'}'
done
"#;

#[test]
fn another_agent_goes_on_with_the_conversation() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let home = dir.path();
    let bin = home.join(".local/bin");
    fs::create_dir_all(&bin).unwrap();
    for (name, script) in [("claude", CLAUDE), ("codebuddy", CODEBUDDY)] {
        let path = bin.join(name);
        fs::write(&path, script).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let root = home.join("local");
    let mut proc = Command::new(env!("CARGO_BIN_EXE_d1vd"))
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
            if let Ok(s) = UnixStream::connect(&path) {
                break s;
            }
            assert!(start.elapsed() < Duration::from_secs(15));
            sleep(Duration::from_millis(20));
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut socket = BufReader::new(stream);
        call(
            &mut socket,
            "hello",
            json!({"protocol":1,"client":"test","client_version":"0"}),
        );
        let s = call(
            &mut socket,
            "sessions.create",
            json!({"cwd":home,"title":"Routing","provider":"agent:claude","model":"sonnet"}),
        );
        let id = &s["id"];
        for (provider, text) in [
            ("agent:claude", "first"),
            ("agent:codebuddy", "second"),
            ("agent:claude", "third"),
        ] {
            let choice = json!({"session_id":id,"provider":provider,"model":"default"});
            call(&mut socket, "sessions.update", choice);
            call(
                &mut socket,
                "sessions.send",
                json!({"session_id":id,"text":text,
                       "target":{"provider":provider,"model":"default"}}),
            );
        }
        let said = |agent: &str| {
            let text = fs::read_to_string(home.join(format!("{agent}-input")));
            let text = text.unwrap_or_default();
            text.lines().map(String::from).collect::<Vec<_>>()
        };
        loop {
            let session = call(&mut socket, "sessions.get", json!({"session_id":id}));
            if said("claude").len() == 2 && session["session"]["state"] == "idle" {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(20), "{session}");
            sleep(Duration::from_millis(30));
        }
        let (claude, codebuddy) = (said("claude"), said("codebuddy"));
        assert_eq!(codebuddy.len(), 1);
        for earlier in ["first", "answer-of-claude", "second"] {
            assert!(codebuddy[0].contains(earlier), "{codebuddy:?}");
        }
        // Its own conversation goes on: it only hears what it has missed.
        for missed in ["second", "answer-of-codebuddy", "third"] {
            assert!(claude[1].contains(missed), "{claude:?}");
        }
        assert!(!claude[1].contains("answer-of-claude"), "{claude:?}");
        let events = call(&mut socket, "events.list", json!({"session_id":id}));
        assert!(events.to_string().contains("answer-of-codebuddy"));
    });
    let _ = proc.kill();
    let _ = proc.wait();
    if let Err(e) = result {
        std::panic::resume_unwind(e)
    }
}

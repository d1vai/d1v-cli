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

#[test]
fn local_agents_keep_history_and_wait_for_acp_confirmation() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let home = dir.path();
    let bin = home.join(".local/bin");
    fs::create_dir_all(&bin).unwrap();
    let claude = r#"#!/bin/sh
case "$*" in *"--model sonnet"*) ;; *) exit 1;; esac
cat > "$HOME/first"
echo '{"type":"result","result":"previous-answer {\"d1v_done\":true}"}'
"#;
    let opencode = r#"#!/bin/sh
case "$1" in
  --version) echo v2.5.1; exit;;
  acp) ;;
  *) exit 1;;
esac
# Its own tools are off through the folder it is started in.
grep -q '"permission":{"\*":"deny"}' opencode.json || exit 2
read -r init
echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'
read -r new
echo '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"test"}}'
read -r selection
echo "$selection" >> "$HOME/selections"
echo '{"jsonrpc":"2.0","id":3,"result":{"configOptions":[{"id":"model","currentValue":"deepseek/chat"}]}}'
read -r prompt || exit 0
printf '%s\n' "$prompt" >> "$HOME/prompts"
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"test","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"second-answer {\"d1v_done\":true}"}}}}'
echo '{"jsonrpc":"2.0","id":4,"result":{"stopReason":"end_turn"}}'
"#;
    let codebuddy = r#"#!/bin/sh
case "$*" in *"--tools  --strict-mcp-config --setting-sources  --no-session-persistence"*) ;; *) exit 1;; esac
[ "$PWD" != "$HOME" ] || exit 4
cat > "$HOME/codebuddy-input"
echo '{"type":"result","result":"codebuddy-answer {\"d1v_done\":true}","is_error":false}'
"#;
    for (name, script) in [
        ("claude", claude),
        ("opencode", opencode),
        ("codebuddy", codebuddy),
    ] {
        let path = bin.join(name);
        fs::write(&path, script).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let root = home.join("local");
    let mut proc = Command::new(env!("CARGO_BIN_EXE_d1vd"))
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
        for (provider, model, text) in [
            ("agent:claude", "sonnet", "first"),
            ("agent:opencode", "deepseek/chat", "second"),
            ("agent:codebuddy", "default", "third"),
            ("agent:opencode", "other/chat", "never-send"),
        ] {
            call(
                &mut socket,
                "sessions.update",
                json!({"session_id":id,"provider":provider,"model":model}),
            );
            call(
                &mut socket,
                "sessions.send",
                json!({"session_id":id,"text":text,"target":{"provider":provider,"model":model}}),
            );
        }
        loop {
            let selections = fs::read_to_string(home.join("selections")).unwrap_or_default();
            if selections.contains("other/chat")
                && home.join("codebuddy-input").is_file()
                && call(&mut socket, "sessions.get", json!({"session_id":id}))["session"]["state"]
                    == "idle"
            {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(20), "{selections}");
            sleep(Duration::from_millis(30));
        }
        let prompts = fs::read_to_string(home.join("prompts")).unwrap();
        assert!(prompts.contains("previous-answer") && prompts.contains("second"));
        assert!(!prompts.contains("never-send"));
        assert_eq!(prompts.lines().count(), 1);
        let codebuddy = fs::read_to_string(home.join("codebuddy-input")).unwrap();
        assert!(codebuddy.contains("third") && codebuddy.contains("second-answer"));
        let events = call(&mut socket, "events.list", json!({"session_id":id}));
        assert!(events.to_string().contains("codebuddy-answer"));
        assert!(!events.to_string().contains("d1v_done"), "{events}");
    });
    let _ = proc.kill();
    let _ = proc.wait();
    if let Err(e) = result {
        std::panic::resume_unwind(e)
    }
}

//! A real daemon with a fake `agy` that does, for each prompt, what a script says.
#![allow(dead_code)]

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

/// Runs `$HOME/turn` for each prompt, with these at hand: `update JSON` reports a step,
/// `ask JSON` requests permission for a call and leaves the answer in `$answer`.
const AGY: &str = r#"#!/bin/sh
say() { printf '%s\n' "$1"; }
update() { say '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"conv","update":'"$1"'}}'; }
ask() {
  say '{"jsonrpc":"2.0","id":"p","method":"session/request_permission","params":{"sessionId":"conv","toolCall":'"$1"',"options":[{"optionId":"allow","kind":"allow_once"},{"optionId":"deny","kind":"reject_once"}]}}'
  read -r answer
}
while read -r line; do
  printf '%s\n' "$line" >> "$HOME/frames"
  id=$(printf '%s' "$line" | sed -E 's/.*"id":([0-9]+).*/\1/')
  case "$line" in
    *'"session/new"'*) say '{"jsonrpc":"2.0","id":'$id',"result":{"sessionId":"conv"}}';;
    *'"session/prompt"'*)
      . "$HOME/turn"
      update '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Done."}}'
      say '{"jsonrpc":"2.0","id":'$id',"result":{"stopReason":"end_turn"}}';;
    *'"id":'*) say '{"jsonrpc":"2.0","id":'$id',"result":{}}';;
  esac
done
"#;

pub struct Client(BufReader<UnixStream>);

impl Client {
    pub fn try_call(&mut self, method: &str, params: Value) -> Result<Value, Value> {
        let request = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
        writeln!(self.0.get_mut(), "{request}").unwrap();
        loop {
            let frame = self.next();
            if frame["id"] == 1 && frame.get("method").is_none() {
                return match frame.get("error") {
                    Some(error) => Err(error.clone()),
                    None => Ok(frame["result"].clone()),
                };
            }
        }
    }

    pub fn call(&mut self, method: &str, params: Value) -> Value {
        self.try_call(method, params)
            .unwrap_or_else(|error| panic!("{method}: {error}"))
    }

    pub fn next(&mut self) -> Value {
        let mut line = String::new();
        self.0.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    pub fn reply(&mut self, id: &Value, result: Value) {
        let frame = json!({"jsonrpc":"2.0","id":id,"result":result});
        writeln!(self.0.get_mut(), "{frame}").unwrap();
    }
}

pub struct World {
    _dir: tempfile::TempDir,
    pub home: PathBuf,
    pub work: PathBuf,
    daemon: Child,
    pub client: Client,
    /// Watches the session, so that it can be asked.
    watcher: Option<Client>,
    pub session: Value,
}

impl World {
    pub fn new() -> Self {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let home = dir.path().canonicalize().unwrap();
        let bin = home.join(".local/bin");
        let work = home.join("work");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&work).unwrap();
        fs::write(bin.join("agy"), AGY).unwrap();
        fs::set_permissions(bin.join("agy"), fs::Permissions::from_mode(0o700)).unwrap();
        let daemon = Command::new(env!("CARGO_BIN_EXE_d1vd"))
            .env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .env("D1V_AGENT_IDLE_SECS", "0")
            .env("D1V_LOCAL_HOME", home.join("local"))
            .stdout(Stdio::null())
            .stderr(fs::File::create(home.join("log")).unwrap())
            .spawn()
            .unwrap();
        let client = connect(&home);
        Self {
            _dir: dir,
            home,
            work,
            daemon,
            client,
            watcher: None,
            session: Value::Null,
        }
    }

    pub fn connect(&self) -> Client {
        connect(&self.home)
    }

    pub fn create(&mut self, preset: &str) {
        let params = json!({"cwd":self.work,"title":"T","provider":"agent:antigravity",
            "model":"default","preset":preset});
        self.session = self.client.call("sessions.create", params)["id"].clone();
        let mut watcher = self.connect();
        watcher.call("events.subscribe", json!({"session_id":self.session}));
        self.watcher = Some(watcher);
    }

    pub fn events(&mut self) -> Vec<Value> {
        let params = json!({"session_id":self.session,"limit":500});
        let list = self.client.call("events.list", params);
        list["events"].as_array().unwrap().clone()
    }

    pub fn of(&mut self, kind: &str) -> Vec<Value> {
        let mut events = self.events();
        events.retain(|event| event["type"] == kind);
        events
    }

    /// Waits until there are `count` events of a kind and returns them.
    pub fn wait(&mut self, kind: &str, count: usize) -> Vec<Value> {
        let start = Instant::now();
        loop {
            let found = self.of(kind);
            if found.len() >= count {
                return found;
            }
            if start.elapsed() > Duration::from_secs(20) {
                let log = fs::read_to_string(self.home.join("log")).unwrap();
                panic!("no {count} {kind}: {:#?}\n{log}", self.events());
            }
            sleep(Duration::from_millis(20));
        }
    }

    /// Sends a message that makes the agent run `script`; returns the last event before it.
    pub fn send(&mut self, script: &str) -> u64 {
        fs::write(self.home.join("turn"), script).unwrap();
        let before = self
            .events()
            .last()
            .map_or(0, |e| e["seq"].as_u64().unwrap());
        let params = json!({"session_id":self.session,"text":"go"});
        self.client.call("sessions.send", params);
        before
    }

    /// [`World::send`], then waits for the end of the turn.
    pub fn turn(&mut self, script: &str) -> u64 {
        let turns = self.of("turn_finished").len();
        let before = self.send(script);
        self.wait("turn_finished", turns + 1);
        before
    }

    pub fn answer(&mut self, approval: &Value, decision: &str) {
        let params = json!({"session_id":self.session,"approval_id":approval["approval"]["id"],
            "decision":decision});
        self.client.call("approvals.respond", params);
    }

    /// The `mcpServers` of the last conversation the agent was given.
    pub fn servers(&self) -> Vec<Value> {
        let frames = fs::read_to_string(self.home.join("frames")).unwrap();
        let line = frames
            .lines()
            .rfind(|line| line.contains("mcpServers"))
            .unwrap();
        let frame: Value = serde_json::from_str(line).unwrap();
        frame["params"]["mcpServers"].as_array().unwrap().clone()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

fn connect(home: &Path) -> Client {
    let path = d1v_core::Paths::new(home.join("local")).socket();
    let start = Instant::now();
    let stream = loop {
        if let Ok(stream) = UnixStream::connect(&path) {
            break stream;
        }
        assert!(start.elapsed() < Duration::from_secs(15));
        sleep(Duration::from_millis(20));
    };
    let timeout = Some(Duration::from_secs(20));
    stream.set_read_timeout(timeout).unwrap();
    let mut client = Client(BufReader::new(stream));
    let hello = json!({"protocol":1,"client":"test","client_version":"0"});
    client.call("hello", hello);
    client
}

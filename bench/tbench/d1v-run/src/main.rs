//! Sends one prompt to a running `d1vd` and waits for the turn to end.
//!
//!     d1v-run --socket <path> --cwd <dir> --provider <id> --model <id> --prompt-file <file>
//!
//! Every event of the session is printed to stdout as one JSON line, so the benchmark keeps
//! a full log. Exit status: 0 when the turn completed, 1 for any other outcome or an error.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct Client {
    writer: UnixStream,
    reader: BufReader<UnixStream>,
    next_id: u64,
    pending: Vec<Value>,
}

impl Client {
    fn connect(path: &str, wait: Duration) -> Result<Self, String> {
        let deadline = Instant::now() + wait;
        let stream = loop {
            match UnixStream::connect(path) {
                Ok(stream) => break stream,
                Err(error) if Instant::now() > deadline => {
                    return Err(format!("socket {path} did not open: {error}"));
                }
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        };
        let reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
        let mut client = Client { writer: stream, reader, next_id: 1, pending: Vec::new() };
        client.call("hello", json!({"protocol": 1, "client": "d1v-run", "client_version": "1"}))?;
        Ok(client)
    }

    fn read(&mut self) -> Result<Value, String> {
        let mut line = String::new();
        if self.reader.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
            return Err("daemon closed the connection".into());
        }
        serde_json::from_str(&line).map_err(|e| e.to_string())
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let frame = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(self.writer, "{frame}").map_err(|e| e.to_string())?;
        loop {
            let reply = self.read()?;
            if reply.get("method").is_some() {
                self.pending.push(reply);
                continue;
            }
            if reply.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = reply.get("error") {
                return Err(format!("{method}: {error}"));
            }
            return Ok(reply.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    fn next_note(&mut self) -> Result<Value, String> {
        if self.pending.is_empty() { self.read() } else { Ok(self.pending.remove(0)) }
    }
}

fn arg(args: &[String], name: &str) -> Result<String, String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1).cloned())
        .ok_or_else(|| format!("missing {name}"))
}

fn run() -> Result<bool, String> {
    let args: Vec<String> = std::env::args().collect();
    let socket = arg(&args, "--socket")?;
    let cwd = arg(&args, "--cwd")?;
    let provider = arg(&args, "--provider")?;
    let model = arg(&args, "--model")?;
    let prompt = std::fs::read_to_string(arg(&args, "--prompt-file")?).map_err(|e| e.to_string())?;

    let mut client = Client::connect(&socket, Duration::from_secs(60))?;
    let session = client.call("sessions.create", json!({
        "cwd": cwd, "provider": provider, "model": model, "preset": "full_access"}))?;
    let session_id = session.get("id").cloned().ok_or("sessions.create returned no id")?;
    client.call("events.subscribe", json!({"session_id": session_id}))?;
    client.call("sessions.send", json!({"session_id": session_id, "text": prompt}))?;

    let stdout = std::io::stdout();
    loop {
        let note = client.next_note()?;
        if note.get("method").and_then(Value::as_str) != Some("event") {
            continue;
        }
        let event = note.get("params").cloned().unwrap_or(Value::Null);
        if event.get("session_id").is_some_and(|id| *id != session_id) {
            continue;
        }
        let _ = writeln!(stdout.lock(), "{event}");
        if event.get("type").and_then(Value::as_str) == Some("turn_finished") {
            let outcome = event.get("outcome").and_then(Value::as_str).unwrap_or("completed");
            eprintln!("d1v-run: turn finished: {outcome}");
            return Ok(outcome == "completed");
        }
    }
}

fn main() {
    match run() {
        Ok(true) => {}
        Ok(false) => std::process::exit(1),
        Err(error) => {
            eprintln!("d1v-run: {error}");
            std::process::exit(1);
        }
    }
}

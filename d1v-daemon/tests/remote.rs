//! Cloud Computer through the whole daemon, with a relay and a phone made for the test.
//! Everything stays on the loopback interface and in temporary folders.

use std::{path::Path, sync::Arc, time::Duration};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use d1v_core::Paths;
use d1v_daemon::{Daemon, DaemonConfig};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use snow::{Builder, TransportState};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::{Mutex, mpsc},
};
use tokio_tungstenite::tungstenite::{Message, handshake::server};

const WAIT: Duration = Duration::from_secs(10);
const PATTERN: &str = "Noise_KK_25519_ChaChaPoly_SHA256";

fn b64(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

fn unb64(value: &Value) -> Vec<u8> {
    STANDARD.decode(value.as_str().unwrap()).unwrap()
}

fn sha(parts: &[&[u8]]) -> Vec<u8> {
    let mut hasher = Sha256::new();
    parts.iter().for_each(|part| hasher.update(part));
    hasher.finalize().to_vec()
}

fn id_of(public: &[u8]) -> String {
    sha(&[public])[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The relay: `POST /v1/hosts` and the computer's websocket.
struct Relay {
    url: String,
    /// The bodies of the registrations.
    registered: Arc<Mutex<Vec<Value>>>,
    to_host: Arc<Mutex<Option<mpsc::UnboundedSender<String>>>>,
    from_host: mpsc::UnboundedReceiver<Value>,
}

impl Relay {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let registered = Arc::new(Mutex::new(Vec::new()));
        let to_host = Arc::new(Mutex::new(None));
        let (frames, from_host) = mpsc::unbounded_channel();
        let (log, slot) = (registered.clone(), to_host.clone());
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (log, slot, frames) = (log.clone(), slot.clone(), frames.clone());
                tokio::spawn(async move {
                    let mut head = [0; 4];
                    while stream.peek(&mut head).await.unwrap_or(0) < 4 {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                    if &head == b"POST" {
                        register(stream, log).await;
                    } else if &head == b"GET " {
                        // Anything else (`DELETE` on signing out) is just dropped.
                        host(stream, slot, frames).await;
                    }
                });
            }
        });
        Self {
            url,
            registered,
            to_host,
            from_host,
        }
    }

    async fn send(&self, frame: Value) {
        let slot = self.to_host.lock().await;
        slot.as_ref().unwrap().send(frame.to_string()).unwrap();
    }

    async fn recv(&mut self) -> Value {
        tokio::time::timeout(WAIT, self.from_host.recv())
            .await
            .expect("nothing from the computer")
            .unwrap()
    }
}

async fn register(mut stream: TcpStream, log: Arc<Mutex<Vec<Value>>>) {
    let mut buffer = Vec::new();
    let (head, body) = loop {
        let mut chunk = [0; 4096];
        let n = stream.read(&mut chunk).await.unwrap();
        assert!(n > 0, "the request ended early");
        buffer.extend_from_slice(&chunk[..n]);
        if let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n")
            && let Ok(body) = serde_json::from_slice::<Value>(&buffer[end + 4..])
        {
            break (String::from_utf8_lossy(&buffer[..end]).into_owned(), body);
        }
    };
    assert!(head.starts_with("POST /v1/hosts "), "{head}");
    assert!(head.contains("Bearer user-token-secret"), "{head}");
    log.lock().await.push(body);
    let reply = json!({"host_token": "hst_42_host_secret", "account_id": "42"}).to_string();
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
         connection: close\r\n\r\n{reply}",
        reply.len()
    );
    stream.write_all(response.as_bytes()).await.unwrap();
    let _ = stream.shutdown().await;
}

#[allow(clippy::result_large_err)] // the callback's type is tungstenite's
async fn host(
    stream: TcpStream,
    slot: Arc<Mutex<Option<mpsc::UnboundedSender<String>>>>,
    frames: mpsc::UnboundedSender<Value>,
) {
    let check = |request: &server::Request, response: server::Response| {
        assert_eq!(request.uri().path(), "/v1/host");
        assert_eq!(
            request.headers()["authorization"],
            "Bearer hst_42_host_secret"
        );
        Ok(response)
    };
    let mut socket = tokio_tungstenite::accept_hdr_async(stream, check)
        .await
        .unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    *slot.lock().await = Some(tx);
    loop {
        tokio::select! {
            out = rx.recv() => {
                let Some(out) = out else { break };
                if socket.send(Message::Text(out)).await.is_err() {
                    break;
                }
            }
            message = socket.next() => match message {
                Some(Ok(Message::Text(text))) if text != "ping" => {
                    let _ = frames.send(serde_json::from_str(&text).unwrap());
                }
                Some(Ok(_)) => {}
                _ => break,
            }
        }
    }
}

/// This computer's own client, on the socket.
struct Local {
    write: d1v_daemon::ipc::WriteHalf,
    lines: tokio::io::Lines<BufReader<d1v_daemon::ipc::ReadHalf>>,
    notes: Vec<Value>,
}

impl Local {
    async fn connect(daemon: &Daemon) -> Self {
        let stream = d1v_daemon::ipc::connect(&daemon.paths.endpoint())
            .await
            .unwrap();
        let (read, write) = stream.split();
        let mut client = Self {
            write,
            lines: BufReader::new(read).lines(),
            notes: Vec::new(),
        };
        let hello = json!({"protocol": 1, "client": "app", "client_version": "0"});
        client.call("hello", hello).await.unwrap();
        client
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value, Value> {
        let line = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        self.write
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
        loop {
            let line = tokio::time::timeout(WAIT, self.lines.next_line())
                .await
                .expect("no answer");
            let frame: Value = serde_json::from_str(&line.unwrap().unwrap()).unwrap();
            if frame.get("method").is_some() {
                self.notes.push(frame);
            } else if frame["error"].is_object() {
                return Err(frame["error"].clone());
            } else {
                return Ok(frame["result"].clone());
            }
        }
    }

    async fn ok(&mut self, method: &str, params: Value) -> Value {
        self.call(method, params).await.unwrap()
    }

    /// The next notification `method` whose params `ready` accepts, read from the socket.
    async fn notice(&mut self, method: &str, ready: impl Fn(&Value) -> bool) -> Value {
        loop {
            let found = self
                .notes
                .iter()
                .find(|note| note["method"] == method && ready(&note["params"]))
                .cloned();
            if let Some(note) = found {
                return note;
            }
            let line = tokio::time::timeout(WAIT, self.lines.next_line())
                .await
                .expect("no notice")
                .unwrap()
                .unwrap();
            self.notes.push(serde_json::from_str(&line).unwrap());
        }
    }

    /// The `remote.changed` notifications so far.
    fn changes(&self) -> usize {
        self.notes
            .iter()
            .filter(|note| note["method"] == "remote.changed")
            .count()
    }

    /// `remote.status` once `ready` accepts it.
    async fn status(&mut self, ready: impl Fn(&Value) -> bool) -> Value {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let status = self.ok("remote.status", json!({})).await;
            if ready(&status) {
                return status;
            }
            assert!(tokio::time::Instant::now() < deadline, "{status:#}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

/// A phone's keys; one [`Link`] per connection to the computer.
struct Phone {
    private: Vec<u8>,
    public: Vec<u8>,
    id: String,
    host_key: Vec<u8>,
}

impl Phone {
    fn new() -> Self {
        let keys = Builder::new(PATTERN.parse().unwrap())
            .generate_keypair()
            .unwrap();
        Self {
            id: id_of(&keys.public),
            private: keys.private,
            public: keys.public,
            host_key: Vec::new(),
        }
    }

    async fn open(&self, relay: &Relay, conn: &str) {
        relay
            .send(json!({"t": "open", "c": conn, "device_id": self.id}))
            .await;
    }
}

async fn say(relay: &Relay, conn: &str, data: Value) {
    relay
        .send(json!({"t": "msg", "c": conn, "d": data.to_string()}))
        .await;
}

/// The next `d` the computer sends on `conn`.
async fn hear(relay: &mut Relay, conn: &str) -> Value {
    let frame = relay.recv().await;
    assert_eq!(
        (&frame["t"], &frame["c"]),
        (&json!("msg"), &json!(conn)),
        "{frame}"
    );
    serde_json::from_str(frame["d"].as_str().unwrap()).unwrap()
}

async fn closed(relay: &mut Relay, conn: &str) {
    loop {
        let frame = relay.recv().await;
        assert_eq!(frame["c"], conn, "{frame}");
        if frame["t"] == "close" {
            return;
        }
    }
}

async fn refused(relay: &mut Relay, conn: &str, code: &str) {
    assert_eq!(hear(relay, conn).await, json!({"k": "error", "code": code}));
    closed(relay, conn).await;
}

/// Pairs `phone`: sends the request and the reveal, has the user answer, and returns
/// the result the phone is told.
async fn pair(
    relay: &mut Relay,
    local: &mut Local,
    phone: &mut Phone,
    conn: &str,
    answer: Value,
) -> Value {
    phone.open(relay, conn).await;
    let device_nonce = [3u8; 32];
    let commit = sha(&[b"d1v-commit-v1", &phone.public, &device_nonce]);
    say(
        relay,
        conn,
        json!({"k": "pair_request", "v": 1, "device_id": phone.id, "name": "iPhone",
            "platform": "ios", "model": "iPhone 17", "commit": b64(&commit)}),
    )
    .await;
    let challenge = hear(relay, conn).await;
    assert_eq!(challenge["k"], "pair_challenge");
    phone.host_key = unb64(&challenge["host_key"]);
    let host_nonce = unb64(&challenge["host_nonce"]);
    say(
        relay,
        conn,
        json!({"k": "pair_reveal", "device_key": b64(&phone.public),
            "device_nonce": b64(&device_nonce)}),
    )
    .await;
    let status = local
        .status(|status| status["requests"].as_array().is_some_and(|r| r.len() == 1))
        .await;
    let request = &status["requests"][0];
    let digest = sha(&[
        b"d1v-code-v1",
        &phone.public,
        &phone.host_key,
        &device_nonce,
        &host_nonce,
    ]);
    let code = u32::from_be_bytes(digest[..4].try_into().unwrap()) % 1_000_000;
    assert_eq!(request["code"], format!("{code:06}"));
    assert_eq!(request["device_id"], phone.id.as_str());
    assert_eq!(status["host_id"], id_of(&phone.host_key).as_str());
    let mut params = answer;
    params["request_id"] = request["request_id"].clone();
    local.ok("remote.respond", params).await;
    hear(relay, conn).await
}

/// An encrypted session of a paired phone.
struct Link {
    conn: String,
    noise: TransportState,
    received: Vec<u8>,
    notes: Vec<Value>,
    next: u64,
    /// Noise messages received, to see the output being cut.
    messages: usize,
}

impl Link {
    /// The handshake on a connection that is open.
    async fn handshake(relay: &mut Relay, phone: &Phone, conn: &str) -> Self {
        let prologue = format!("d1v-remote-v1|{}|{}", id_of(&phone.host_key), phone.id);
        let mut handshake = Builder::new(PATTERN.parse().unwrap())
            .local_private_key(&phone.private)
            .unwrap()
            .remote_public_key(&phone.host_key)
            .unwrap()
            .prologue(prologue.as_bytes())
            .unwrap()
            .build_initiator()
            .unwrap();
        let mut buffer = vec![0; 65535];
        let n = handshake.write_message(&[], &mut buffer).unwrap();
        say(relay, conn, json!({"k": "hs", "n": b64(&buffer[..n])})).await;
        let reply = hear(relay, conn).await;
        assert_eq!(reply["k"], "hs", "{reply}");
        handshake
            .read_message(&unb64(&reply["n"]), &mut buffer)
            .unwrap();
        Self {
            conn: conn.into(),
            noise: handshake.into_transport_mode().unwrap(),
            received: Vec::new(),
            notes: Vec::new(),
            next: 0,
            messages: 0,
        }
    }

    async fn write(&mut self, relay: &Relay, bytes: &[u8]) {
        let mut buffer = vec![0; 65535];
        for chunk in bytes.chunks(60_000) {
            let n = self.noise.write_message(chunk, &mut buffer).unwrap();
            say(
                relay,
                &self.conn,
                json!({"k": "data", "n": b64(&buffer[..n])}),
            )
            .await;
        }
    }

    async fn call(
        &mut self,
        relay: &mut Relay,
        method: &str,
        params: Value,
    ) -> Result<Value, Value> {
        self.next += 1;
        let line = json!({"jsonrpc": "2.0", "id": self.next, "method": method, "params": params});
        self.write(relay, format!("{line}\n").as_bytes()).await;
        loop {
            while let Some(end) = self.received.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.received.drain(..=end).collect();
                let frame: Value = serde_json::from_slice(&line).unwrap();
                if frame.get("method").is_some() {
                    self.notes.push(frame);
                } else if frame["id"] == self.next {
                    return match frame.get("error") {
                        Some(error) => Err(error.clone()),
                        None => Ok(frame["result"].clone()),
                    };
                }
            }
            let data = hear(relay, &self.conn).await;
            assert_eq!(data["k"], "data", "{data}");
            let mut buffer = vec![0; 65535];
            let n = self
                .noise
                .read_message(&unb64(&data["n"]), &mut buffer)
                .unwrap();
            assert!(n <= 60_000);
            self.messages += 1;
            self.received.extend_from_slice(&buffer[..n]);
        }
    }

    fn noted(&self, method: &str) -> Vec<&Value> {
        self.notes
            .iter()
            .filter(|note| note["method"] == method)
            .collect()
    }
}

async fn start(home: &Path, relay: &Relay) -> Daemon {
    Daemon::start(DaemonConfig {
        paths: Paths::new(home),
        user_home: Some(home.join("user-home")),
        relay_url: Some(relay.url.clone()),
        ..DaemonConfig::default()
    })
    .await
    .unwrap()
}

async fn enable(local: &mut Local) -> Value {
    let params = json!({"user_token": "user-token-secret", "account_id": "42",
        "account_label": "me@example.com", "name": "Test Mac"});
    local.ok("remote.enable", params).await;
    local
        .status(|status| status["connection"] == "online")
        .await
}

fn denied(error: Result<Value, Value>) {
    let error = error.expect_err("should be refused");
    assert_eq!(error["code"], "permission_denied", "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_pairs_and_works_within_its_level() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let other = tempfile::tempdir().unwrap();
    // A model list given by hand, so nothing is fetched.
    let providers = json!({"profiles": [{"id": "lan", "name": "LAN",
        "base_url": "http://127.0.0.1:1/v1", "api_key": "k", "models": ["pinned-model"]}]});
    std::fs::write(home.path().join("providers.json"), providers.to_string()).unwrap();
    let mut relay = Relay::start().await;
    let daemon = start(home.path(), &relay).await;
    let mut local = Local::connect(&daemon).await;
    let status = local.ok("remote.status", json!({})).await;
    assert_eq!(
        (&status["enabled"], &status["connection"]),
        (&json!(false), &json!("off"))
    );
    let known = json!({"cwd": project.path(), "preset": "ask"});
    let session = local.ok("sessions.create", known.clone()).await;

    let status = enable(&mut local).await;
    assert_eq!(status["account_id"], "42");
    let body = relay.registered.lock().await[0].clone();
    assert_eq!(body["name"], "Test Mac");
    assert_eq!(body["host_id"], status["host_id"]);
    assert_eq!(
        id_of(&unb64(&body["public_key"])),
        body["host_id"].as_str().unwrap()
    );
    // Neither token is told to anyone, and the user's is not kept.
    let file = std::fs::read_to_string(home.path().join("remote.json")).unwrap();
    assert!(!file.contains("user-token-secret"));
    assert!(!status.to_string().contains("secret"));
    assert!(d1v_core::secure::is_private(&home.path().join("remote.json")).unwrap());

    let mut phone = Phone::new();
    relay
        .send(json!({"t": "devices", "devices": [
            {"device_id": phone.id, "name": "iPhone", "platform": "ios", "model": "iPhone 17",
             "last_seen_at": 5}]}))
        .await;
    local
        .status(|status| status["signed_in"][0]["device_id"] == phone.id.as_str())
        .await;

    // Not paired yet.
    phone.open(&relay, "c1").await;
    say(&relay, "c1", json!({"k": "hs", "n": b64(&[0; 96])})).await;
    refused(&mut relay, "c1", "not_paired").await;

    // A reveal that does not match the commitment.
    phone.open(&relay, "c2").await;
    say(
        &relay,
        "c2",
        json!({"k": "pair_request", "v": 1, "device_id": phone.id, "name": "iPhone",
            "platform": "ios", "model": "iPhone 17", "commit": b64(&[9; 32])}),
    )
    .await;
    assert_eq!(hear(&mut relay, "c2").await["k"], "pair_challenge");
    say(
        &relay,
        "c2",
        json!({"k": "pair_reveal", "device_key": b64(&phone.public),
            "device_nonce": b64(&[3; 32])}),
    )
    .await;
    refused(&mut relay, "c2", "bad_handshake").await;

    let declined = pair(
        &mut relay,
        &mut local,
        &mut phone,
        "c3",
        json!({"allow": false}),
    )
    .await;
    assert_eq!(
        declined,
        json!({"k": "pair_result", "allowed": false, "reason": "declined"})
    );
    closed(&mut relay, "c3").await;

    let allowed = pair(
        &mut relay,
        &mut local,
        &mut phone,
        "c4",
        json!({"allow": true}),
    )
    .await;
    assert_eq!(
        allowed,
        json!({"k": "pair_result", "allowed": true, "access": "control"})
    );
    let mut link = Link::handshake(&mut relay, &phone, "c4").await;
    let hello = json!({"protocol": 1, "client": "app", "client_version": "1"});
    let hello = link.call(&mut relay, "hello", hello).await.unwrap();
    let methods = hello["methods"].to_string();
    assert!(methods.contains("sessions.send") && methods.contains("remote.self"));
    assert!(methods.contains("sessions.fork") && methods.contains("account.switch"));
    for hidden in [
        "remote.status",
        "remote.respond",
        "mcp.add",
        "account.set_default_env",
        "env.merge",
    ] {
        assert!(!methods.contains(hidden), "{methods}");
    }
    let me = link
        .call(&mut relay, "remote.self", json!({}))
        .await
        .unwrap();
    assert_eq!(
        (&me["access"], &me["name"]),
        (&json!("control"), &json!("Test Mac"))
    );
    let status = local.status(|_| true).await;
    assert_eq!(status["devices"][0]["online"], true);
    assert_eq!(status["signed_in"], json!([]));

    link.call(&mut relay, "events.subscribe", json!({}))
        .await
        .unwrap();
    let made = link
        .call(&mut relay, "sessions.create", known.clone())
        .await
        .unwrap();
    assert_eq!(made["preset"], "ask");
    let fork = link
        .call(
            &mut relay,
            "sessions.fork",
            json!({"session_id": made["id"]}),
        )
        .await
        .unwrap();
    assert_eq!(fork["forked_from"], made["id"]);
    assert_eq!(fork["preset"], "ask");
    assert!(
        link.call(
            &mut relay,
            "account.switch",
            json!({"id":"codex","account":"../unknown"})
        )
        .await
        .is_err()
    );
    let full = json!({"cwd": project.path(), "preset": "full_access"});
    denied(link.call(&mut relay, "sessions.create", full.clone()).await);
    let elsewhere = json!({"cwd": other.path()});
    denied(link.call(&mut relay, "sessions.create", elsewhere).await);
    let raise = json!({"session_id": session["id"], "preset": "full_access"});
    denied(link.call(&mut relay, "sessions.update", raise).await);
    for method in [
        "remote.status",
        "remote.update_device",
        "providers.save",
        "new.method",
    ] {
        denied(link.call(&mut relay, method, json!({})).await);
    }

    // The models, without where they are served from.
    let models = link
        .call(&mut relay, "models.list", json!({}))
        .await
        .unwrap();
    assert!(models.to_string().contains("pinned-model"), "{models}");
    assert!(!models.to_string().contains("base_url"), "{models}");
    assert!(
        local
            .ok("models.list", json!({}))
            .await
            .to_string()
            .contains("base_url")
    );

    // A change on the computer reaches a live connection at once; `remote.changed`
    // never does.
    let device = json!({"device_id": phone.id, "access": "full"});
    local.ok("remote.update_device", device).await;
    local.ok("remote.set", json!({"keep_awake": false})).await;
    link.call(&mut relay, "sessions.create", full)
        .await
        .unwrap();
    assert_eq!(
        link.noted("remote.access_changed")[0]["params"]["access"],
        "full"
    );
    assert!(link.noted("remote.changed").is_empty());
    assert!(!link.noted("session.changed").is_empty());
    assert!(
        local
            .notes
            .iter()
            .any(|note| note["method"] == "remote.changed")
    );

    // A long answer is cut into several messages.
    let title = "long ".repeat(40_000);
    let rename = json!({"session_id": session["id"], "title": title});
    local.ok("sessions.update", rename).await;
    let before = link.messages;
    let list = link
        .call(&mut relay, "sessions.list", json!({}))
        .await
        .unwrap();
    assert!(list.to_string().len() > 180_000);
    assert!(link.messages - before >= 4);

    local
        .ok("remote.remove_device", json!({"device_id": phone.id}))
        .await;
    closed(&mut relay, "c4").await;
    phone.open(&relay, "c5").await;
    say(&relay, "c5", json!({"k": "hs", "n": b64(&[0; 96])})).await;
    refused(&mut relay, "c5", "not_paired").await;
    daemon.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn it_stays_on_over_a_restart_until_disabled() {
    let home = tempfile::tempdir().unwrap();
    let mut relay = Relay::start().await;
    let daemon = start(home.path(), &relay).await;
    let mut local = Local::connect(&daemon).await;
    enable(&mut local).await;
    let mut phone = Phone::new();
    let allow = json!({"allow": true, "access": "view"});
    pair(&mut relay, &mut local, &mut phone, "a1", allow).await;
    daemon.shutdown(true).await;
    // Frames the old link still sent.
    while relay.from_host.try_recv().is_ok() {}
    *relay.to_host.lock().await = None;

    let daemon = start(home.path(), &relay).await;
    let mut local = Local::connect(&daemon).await;
    let status = local
        .status(|status| status["connection"] == "online")
        .await;
    assert_eq!(status["enabled"], true);
    assert_eq!(status["devices"][0]["access"], "view");
    while relay.to_host.lock().await.is_none() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    phone.open(&relay, "b1").await;
    let mut link = Link::handshake(&mut relay, &phone, "b1").await;
    let hello = json!({"protocol": 1, "client": "ios", "client_version": "1"});
    link.call(&mut relay, "hello", hello).await.unwrap();
    link.call(&mut relay, "sessions.list", json!({}))
        .await
        .unwrap();
    denied(
        link.call(&mut relay, "sessions.interrupt", json!({"session_id": "x"}))
            .await,
    );

    // A line over the limit ends the connection.
    link.write(&relay, &vec![b' '; 1_100_000]).await;
    closed(&mut relay, "b1").await;

    phone.open(&relay, "b2").await;
    let _link = Link::handshake(&mut relay, &phone, "b2").await;
    let status = local.ok("remote.disable", json!({})).await;
    assert_eq!(
        (&status["enabled"], &status["connection"]),
        (&json!(false), &json!("off"))
    );
    assert_eq!(status["devices"][0]["online"], false);
    // The link is gone with its connections: the relay closes them.
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let slot = relay.to_host.lock().await;
        if slot.as_ref().is_some_and(|host| host.is_closed()) {
            break;
        }
        drop(slot);
        assert!(tokio::time::Instant::now() < deadline, "still connected");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let status = local.ok("remote.disable", json!({"forget": true})).await;
    assert_eq!(status["devices"], json!([]));
    assert_eq!(status["host_id"], Value::Null);
    daemon.shutdown(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_plan_shows_and_a_change_is_told_once() {
    let home = tempfile::tempdir().unwrap();
    let relay = Relay::start().await;
    let daemon = start(home.path(), &relay).await;
    let mut local = Local::connect(&daemon).await;
    let status = enable(&mut local).await;
    assert_eq!(
        (&status["paused"], &status["plan"], &status["max_computers"]),
        (&json!(false), &Value::Null, &Value::Null)
    );

    // A long plan name is cut to 32 characters.
    let plan = json!({"t": "plan", "paused": true, "plan": "x".repeat(40), "max_computers": 1});
    relay.send(plan.clone()).await;
    local
        .notice("remote.changed", |p| p["paused"] == true)
        .await;
    let status = local.ok("remote.status", json!({})).await;
    assert_eq!(
        (&status["paused"], &status["plan"], &status["max_computers"]),
        (&json!(true), &json!("x".repeat(32)), &json!(1))
    );
    // The daemon stays connected while paused.
    assert_eq!(status["connection"], "online");

    // The same plan again changes nothing, and tells nobody. The devices frame
    // after it is told, so anything the plan sent would be read before it.
    let told = local.changes();
    relay.send(plan).await;
    relay
        .send(json!({"t": "devices", "devices": [
            {"device_id": "d", "name": "iPad", "platform": "ipados", "model": "iPad",
             "last_seen_at": 5}]}))
        .await;
    local
        .notice("remote.changed", |p| p["signed_in"][0]["device_id"] == "d")
        .await;
    assert_eq!(local.changes(), told + 1);

    // Offline and retrying keeps the last plan.
    *relay.to_host.lock().await = None;
    local
        .status(|status| status["connection"] == "offline")
        .await;
    let status = local.ok("remote.status", json!({})).await;
    assert_eq!(status["plan"], "x".repeat(32));
    local
        .status(|status| status["connection"] == "online")
        .await;
    let status = local.ok("remote.status", json!({})).await;
    assert_eq!(status["paused"], true);

    // Turning off clears it.
    let status = local.ok("remote.disable", json!({})).await;
    assert_eq!(
        (&status["paused"], &status["plan"], &status["max_computers"]),
        (&json!(false), &Value::Null, &Value::Null)
    );
    daemon.shutdown(true).await;
}

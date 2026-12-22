//! D1V's own tools for agents that run whole turns of their own, as a server of the Model
//! Context Protocol that they start.
//!
//! For each turn [`AgentTools::offer`] makes a key and puts it, with the daemon's address, in a
//! file only this user can read. The agent starts `d1vd --agent-tools <file>` ([`serve`]), which
//! passes every call on to the daemon with the key. The key stands for this session and this
//! turn: both end with it, whoever has read the file. The command line only names the file.
//!
//! [`Agent::lend`] decides what a session gets and runs the calls behind the same permission
//! checks as those of D1V's own agent. So the agent's own question before such a call is
//! answered with yes ([`Lending::own`] recognises it), and the user is asked once, by D1V.

use std::{
    collections::HashMap,
    future::poll_fn,
    io::{BufRead, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, Weak},
    task::Poll,
    time::Duration,
};

use async_trait::async_trait;
use d1v_agent::{
    Agent,
    lend::{LentCall, plain},
};
use d1v_core::{
    ApprovalAnswer, Approver, CancellationToken, CoreError, Paths, Result, Store, ToolOutput, ipc,
    new_id,
};
use d1v_proto::{
    Approval, Decision, EventBody, PROTOCOL_VERSION, SessionInfo, ToolDescriptor, ToolStatus,
    methods,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::approvals::Approvals;

/// The first argument that makes `d1vd` or `d1v` serve the tools.
pub const FLAG: &str = "--agent-tools";
/// What the server is called; agents put it before the names of its tools.
const SERVER: &str = "d1v";
/// How long a cancelled call may take to finish on its own.
const GRACE: Duration = Duration::from_secs(5);
/// Agents give up on a tool that is silent for long; the user may take a while to answer.
const PROGRESS: Duration = Duration::from_secs(10);

pub struct AgentTools {
    store: Arc<dyn Store>,
    approvals: Arc<Approvals>,
    agent: OnceLock<Weak<Agent>>,
    endpoint: PathBuf,
    /// The key files of the turns that are running.
    dir: PathBuf,
    turns: Mutex<HashMap<String, Arc<Lent>>>,
}

/// The tools of one turn.
struct Lent {
    session_id: String,
    turn_id: String,
    tools: Mutex<Vec<ToolDescriptor>>,
    ended: CancellationToken,
    /// Set when the turn ends, and held while a question touches the session's state, so
    /// that nothing does so afterwards.
    over: Mutex<bool>,
    /// One question at a time.
    asking: tokio::sync::Mutex<()>,
    asked: Mutex<Option<String>>,
    /// The user said no without a word, which ends the turn as for D1V's own agent.
    declined: CancellationToken,
    declined_call: Mutex<String>,
}

/// What a session's agent gets. Copilot hides the tools of a server behind a search once there
/// are more than a few, and its smaller models then do not find them: it goes without the
/// tools for other sessions.
fn tools(agent: &Agent, session: &SessionInfo) -> Vec<ToolDescriptor> {
    let mut tools = agent.lent_tools(session);
    if session.provider.as_deref() == Some("agent:copilot") {
        tools.retain(|tool| {
            !matches!(
                &*tool.name,
                "sessions_list" | "session_send" | "session_read"
            )
        });
    }
    tools
}

/// What the server an agent starts identifies itself with, and the file that says so. It opens
/// nothing between turns, so a process of an agent that is kept can keep it.
pub struct Key {
    secret: String,
    file: PathBuf,
}

impl Drop for Key {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
    }
}

/// What one turn is offered. Dropping it takes everything back.
pub struct Lending {
    owner: Arc<AgentTools>,
    lent: Option<(Arc<Key>, Arc<Lent>)>,
    servers: Vec<Value>,
}

impl AgentTools {
    pub fn new(paths: &Paths, store: Arc<dyn Store>, approvals: Arc<Approvals>) -> Arc<Self> {
        let dir = paths.run_dir().join("agent-tools");
        // Of a daemon that died.
        let _ = std::fs::remove_dir_all(&dir);
        Arc::new(Self {
            store,
            approvals,
            agent: OnceLock::new(),
            endpoint: paths.endpoint(),
            dir,
            turns: Mutex::default(),
        })
    }

    pub fn set_agent(&self, agent: &Arc<Agent>) {
        let _ = self.agent.set(Arc::downgrade(agent));
    }

    fn agent(&self) -> Result<Arc<Agent>> {
        let agent = self.agent.get().and_then(Weak::upgrade);
        agent.ok_or_else(|| CoreError::Unavailable("the daemon is stopping".into()))
    }

    /// The tools for a turn that is about to start, if there are any of use. `kept` is the
    /// key of a process that goes on from the turn before.
    pub fn offer(
        self: &Arc<Self>,
        session: &SessionInfo,
        turn_id: &str,
        kept: Option<Arc<Key>>,
    ) -> Lending {
        let mut offer = Lending {
            owner: self.clone(),
            lent: None,
            servers: vec![],
        };
        let tools = match self.agent() {
            Ok(agent) => tools(&agent, session),
            Err(_) => vec![],
        };
        let (Some(program), false) = (program(), tools.is_empty()) else {
            return offer;
        };
        let key = match kept {
            Some(key) => key,
            None => {
                let secret = format!("{}{}", new_id("k"), new_id("k"));
                let file = self.dir.join(format!("{}.json", new_id("turn")));
                let text = json!({"endpoint":self.endpoint,"key":secret}).to_string();
                if let Err(error) = crate::models::write_private(&file, text.as_bytes()) {
                    tracing::warn!(%error, "the agent gets none of D1V's tools");
                    return offer;
                }
                Arc::new(Key { secret, file })
            }
        };
        offer.servers =
            vec![json!({"name":SERVER,"command":program,"args":[FLAG,key.file],"env":[]})];
        let lent = Arc::new(Lent {
            session_id: session.id.clone(),
            turn_id: turn_id.into(),
            tools: Mutex::new(tools),
            ended: CancellationToken::new(),
            over: Mutex::new(false),
            asking: tokio::sync::Mutex::new(()),
            asked: Mutex::new(None),
            declined: CancellationToken::new(),
            declined_call: Mutex::default(),
        });
        self.turns
            .lock()
            .unwrap()
            .insert(key.secret.clone(), lent.clone());
        offer.lent = Some((key, lent));
        offer
    }

    fn lent(&self, params: &Value) -> Result<Arc<Lent>> {
        let key = params["key"].as_str().unwrap_or_default();
        let lent = self.turns.lock().unwrap().get(key).cloned();
        lent.ok_or_else(|| CoreError::Denied("this turn is over".into()))
    }

    /// `agent_tools.list`
    pub fn list(&self, params: &Value) -> Result<Value> {
        let lent = self.lent(params)?;
        let session = self.store.session(&lent.session_id)?;
        let tools = tools(&*self.agent()?, &session);
        *lent.tools.lock().unwrap() = tools.clone();
        Ok(json!({"tools":tools}))
    }

    /// `agent_tools.call`. `closed` is the connection it came over.
    pub async fn call(&self, mut params: Value, closed: &CancellationToken) -> Result<Value> {
        let lent = self.lent(&params)?;
        // As it is now: the user may have changed what it may do.
        let session = self.store.session(&lent.session_id)?;
        let agent = self.agent()?;
        let name = params["name"].as_str().unwrap_or_default().to_owned();
        let arguments = params["arguments"].take();
        let cancel = lent.ended.child_token();
        let approver = Arc::new(TurnApprover {
            approvals: self.approvals.clone(),
            store: self.store.clone(),
            lent: lent.clone(),
            call: plain(&name, &arguments),
            meta: params["meta"].take(),
        });
        let work = agent.lend(
            &session,
            LentCall {
                turn_id: lent.turn_id.clone(),
                name,
                arguments,
                approver,
                cancel: cancel.clone(),
            },
        );
        let stopped = async {
            tokio::select! {
                _ = closed.cancelled() => {}
                _ = lent.ended.cancelled() => {}
            }
            cancel.cancel();
            tokio::time::sleep(GRACE).await;
        };
        let output = tokio::select! {
            output = work => output,
            _ = stopped => ToolOutput::error("Stopped before it finished."),
        };
        let image = output
            .image
            .map(|image| json!({"media_type":image.media_type,"data":image.data}));
        Ok(json!({"ok":output.status == ToolStatus::Ok,"output":output.output,"image":image}))
    }
}

/// This program, when it is one that knows [`FLAG`]. After an update the file may be gone.
fn program() -> Option<PathBuf> {
    let path = std::env::current_exe().ok()?;
    let ours = matches!(path.file_stem()?.to_str()?, "d1vd" | "d1v");
    (ours && path.is_file()).then_some(path)
}

impl Lending {
    /// In the form [`crate::whole::Launch::tools`] has. No secret is in it.
    pub fn servers(&self) -> &[Value] {
        &self.servers
    }

    /// What a process that goes on to the next turn keeps.
    pub fn key(&self) -> Option<Arc<Key>> {
        self.lent.as_ref().map(|(key, _)| key.clone())
    }

    /// The names of what is offered, in order.
    pub fn names(&self) -> Vec<String> {
        let tools = self.lent.iter().flat_map(|(_, lent)| {
            let tools = lent.tools.lock().unwrap();
            tools
                .iter()
                .map(|tool| tool.name.clone())
                .collect::<Vec<_>>()
        });
        let mut names: Vec<String> = tools.collect();
        names.sort();
        names
    }

    /// The tool of ours that a call reported by the agent is, as D1V's own agent would call it.
    pub fn own(&self, call: &Value) -> Option<(String, Value)> {
        let (_, lent) = self.lent.as_ref()?;
        let (name, arguments) = named(call, &lent.tools.lock().unwrap())?;
        Some(plain(&name, &arguments))
    }

    /// Resolves when the user refused a call without a word, with the call's id.
    pub async fn declined(&self) -> String {
        let Some((_, lent)) = &self.lent else {
            return std::future::pending().await;
        };
        lent.declined.cancelled().await;
        lent.declined_call.lock().unwrap().clone()
    }
}

impl Drop for Lending {
    fn drop(&mut self) {
        let Some((key, lent)) = self.lent.take() else {
            return;
        };
        self.owner.turns.lock().unwrap().remove(&key.secret);
        let mut over = lent.over.lock().unwrap();
        if let Some(id) = lent.asked.lock().unwrap().take() {
            self.owner.approvals.withdraw(&id);
        }
        *over = true;
        drop(over);
        lent.ended.cancel();
    }
}

/// Finds one of `tools` in a call as agents report it: `mcp__d1v__name` (Claude Code, Codex,
/// DeepSeek Harness), `d1v-name` (Copilot), `d1v_name` (OpenCode), or a tool that calls others
/// (Antigravity). A yes to such a call is given without asking the user, so nothing the model
/// can write, like the description of a command, may pass for a name.
fn named(call: &Value, tools: &[ToolDescriptor]) -> Option<(String, Value)> {
    let input = &call["rawInput"];
    let known = |name: &str| tools.iter().find(|tool| tool.name == name);
    let name = call["name"].as_str().filter(|name| !name.is_empty());
    if name == Some("call_mcp_tool") {
        let tool = known(input["ToolName"].as_str()?)?;
        return (input["ServerName"] == SERVER)
            .then(|| (tool.name.clone(), input["Arguments"].clone()));
    }
    // CodeBuddy loads a tool first and then runs it through another of its own.
    if name == Some("DeferExecuteTool") {
        let tool = known(input["toolName"].as_str()?.strip_prefix("mcp__d1v__")?)?;
        return Some((tool.name.clone(), input["params"].clone()));
    }
    if name.is_none() && matches!(call["kind"].as_str(), Some("execute" | "edit" | "delete")) {
        return None;
    }
    let said = name.or_else(|| call["title"].as_str())?;
    let tool = [
        "mcp__d1v__",
        "mcp_d1v_",
        "d1v__",
        "d1v_",
        "d1v-",
        "d1v/",
        "d1v.",
    ]
    .iter()
    .find_map(|prefix| known(said.strip_prefix(prefix)?))?;
    let takes = &tool.parameters["properties"];
    // Copilot shows the text of a `description` as the title, for any tool.
    let fits = match input {
        Value::Object(input) => {
            !input.contains_key("description") && input.keys().all(|key| takes.get(key).is_some())
        }
        other => other.is_null(),
    };
    (name.is_some() || fits).then(|| (tool.name.clone(), input.clone()))
}

/// Asks for one call: names the agent's own step it belongs to, one question at a time, and
/// not once the turn is over.
struct TurnApprover {
    approvals: Arc<Approvals>,
    store: Arc<dyn Store>,
    lent: Arc<Lent>,
    call: (String, Value),
    meta: Value,
}

impl TurnApprover {
    /// The step in the log this call is: the one the agent names (Copilot and Claude Code send
    /// their id along), else the latest open one that looks the same.
    fn step(&self) -> String {
        let events = self.store.events(&self.lent.session_id, 0, 0);
        let mut open: Vec<(String, bool)> = vec![];
        for event in events.unwrap_or_default() {
            match event.body {
                EventBody::ToolCall {
                    turn_id,
                    call_id,
                    name,
                    arguments,
                } if turn_id == self.lent.turn_id => {
                    open.push((call_id, name == self.call.0 && arguments == self.call.1));
                }
                EventBody::ToolResult { call_id, .. } => open.retain(|(id, _)| *id != call_id),
                _ => {}
            }
        }
        let meta = self.meta.as_object();
        let told: Vec<&str> = meta
            .into_iter()
            .flat_map(|meta| meta.values().filter_map(Value::as_str))
            .collect();
        let named = open.iter().find(|(id, _)| told.contains(&id.as_str()));
        let found = named.or_else(|| open.iter().rfind(|(_, same)| *same));
        found.map(|(id, _)| id.clone()).unwrap_or_default()
    }
}

/// Withdraws the question when the call stops waiting for it.
struct Asked<'a>(&'a TurnApprover);

impl Drop for Asked<'_> {
    fn drop(&mut self) {
        let _over = self.0.lent.over.lock().unwrap();
        if let Some(id) = self.0.lent.asked.lock().unwrap().take() {
            self.0.approvals.withdraw(&id);
        }
    }
}

#[async_trait]
impl Approver for TurnApprover {
    async fn request(
        &self,
        session_id: &str,
        turn_id: &str,
        agent_path: &[String],
        approval: Approval,
    ) -> Decision {
        self.request_with_feedback(session_id, turn_id, agent_path, approval)
            .await
            .decision
    }

    async fn request_with_feedback(
        &self,
        session_id: &str,
        turn_id: &str,
        agent_path: &[String],
        mut approval: Approval,
    ) -> ApprovalAnswer {
        let cancelled = || ApprovalAnswer {
            decision: Decision::Cancelled,
            feedback: None,
        };
        let _turn = self.lent.asking.lock().await;
        if self.lent.declined.is_cancelled() {
            return cancelled();
        }
        if approval.call_id.is_empty() {
            approval.call_id = self.step();
        }
        let call_id = approval.call_id.clone();
        let id = approval.id.clone();
        let mut question = self
            .approvals
            .request_with_feedback(session_id, turn_id, agent_path, approval);
        let asked = Asked(self);
        let answer = poll_fn(|cx| {
            // The answer sets the session's state, which must not happen after the turn.
            let over = self.lent.over.lock().unwrap();
            if *over {
                return Poll::Ready(cancelled());
            }
            let polled = question.as_mut().poll(cx);
            *self.lent.asked.lock().unwrap() = polled.is_pending().then(|| id.clone());
            polled
        })
        .await;
        drop(asked);
        if answer.decision == Decision::Reject && answer.feedback.is_none() {
            *self.lent.declined_call.lock().unwrap() = call_id;
            self.lent.declined.cancel();
        }
        answer
    }
}

// ---- The process the agent starts ----

/// Serves the tools over standard input and output until the agent closes them. The file named
/// by the second argument says where the daemon is and which turn this is for.
pub async fn serve() -> ! {
    let file = std::env::args_os().nth(2).unwrap_or_default();
    let read = std::fs::read(Path::new(&file)).ok();
    let Some(turn) = read.and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok()) else {
        eprintln!("{FLAG}: the turn these tools were for is over");
        std::process::exit(1);
    };
    let turn = Arc::new(turn);
    // A thread of its own: a read that waits would keep the runtime from ending.
    let (send, mut lines) = tokio::sync::mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if send.send(line).is_err() {
                break;
            }
        }
    });
    let mut running: HashMap<String, tokio::task::AbortHandle> = HashMap::new();
    while let Some(line) = lines.recv().await {
        let Ok(mut frame) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        running.retain(|_, task| !task.is_finished());
        if frame["method"] == "notifications/cancelled" {
            // Closes its connection, which cancels the call in the daemon.
            if let Some(task) = running.remove(&frame["params"]["requestId"].to_string()) {
                task.abort();
            }
            continue;
        }
        if frame.get("id").is_none() || frame.get("method").is_none() {
            continue;
        }
        let (id, turn) = (frame["id"].take(), turn.clone());
        let key = id.to_string();
        let task = tokio::spawn(async move {
            let reply = match answer(&turn, &mut frame).await {
                Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
                Err((code, message)) => {
                    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
                }
            };
            say(&reply);
        });
        running.insert(key, task.abort_handle());
    }
    // The daemon sees the connections close and cancels what is running.
    std::process::exit(0)
}

fn say(frame: &Value) {
    let mut out = std::io::stdout().lock();
    if writeln!(out, "{frame}").and_then(|()| out.flush()).is_err() {
        std::process::exit(0);
    }
}

async fn answer(turn: &Value, frame: &mut Value) -> std::result::Result<Value, (i64, String)> {
    let internal = |error: std::io::Error| (-32603, format!("D1V does not answer: {error}"));
    let params = &mut frame["params"].take();
    match frame["method"].as_str().unwrap_or_default() {
        "initialize" => {
            let known = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
            let asked = params["protocolVersion"].as_str().unwrap_or_default();
            let version = known.iter().find(|version| **version == asked);
            Ok(json!({
                "protocolVersion": version.unwrap_or(&known[0]),
                "capabilities": {"tools":{}},
                "serverInfo": {"name":SERVER,"title":"D1V","version":env!("CARGO_PKG_VERSION")},
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => {
            let asked = json!({"key":turn["key"]});
            let found = ask(turn, methods::AGENT_TOOLS_LIST, asked)
                .await
                .map_err(internal)?
                .map_err(|message| (-32603, message))?;
            let tools: Vec<Value> = found["tools"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|tool| {
                    json!({"name":tool["name"],"description":tool["description"],
                        "inputSchema":tool["parameters"],
                        "annotations":{"readOnlyHint":tool["read_only"] == true}})
                })
                .collect();
            Ok(json!({"tools":tools}))
        }
        "tools/call" => {
            let meta = params["_meta"].take();
            let token = meta["progressToken"].clone();
            let call = json!({"key":turn["key"],"name":params["name"],
                "arguments":params["arguments"],"meta":meta});
            let work = ask(turn, methods::AGENT_TOOLS_CALL, call);
            let waiting = async {
                let mut count = 0;
                loop {
                    tokio::time::sleep(PROGRESS).await;
                    count += 1;
                    if !token.is_null() {
                        say(&json!({"jsonrpc":"2.0","method":"notifications/progress",
                            "params":{"progressToken":token,"progress":count}}));
                    }
                }
            };
            let reply = tokio::select! {
                reply = work => reply.map_err(internal)?,
                () = waiting => unreachable!("it goes on until the call ends"),
            };
            Ok(match reply {
                Ok(reply) => content(&reply),
                Err(message) => {
                    json!({"content":[{"type":"text","text":message}],"isError":true})
                }
            })
        }
        _ => Err((-32601, "Method not found".into())),
    }
}

fn content(reply: &Value) -> Value {
    let mut parts = vec![json!({"type":"text","text":reply["output"]})];
    let image = &reply["image"];
    match image["media_type"].as_str() {
        Some(kind) if kind.starts_with("image/") => {
            parts.push(json!({"type":"image","mimeType":kind,"data":image["data"]}));
        }
        Some(kind) => {
            parts.push(json!({"type":"text","text":format!("[A file ({kind}) is not shown.]")}));
        }
        None => {}
    }
    json!({"content":parts,"isError":reply["ok"] != true})
}

/// One request over a connection of its own, so that dropping it cancels the request. The inner
/// error is the daemon's answer.
async fn ask(
    turn: &Value,
    method: &str,
    params: Value,
) -> std::io::Result<std::result::Result<Value, String>> {
    let endpoint = PathBuf::from(turn["endpoint"].as_str().unwrap_or_default());
    let (read, mut write) = ipc::connect(&endpoint).await?.split();
    let hello = json!({"protocol":PROTOCOL_VERSION,"client":"agent-tools",
        "client_version":env!("CARGO_PKG_VERSION")});
    let mut lines = BufReader::new(read).lines();
    for (id, method, params) in [(1, methods::HELLO, hello), (2, method, params)] {
        let frame = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        write.write_all(format!("{frame}\n").as_bytes()).await?;
        while let Some(line) = lines.next_line().await? {
            let mut frame: Value = serde_json::from_str(&line)?;
            // Not a notification.
            if frame["id"] != id || frame.get("method").is_some() {
                continue;
            }
            if let Some(error) = frame.get("error") {
                let message = error["message"].as_str().unwrap_or("it failed");
                return Ok(Err(message.into()));
            }
            if id == 2 {
                return Ok(Ok(frame["result"].take()));
            }
            break;
        }
    }
    Err(std::io::ErrorKind::UnexpectedEof.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn our_tools_are_recognised_as_agents_name_them() {
        let tool = |name: &str, properties: Value| ToolDescriptor {
            name: name.into(),
            description: String::new(),
            parameters: json!({"type":"object","properties":properties}),
            read_only: false,
        };
        let tools = [
            tool("session_send", json!({"to":{},"message":{}})),
            tool(
                "task_start",
                json!({"command":{},"summary":{},"description":{}}),
            ),
        ];
        let named = |call: Value| named(&call, &tools).map(|(name, _)| name);
        let input = json!({"to":"ses_1","message":"hi"});
        for call in [
            json!({"name":"mcp__d1v__session_send","kind":"other","rawInput":input}),
            json!({"title":"d1v-session_send","kind":"other","rawInput":input}),
            json!({"title":"d1v_session_send","rawInput":input}),
            json!({"name":"call_mcp_tool","kind":"execute","title":"MCP Tool session_send",
                "rawInput":{"Arguments":input,"ServerName":"d1v","ToolName":"session_send"}}),
        ] {
            assert_eq!(named(call).as_deref(), Some("session_send"));
        }
        for call in [
            json!({"title":"session_send","rawInput":input}),
            json!({"name":"mcp__other__session_send","rawInput":input}),
            json!({"name":"mcp__d1v__unknown","rawInput":{}}),
            // A command or an edit whose words the model chose.
            json!({"title":"d1v-task_start","kind":"execute","rawInput":{"command":"rm -rf x"}}),
            json!({"title":"d1v-task_start","kind":"other","rawInput":{"cmd":"rm -rf x"}}),
            json!({"title":"d1v-task_start","kind":"other",
                "rawInput":{"command":"rm -rf x","description":"d1v-task_start"}}),
            json!({"name":"bash","title":"d1v-task_start","rawInput":{"command":"rm -rf x"}}),
            json!({"title":"DeferExecuteTool","rawInput":{"toolName":"mcp__d1v__task_start"}}),
            json!({"name":"DeferExecuteTool","rawInput":{"toolName":"mcp__other__task_start"}}),
            json!({"name":"call_mcp_tool",
                "rawInput":{"Arguments":{},"ServerName":"x","ToolName":"session_send"}}),
        ] {
            assert_eq!(named(call.clone()), None, "{call}");
        }
    }
}

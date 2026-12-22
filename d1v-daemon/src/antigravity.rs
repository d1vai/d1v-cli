//! Google Antigravity, run as the complete agent it is.
//!
//! Google's terms allow a third-party interface around the unmodified `agy` through its Agent
//! Client Protocol, and forbid using it as a bare model behind another agent's loop or using
//! its credentials directly. So, unlike the other CLIs, one D1V step is one whole Antigravity
//! turn: it works in the session's folder with its own tools, D1V records what it does as the
//! usual steps, and what it asks permission for goes through D1V's approvals. D1V's prompt and
//! tools are not sent, and its credentials are never read.
use crate::local_agents::{binary, command};
use async_trait::async_trait;
use d1v_core::{
    Approver, CancellationToken, ChatMessage, ChatRequest, ChatResponse, CoreError, EventSink,
    FinishReason, LlmClient, LlmError, ModelResolver, ResolvedModel, Result, Store, new_id,
};
use d1v_proto::{
    Approval, Decision, EventBody, PermissionPreset, SessionInfo, StreamChannel, ToolStatus, Usage,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout},
    sync::mpsc::UnboundedSender,
};

pub const PROVIDER: &str = "agent:antigravity";
const ID: &str = "antigravity";
/// What one tool reported, as kept in the log.
const OUTPUT_LIMIT: usize = 30_000;
/// Starting, opening a conversation and changing its settings; a turn itself has no limit.
const SETUP_TIMEOUT: Duration = Duration::from_secs(60);

/// How much of a session's live text is already in its log as finished messages.
static LOGGED: LazyLock<Mutex<HashMap<String, usize>>> = LazyLock::new(Mutex::default);

/// The part of a session's live text that is not in its log yet.
pub fn unlogged(session_id: &str, live: String) -> String {
    match LOGGED.lock().unwrap().get(session_id) {
        Some(logged) => live.get(*logged..).unwrap_or_default().to_owned(),
        None => live,
    }
}

/// What a turn writes to and asks through.
#[derive(Clone)]
pub struct Host {
    pub store: Arc<dyn Store>,
    pub sink: Arc<dyn EventSink>,
    pub approver: Arc<dyn Approver>,
    /// Which Antigravity conversation continues which session.
    pub conversations: PathBuf,
}

/// The daemon's model routes, with Antigravity sessions sent to [`Host`].
pub struct Routes {
    pub models: Arc<dyn ModelResolver>,
    pub host: Host,
}

#[async_trait]
impl ModelResolver for Routes {
    async fn resolve(&self, session: &SessionInfo) -> Result<ResolvedModel> {
        if session.provider.as_deref() != Some(PROVIDER) {
            return self.models.resolve(session).await;
        }
        let bin = binary(ID).ok_or_else(|| CoreError::NotFound("Antigravity CLI".into()))?;
        Ok(ResolvedModel {
            client: Arc::new(Antigravity {
                bin,
                session: session.clone(),
                host: self.host.clone(),
            }),
            model: session.model.clone(),
            // Unknown to D1V on purpose: Antigravity compacts its own conversation.
            context_window: 0,
            max_output_tokens: 8192,
            profile: PROVIDER.into(),
        })
    }
}

struct Antigravity {
    bin: PathBuf,
    session: SessionInfo,
    host: Host,
}

#[async_trait]
impl LlmClient for Antigravity {
    async fn chat(
        &self,
        request: ChatRequest,
        deltas: UnboundedSender<(StreamChannel, String)>,
        _cancel: CancellationToken,
    ) -> std::result::Result<ChatResponse, LlmError> {
        // The caller drops this future to cancel; the guards in `Turn` and `Process` clean up.
        let turn_id = self
            .host
            .store
            .events(&self.session.id, 0, 0)
            .unwrap_or_default()
            .iter()
            .rev()
            .find_map(|event| match &event.body {
                EventBody::TurnStarted { turn_id } => Some(turn_id.clone()),
                _ => None,
            })
            .ok_or_else(failed)?;
        let mut turn = Turn {
            session: &self.session,
            host: &self.host,
            turn_id,
            deltas,
            text: String::new(),
            reasoning: String::new(),
            sent: 0,
            calls: vec![],
            seen: HashSet::new(),
        };
        LOGGED.lock().unwrap().insert(self.session.id.clone(), 0);
        let users = user_texts(&request.messages);
        let saved = self.saved();
        let known = saved["users"].as_u64().unwrap_or(0) as usize;
        let resumable = saved["id"].as_str().filter(|_| {
            known > 0 && known < users.len() && saved["hash"] == json!(hash(&users[..known]))
        });

        let setup = tokio::time::timeout(SETUP_TIMEOUT, async {
            let mut process = Process::start(&self.bin, Path::new(&self.session.cwd))?;
            process
                .call(
                    "initialize",
                    json!({"protocolVersion":1,"clientCapabilities":{}}),
                )
                .await?;
            let mut resumed = false;
            if let Some(id) = resumable {
                let params = json!({"sessionId":id,"cwd":self.session.cwd,"mcpServers":[]});
                if process.call("session/resume", params).await.is_ok() {
                    process.session = id.into();
                    resumed = true;
                }
            }
            if !resumed {
                let params = json!({"cwd":self.session.cwd,"mcpServers":[]});
                let new = process.call("session/new", params).await?;
                process.session = new["sessionId"].as_str().ok_or_else(failed)?.into();
            }
            let id = process.session.clone();
            if request.model != "default" {
                let params = json!({"sessionId":id,"modelId":request.model});
                process.call("session/set_model", params).await?;
            }
            let mode = match self.session.preset {
                PermissionPreset::AcceptEdits => "accept-edits",
                _ => "default",
            };
            let params = json!({"sessionId":id,"modeId":mode});
            process.call("session/set_mode", params).await?;
            Ok::<_, LlmError>((process, resumed))
        });
        let (mut process, resumed) = setup.await.map_err(|_| failed())??;

        let mut prompt = prompt(&request.messages, if resumed { known } else { 0 });
        // Before the turn: one that is stopped or refused is still in the conversation, and
        // must not be asked again with the next message.
        self.save(&process.session, &users);
        let mut usage = Usage::default();
        loop {
            let (stop, used, feedback) = turn.run(&mut process, prompt).await?;
            usage.input_tokens += used.input_tokens;
            usage.output_tokens += used.output_tokens;
            usage.cached_tokens += used.cached_tokens;
            // What the user wrote with a refusal continues the same conversation.
            if let Some(feedback) = feedback {
                prompt = vec![json!({"type":"text","text":feedback})];
                continue;
            }
            match stop.as_str() {
                "end_turn" => break,
                "max_tokens" | "max_turn_requests" => break,
                "cancelled" => return Err(LlmError::Cancelled),
                _ => return Err(failed()),
            }
        }
        LOGGED.lock().unwrap().remove(&self.session.id);
        let text = std::mem::take(&mut turn.text);
        let reasoning = Some(std::mem::take(&mut turn.reasoning)).filter(|text| !text.is_empty());
        Ok(ChatResponse {
            // An empty `Stop` is asked again, which would do the work twice.
            finish: if text.is_empty() {
                FinishReason::Other
            } else {
                FinishReason::Stop
            },
            text,
            reasoning,
            reasoning_meta: Default::default(),
            tool_calls: vec![],
            usage,
        })
    }
}

/// Serialises changes to the conversations file.
static SAVING: Mutex<()> = Mutex::new(());

impl Antigravity {
    fn saved(&self) -> Value {
        crate::local_agents::read(&self.host.conversations)[&self.session.id].take()
    }

    /// Remembers which conversation holds these messages. After a rewind or a turn by another
    /// model they no longer match, and a new conversation starts from the transcript.
    fn save(&self, id: &str, users: &[&str]) {
        let _guard = SAVING.lock().unwrap();
        let mut all = crate::local_agents::read(&self.host.conversations);
        if !all.is_object() {
            all = json!({});
        }
        all[&self.session.id] = json!({"id":id,"users":users.len(),"hash":hash(users)});
        let written =
            crate::models::write_private(&self.host.conversations, all.to_string().as_bytes());
        if let Err(error) = written {
            tracing::warn!(%error, "could not remember the Antigravity conversation");
        }
    }
}

fn user_texts(messages: &[ChatMessage]) -> Vec<&str> {
    let mut texts = vec![];
    for message in messages {
        if let ChatMessage::User { text, .. } = message {
            texts.push(text.as_str());
        }
    }
    texts
}

fn hash(texts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for text in texts {
        hash.update((text.len() as u64).to_le_bytes());
        hash.update(text);
    }
    hash.finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The messages after the first `known` user messages, as one prompt. What other models said
/// since is quoted; Antigravity's own reply to the last known message is not.
fn prompt(messages: &[ChatMessage], known: usize) -> Vec<Value> {
    let mut seen = 0;
    let mut fresh: Vec<&ChatMessage> = vec![];
    for message in messages {
        match message {
            ChatMessage::System { .. } => {}
            ChatMessage::User { .. } => {
                seen += 1;
                if seen > known {
                    fresh.push(message);
                }
            }
            _ if seen > known => fresh.push(message),
            _ => {}
        }
    }
    let last_reply = fresh
        .iter()
        .rposition(|message| !matches!(message, ChatMessage::User { .. }));
    let (earlier, new) = fresh.split_at(last_reply.map_or(0, |index| index + 1));
    let mut text = String::new();
    if !earlier.is_empty() {
        text.push_str("<earlier_conversation>\n");
        for message in earlier {
            match message {
                ChatMessage::User { text: said, .. } => text.push_str(&format!("User: {said}\n\n")),
                ChatMessage::Assistant { text: said, .. } if !said.is_empty() => {
                    text.push_str(&format!("Assistant: {said}\n\n"))
                }
                _ => {}
            }
        }
        text.push_str("</earlier_conversation>\n\n");
    }
    let mut pictures = vec![];
    let mut parts = vec![];
    for message in new {
        if let ChatMessage::User { text, images } = message {
            parts.push(text.as_str());
            pictures.extend(images.iter().filter(|image| !image.is_pdf()).map(
                |image| json!({"type":"image","mimeType":image.media_type,"data":image.data}),
            ));
        }
    }
    text.push_str(&parts.join("\n\n"));
    let mut prompt = vec![json!({"type":"text","text":text})];
    prompt.extend(pictures);
    prompt
}

fn failed() -> LlmError {
    LlmError::Unreachable(
        "Antigravity could not complete the request. Check its sign-in and the selected model."
            .into(),
    )
}

/// A refusal in our words: what the provider wrote stays in the daemon.
fn refused(error: &Value) -> LlmError {
    let message = error["message"].as_str().unwrap_or_default().to_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| message.contains(word));
    if error["code"] == -32000 || has(&["authentication", "sign in"]) {
        LlmError::Unreachable(
            "Antigravity requires sign-in. Open Settings, Model Providers to sign in.".into(),
        )
    } else if has(&["quota", "exhausted", "429"]) {
        LlmError::Unreachable(
            "Antigravity's quota is used up. Model usage shows how much is left.".into(),
        )
    } else {
        failed()
    }
}

/// `agy acp`. Dropping it cancels what is running and lets it leave on its own first, so the
/// commands it started end too.
struct Process {
    child: Option<Child>,
    input: Option<ChildStdin>,
    output: Lines<BufReader<ChildStdout>>,
    session: String,
    last_id: u64,
}

impl Process {
    fn start(bin: &Path, cwd: &Path) -> std::result::Result<Self, LlmError> {
        let mut child = command(bin)
            .arg("acp")
            .current_dir(cwd)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| failed())?;
        Ok(Self {
            input: child.stdin.take(),
            output: BufReader::new(child.stdout.take().ok_or_else(failed)?).lines(),
            child: Some(child),
            session: String::new(),
            last_id: 0,
        })
    }

    async fn write(&mut self, message: Value) -> std::result::Result<(), LlmError> {
        let input = self.input.as_mut().ok_or_else(failed)?;
        input
            .write_all(format!("{message}\n").as_bytes())
            .await
            .map_err(|_| failed())
    }

    async fn request(&mut self, method: &str, params: Value) -> std::result::Result<u64, LlmError> {
        self.last_id += 1;
        let id = self.last_id;
        self.write(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        Ok(id)
    }

    async fn read(&mut self) -> std::result::Result<Value, LlmError> {
        let line = self.output.next_line().await.map_err(|_| failed())?;
        serde_json::from_str(&line.ok_or_else(failed)?).map_err(|_| failed())
    }

    /// A request outside a turn: nothing else is expected meanwhile.
    async fn call(&mut self, method: &str, params: Value) -> std::result::Result<Value, LlmError> {
        let id = self.request(method, params).await?;
        loop {
            let mut frame = self.read().await?;
            if frame.get("method").is_some() {
                self.decline(&frame).await?;
            } else if frame["id"] == id {
                return match frame.get("error") {
                    Some(error) => Err(refused(error)),
                    None => Ok(frame["result"].take()),
                };
            }
        }
    }

    /// Answers a request for something D1V does not offer; notifications need no answer.
    async fn decline(&mut self, frame: &Value) -> std::result::Result<(), LlmError> {
        match frame.get("id") {
            Some(id) => {
                let error = json!({"code":-32601,"message":"Unsupported client request"});
                self.write(json!({"jsonrpc":"2.0","id":id,"error":error}))
                    .await
            }
            None => Ok(()),
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let (Some(mut child), Some(mut input)) = (self.child.take(), self.input.take()) else {
            return;
        };
        let cancel =
            json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":self.session}});
        // Without a runtime (the daemon is exiting) the child is killed right here.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = input.write_all(format!("{cancel}\n").as_bytes()).await;
                tokio::time::sleep(Duration::from_millis(500)).await;
                drop(input);
                let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
            });
        }
    }
}

struct Call {
    id: String,
    started: bool,
    denied: bool,
}

/// One Antigravity turn being written to the session's log. Dropping it closes the calls that
/// have not reported back.
struct Turn<'a> {
    session: &'a SessionInfo,
    host: &'a Host,
    turn_id: String,
    deltas: UnboundedSender<(StreamChannel, String)>,
    /// Since the last step.
    text: String,
    reasoning: String,
    /// Bytes of text sent as deltas in this request.
    sent: usize,
    /// Tool calls without a result.
    calls: Vec<Call>,
    /// Every call of this turn: updates can still come after one has ended.
    seen: HashSet<String>,
}

type TurnEnd = (String, Usage, Option<String>);

impl Turn<'_> {
    fn append(&self, body: EventBody) {
        let path = ["main".to_owned()];
        match self.host.store.append_event(&self.session.id, &path, body) {
            Ok(event) => self.host.sink.event(&event),
            Err(error) => tracing::error!(%error, "could not record an Antigravity step"),
        }
    }

    /// Prompts and follows the turn to its end. Returns why it stopped, what it used and what
    /// the user wrote with a refusal.
    async fn run(
        &mut self,
        process: &mut Process,
        prompt: Vec<Value>,
    ) -> std::result::Result<TurnEnd, LlmError> {
        let params = json!({"sessionId":process.session,"prompt":prompt});
        let id = process.request("session/prompt", params).await?;
        let mut feedback = None;
        loop {
            let frame = process.read().await?;
            if frame.get("method").is_none() {
                if frame["id"] != id {
                    continue;
                }
                if let Some(error) = frame.get("error") {
                    return Err(refused(error));
                }
                let result = &frame["result"];
                let count = |key: &str| result["usage"][key].as_u64().unwrap_or(0);
                let usage = Usage {
                    input_tokens: count("inputTokens") + count("cachedReadTokens"),
                    output_tokens: count("outputTokens"),
                    cached_tokens: count("cachedReadTokens"),
                };
                let stop = result["stopReason"].as_str().unwrap_or_default();
                return Ok((stop.into(), usage, feedback));
            }
            let params = &frame["params"];
            if params["sessionId"] != json!(process.session) {
                process.decline(&frame).await?;
                continue;
            }
            match frame["method"].as_str() {
                Some("session/update") => self.update(&params["update"]).await,
                Some("session/request_permission") => {
                    self.begin(&params["toolCall"]).await;
                    let (allowed, said, stop) = self.permission(&params["toolCall"]).await;
                    let kind = if allowed { "allow_once" } else { "reject_once" };
                    let option = params["options"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|option| option["kind"] == kind);
                    let outcome = match option {
                        Some(option) => {
                            json!({"outcome":"selected","optionId":option["optionId"]})
                        }
                        None => json!({"outcome":"cancelled"}),
                    };
                    let call = params["toolCall"]["toolCallId"].as_str();
                    if let Some(call) = self.calls.iter_mut().find(|c| Some(c.id.as_str()) == call)
                    {
                        call.denied = !allowed;
                    }
                    process
                        .write(
                            json!({"jsonrpc":"2.0","id":frame["id"],"result":{"outcome":outcome}}),
                        )
                        .await?;
                    if stop {
                        return Err(LlmError::Cancelled);
                    }
                    if said.is_some() {
                        feedback = said;
                    }
                }
                _ => process.decline(&frame).await?,
            }
        }
    }

    async fn update(&mut self, update: &Value) {
        let chunk = update["content"]["text"].as_str().unwrap_or_default();
        match update["sessionUpdate"].as_str() {
            Some("agent_message_chunk") => {
                self.text.push_str(chunk);
                self.sent += chunk.len();
                let _ = self.deltas.send((StreamChannel::Text, chunk.into()));
            }
            Some("agent_thought_chunk") => {
                self.reasoning.push_str(chunk);
                let _ = self.deltas.send((StreamChannel::Reasoning, chunk.into()));
            }
            Some("tool_call") => self.begin(update).await,
            Some("tool_call_update") => {
                self.begin(update).await;
                let id = update["toolCallId"].as_str().unwrap_or_default();
                let Some(index) = self.calls.iter().position(|call| call.id == id) else {
                    return;
                };
                let status = update["status"].as_str().unwrap_or_default();
                let ended = matches!(status, "completed" | "failed");
                if (ended || status == "in_progress")
                    && !self.calls[index].started
                    && !self.calls[index].denied
                {
                    self.calls[index].started = true;
                    self.append(EventBody::ToolStarted {
                        turn_id: self.turn_id.clone(),
                        call_id: id.into(),
                    });
                }
                if ended {
                    let call = self.calls.remove(index);
                    let (output, detail) = result(update, &self.session.cwd);
                    self.append(EventBody::ToolResult {
                        turn_id: self.turn_id.clone(),
                        call_id: call.id,
                        status: match status {
                            "completed" => ToolStatus::Ok,
                            _ if call.denied => ToolStatus::Denied,
                            _ => ToolStatus::Error,
                        },
                        output,
                        detail,
                    });
                }
            }
            _ => {}
        }
    }

    /// Records a tool call the first time it is mentioned, after what was said before it.
    async fn begin(&mut self, call: &Value) {
        let id = call["toolCallId"].as_str().unwrap_or_default();
        if id.is_empty() || !self.seen.insert(id.into()) {
            return;
        }
        // Lets the deltas sent so far reach clients before the message they belong to.
        tokio::task::yield_now().await;
        let reasoning = std::mem::take(&mut self.reasoning);
        if !reasoning.is_empty() {
            self.append(EventBody::Reasoning {
                turn_id: self.turn_id.clone(),
                text: reasoning,
                field: None,
                replay: None,
            });
        }
        let text = std::mem::take(&mut self.text);
        if !text.trim().is_empty() {
            self.append(EventBody::AssistantText {
                turn_id: self.turn_id.clone(),
                text,
            });
        }
        LOGGED
            .lock()
            .unwrap()
            .insert(self.session.id.clone(), self.sent);
        let (name, arguments) = card(call, &self.session.cwd);
        self.append(EventBody::ToolCall {
            turn_id: self.turn_id.clone(),
            call_id: id.into(),
            name,
            arguments,
        });
        self.calls.push(Call {
            id: id.into(),
            started: false,
            denied: false,
        });
    }

    /// Whether Antigravity may do what it asks, what the user wrote with a refusal, and
    /// whether the refusal ends the turn (one without a word does, as for D1V's own tools).
    async fn permission(&self, call: &Value) -> (bool, Option<String>, bool) {
        let kind = call["kind"].as_str().unwrap_or_default();
        match rule(self.session.preset, kind) {
            Rule::Allow => return (true, None, false),
            Rule::Refuse => return (false, None, false),
            Rule::Ask => {}
        }
        let cwd = &self.session.cwd;
        let (tool, arguments) = card(call, cwd);
        let title = call["title"].as_str().unwrap_or(&tool);
        let subject = match (&arguments["command"], path(call, cwd)) {
            (Value::String(command), _) => command.clone(),
            (_, Some(path)) => path,
            _ => title.into(),
        };
        let summary = match kind {
            "execute" => "Antigravity wants to run a command".into(),
            "edit" => format!("Edit {subject}"),
            _ => format!("Antigravity: {title}"),
        };
        let approval = Approval {
            id: new_id("apr"),
            call_id: call["toolCallId"].as_str().unwrap_or_default().into(),
            tool,
            summary,
            subject,
            diff: diff(call, cwd).map(|(_, diff)| diff),
            // Antigravity only offers to allow this once.
            grant_pattern: None,
            local_only: false,
            unsandboxed: false,
        };
        let answer = self
            .host
            .approver
            .request_with_feedback(
                &self.session.id,
                &self.turn_id,
                &["main".to_owned()],
                approval,
            )
            .await;
        match answer.decision {
            Decision::AllowOnce | Decision::AllowAlways => (true, None, false),
            Decision::Reject => {
                let ends = answer.feedback.is_none();
                (false, answer.feedback, ends)
            }
            Decision::Cancelled => (false, None, true),
            Decision::Unavailable => (false, None, false),
        }
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        LOGGED.lock().unwrap().remove(&self.session.id);
        for call in std::mem::take(&mut self.calls) {
            let (status, output) = if call.denied {
                (ToolStatus::Denied, "The user declined this action.")
            } else {
                (ToolStatus::Interrupted, "Stopped before it finished.")
            };
            self.append(EventBody::ToolResult {
                turn_id: self.turn_id.clone(),
                call_id: call.id,
                status,
                output: output.into(),
                detail: None,
            });
        }
    }
}

#[derive(Debug, PartialEq)]
enum Rule {
    Allow,
    Ask,
    Refuse,
}

/// The session's permission preset, applied to what Antigravity asks for. Rules the user has
/// set in Antigravity itself come first: it does not ask about those.
fn rule(preset: PermissionPreset, kind: &str) -> Rule {
    match preset {
        PermissionPreset::FullAccess => Rule::Allow,
        PermissionPreset::ReadOnly if !matches!(kind, "read" | "search" | "fetch" | "think") => {
            Rule::Refuse
        }
        _ => Rule::Ask,
    }
}

/// A path as D1V shows it: relative inside the session's folder.
fn shown(path: &str, cwd: &str) -> String {
    // Antigravity may name the folder by its real path (`/private/tmp` for `/tmp`).
    let real = std::fs::canonicalize(cwd).unwrap_or_default();
    let path_ref = Path::new(path);
    let relative = path_ref.strip_prefix(cwd).ok();
    relative
        .or_else(|| {
            path_ref
                .strip_prefix(&real)
                .ok()
                .filter(|_| real.is_absolute())
        })
        .and_then(Path::to_str)
        .filter(|path| !path.is_empty())
        .unwrap_or(path)
        .into()
}

fn path(call: &Value, cwd: &str) -> Option<String> {
    call["locations"][0]["path"]
        .as_str()
        .or_else(|| call["rawInput"]["Path"].as_str())
        .map(|path| shown(path, cwd))
}

/// The call as D1V's own tool of that kind, so clients show the card they already have.
fn card(call: &Value, cwd: &str) -> (String, Value) {
    let input = &call["rawInput"];
    let title = call["title"].as_str().unwrap_or_default();
    match (call["kind"].as_str(), path(call, cwd)) {
        (Some("execute"), _) => {
            let command = input["CommandLine"].as_str().unwrap_or(title);
            let mut arguments = json!({"command":command});
            if let Some(summary) = input["toolSummary"].as_str() {
                arguments["description"] = json!(summary);
            }
            ("shell".into(), arguments)
        }
        (Some("edit"), Some(path)) => match input["Content"].as_str() {
            Some(content) => ("write".into(), json!({"path":path,"content":content})),
            None => (
                "edit".into(),
                json!({"path":path,"oldString":input["Target"].as_str().unwrap_or_default(),
                       "newString":input["Replacement"].as_str().unwrap_or_default()}),
            ),
        },
        (Some("read"), Some(path)) => ("read".into(), json!({"path":path})),
        _ => {
            let name = call["name"].as_str().filter(|name| !name.is_empty());
            let arguments = if input.is_object() {
                input.clone()
            } else {
                json!({})
            };
            (name.unwrap_or("antigravity").into(), arguments)
        }
    }
}

/// The files a call changes, as (first path, unified diff).
fn diff(call: &Value, cwd: &str) -> Option<(String, String)> {
    let mut first = None;
    let mut all = String::new();
    for item in call["content"].as_array().into_iter().flatten() {
        if item["type"] == "diff"
            && let Some(path) = item["path"].as_str()
        {
            let path = shown(path, cwd);
            let mut old = item["oldText"].as_str().unwrap_or_default().to_owned();
            let mut new = item["newText"].as_str().unwrap_or_default().to_owned();
            // Before an edit these are only the replaced words, not whole lines.
            if !old.is_empty() && !old.ends_with('\n') && !new.ends_with('\n') {
                old.push('\n');
                new.push('\n');
            }
            all.push_str(&d1v_tools::unified_diff(&path, &old, &new));
            first.get_or_insert(path);
        }
    }
    first.map(|path| (path, all))
}

fn result(update: &Value, cwd: &str) -> (String, Option<Value>) {
    let mut output = update["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item["content"]["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if output.is_empty() {
        output = update["rawOutput"].as_str().unwrap_or_default().into();
    }
    if output.len() > OUTPUT_LIMIT {
        output.truncate(output.floor_char_boundary(OUTPUT_LIMIT));
        output.push_str("\n… (cut)");
    }
    let detail = match diff(update, cwd) {
        Some((path, diff)) => {
            if output.is_empty() {
                output = format!("Edited {path}");
            }
            Some(json!({"path":path,"diff":diff}))
        }
        None => update["rawOutput"]
            .get("exit_code")
            .map(|code| json!({"exit_code":code,"background":false})),
    };
    (output, detail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_look_like_our_own() {
        let edit = json!({"kind":"edit","title":"File a.txt","locations":[{"path":"/w/a.txt"}],
            "rawInput":{"Path":"/w/a.txt","Target":"two","Replacement":"TWO"},
            "content":[{"type":"diff","path":"/w/a.txt","oldText":"one\ntwo\n","newText":"one\nTWO\n"}]});
        assert_eq!(
            card(&edit, "/w"),
            (
                "edit".into(),
                json!({"path":"a.txt","oldString":"two","newString":"TWO"})
            )
        );
        let (output, detail) = result(&edit, "/w");
        assert_eq!(output, "Edited a.txt");
        assert!(
            detail.unwrap()["diff"]
                .as_str()
                .unwrap()
                .contains("-two\n+TWO")
        );
        let run = json!({"kind":"execute","title":"ls","rawInput":{"CommandLine":"ls -l"}});
        assert_eq!(
            card(&run, "/w"),
            ("shell".into(), json!({"command":"ls -l"}))
        );
        let other = json!({"kind":"other","name":"browser","rawInput":{"Url":"x"}});
        assert_eq!(card(&other, "/w"), ("browser".into(), json!({"Url":"x"})));
    }

    #[test]
    fn presets_decide_before_the_user_is_asked() {
        use PermissionPreset::*;
        assert_eq!(rule(FullAccess, "execute"), Rule::Allow);
        assert_eq!(rule(ReadOnly, "edit"), Rule::Refuse);
        assert_eq!(rule(ReadOnly, "read"), Rule::Ask);
        assert_eq!(rule(Ask, "edit"), Rule::Ask);
        assert_eq!(rule(AcceptEdits, "execute"), Rule::Ask);
    }

    #[test]
    fn a_prompt_carries_only_what_is_new() {
        let said = |text: &str| ChatMessage::Assistant {
            text: text.into(),
            reasoning: None,
            reasoning_meta: Default::default(),
            tool_calls: vec![],
        };
        let system = ChatMessage::System {
            text: "secret prompt".into(),
        };
        let messages = [
            system,
            ChatMessage::user("one"),
            said("first"),
            ChatMessage::user("two"),
        ];
        let text = |prompt: Vec<Value>| prompt[0]["text"].as_str().unwrap().to_owned();
        assert_eq!(text(prompt(&messages, 1)), "two");
        let whole = text(prompt(&messages, 0));
        assert!(whole.contains("User: one") && whole.contains("Assistant: first"));
        assert!(whole.ends_with("</earlier_conversation>\n\ntwo"));
        assert!(!whole.contains("secret prompt"));
        assert_ne!(hash(&["ab", "c"]), hash(&["a", "bc"]));
    }

    #[test]
    fn provider_words_stay_inside() {
        let text = refused(&json!({"code":1,"message":"quota for a@b.c exhausted"})).to_string();
        assert!(text.contains("quota is used up") && !text.contains("a@b.c"));
        let text = refused(&json!({"code":-32000,"message":"x"})).to_string();
        assert!(text.contains("requires sign-in"));
    }
}

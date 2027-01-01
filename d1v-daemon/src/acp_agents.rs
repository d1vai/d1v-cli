//! Agents that run as the complete agents they are, over the Agent Client Protocol: Google
//! Antigravity, DeepSeek Harness, MiniMax Code and ZCode, whose own protocol [`crate::zcode`]
//! translates.
//!
//! Google's terms allow a third-party interface around the unmodified `agy` through this
//! protocol, and forbid using it as a bare model behind another agent's loop or using its
//! credentials directly. The others are open source and are driven through what they serve. So,
//! unlike the other CLIs, one D1V step is one whole turn of the agent: it works in the session's
//! folder with its own tools, D1V records what it does as the usual steps, and what it asks
//! permission for goes through D1V's approvals. D1V's prompt and tools are not sent, and the
//! agent's credentials are never read.
use d1v_agent::connect_browser::{self, CONNECT_BROWSER_TOOL};

use crate::{
    agent_tools::{AgentTools, Key, Lending},
    local_agents::{binary, command},
    turn_files::{Edit, Looks, Start, TurnFiles},
    whole::{Dialect, Frames, Launch},
};
use async_trait::async_trait;
use d1v_core::{
    Approver, CancellationToken, ChatMessage, ChatRequest, ChatResponse, CoreError, EventSink,
    FinishReason, LlmClient, LlmError, MessageExtras, ModelResolver, ResolvedModel, Result, Store,
    new_id,
};
use d1v_proto::{
    Approval, Decision, Delivery, EventBody, PermissionPreset, SessionInfo, StreamChannel,
    ToolStatus, Usage,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout},
    sync::mpsc::UnboundedSender,
};

/// One of these agents: its id in [`crate::local_agents::AGENTS`] and what differs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Antigravity,
    DeepSeek,
    MiniMax,
    ZCode,
    Copilot,
    CodeBuddy,
    OpenCode,
    Claude,
    Codex,
}

impl Kind {
    pub fn of(id: &str) -> Option<Self> {
        match id {
            "antigravity" => Some(Self::Antigravity),
            "dsh" => Some(Self::DeepSeek),
            "mcode" => Some(Self::MiniMax),
            "zcode" => Some(Self::ZCode),
            "copilot" => Some(Self::Copilot),
            "codebuddy" => Some(Self::CodeBuddy),
            "opencode" => Some(Self::OpenCode),
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            _ => None,
        }
    }

    /// Whether it keeps to reading when it is told to: the condition for planning with it.
    pub fn can_only_read(self) -> bool {
        self != Self::MiniMax
    }

    /// The agent a session's provider stands for.
    pub fn of_provider(provider: Option<&str>) -> Option<Self> {
        Self::of(provider?.strip_prefix("agent:")?)
    }

    fn id(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
            Self::DeepSeek => "dsh",
            Self::MiniMax => "mcode",
            Self::ZCode => "zcode",
            Self::Copilot => "copilot",
            Self::CodeBuddy => "codebuddy",
            Self::OpenCode => "opencode",
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    /// As messages call it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Antigravity => "Antigravity",
            Self::DeepSeek => "DeepSeek Harness",
            Self::MiniMax => "MiniMax Code",
            Self::ZCode => "ZCode",
            Self::Copilot => "GitHub Copilot",
            Self::CodeBuddy => "CodeBuddy",
            Self::OpenCode => "OpenCode",
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
        }
    }

    fn arguments(self) -> &'static [&'static str] {
        match self {
            Self::DeepSeek => &["--profile", "acp"],
            _ => &["acp"],
        }
    }

    fn failed(self) -> LlmError {
        LlmError::Unreachable(format!(
            "{} could not complete the request. Check its sign-in and the selected model.",
            self.name()
        ))
    }

    /// A refusal in our words: what the provider wrote stays in the daemon.
    fn refused(self, error: &Value) -> LlmError {
        let message = error["message"].as_str().unwrap_or_default().to_lowercase();
        let has = |words: &[&str]| words.iter().any(|word| message.contains(word));
        let name = self.name();
        // One of ours: a translation has found the reason.
        if let Some(words) = error["d1v"].as_str() {
            LlmError::Unreachable(words.into())
        } else if let Some(words) = crate::codex::words(&message) {
            LlmError::Unreachable(words.into())
        } else if message == crate::zcode::ACCOUNT_PLAN {
            LlmError::Unreachable(
                "ZCode's account plans only work in ZCode itself. Add an API key under Settings, \
                 Models in ZCode, and select one of its models."
                    .into(),
            )
        } else if error["code"] == -32000 || has(&["authentication", "sign in", "no api key"]) {
            LlmError::Unreachable(format!(
                "{name} requires sign-in. Open Settings, Model Providers to sign in."
            ))
        } else if has(&["insufficient balance"]) {
            LlmError::Unreachable(format!(
                "The balance of the {name} account is used up. Top it up with the provider."
            ))
        } else if has(&["quota", "exhausted", "429"]) {
            LlmError::Unreachable(match self {
                Self::Antigravity => {
                    "Antigravity's quota is used up. Model usage shows how much is left.".into()
                }
                _ => format!("{name}'s quota is used up. Try again later."),
            })
        } else {
            self.failed()
        }
    }
}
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
    /// The folder of the files that say which conversation of an agent continues which session.
    pub conversations: PathBuf,
    /// The processes of agents whose turns have ended.
    pub warm: Arc<Warm>,
    pub tools: Arc<AgentTools>,
}

/// The daemon's model routes, with sessions of these agents sent to [`Host`].
pub struct Routes {
    pub models: Arc<dyn ModelResolver>,
    pub host: Host,
}

#[async_trait]
impl ModelResolver for Routes {
    async fn resolve(&self, session: &SessionInfo) -> Result<ResolvedModel> {
        let Some(kind) = Kind::of_provider(session.provider.as_deref()) else {
            return self.models.resolve(session).await;
        };
        let bin =
            binary(kind.id()).ok_or_else(|| CoreError::NotFound(format!("{} CLI", kind.name())))?;
        let mut session = session.clone();
        // A side chat only talks about the work; it changes nothing. Nor does a plan.
        session.preset = match session.side_of {
            Some(_) => PermissionPreset::ReadOnly,
            None => session.effective_preset(),
        };
        let model = session.model.clone();
        Ok(ResolvedModel {
            client: Arc::new(WholeAgent {
                kind,
                bin,
                session,
                host: self.host.clone(),
            }),
            model,
            // Unknown to D1V on purpose: the agent compacts its own conversation.
            context_window: 0,
            max_output_tokens: 8192,
            profile: format!("agent:{}", kind.id()),
        })
    }
}

fn unavailable_folder() -> LlmError {
    LlmError::Unreachable(
        "The session folder is missing or inaccessible. Restore it at its original location or start a new session in the correct folder."
            .into(),
    )
}

struct WholeAgent {
    kind: Kind,
    bin: PathBuf,
    session: SessionInfo,
    host: Host,
}

#[async_trait]
impl LlmClient for WholeAgent {
    async fn chat(
        &self,
        request: ChatRequest,
        deltas: UnboundedSender<(StreamChannel, String)>,
        _cancel: CancellationToken,
    ) -> std::result::Result<ChatResponse, LlmError> {
        // The caller drops this future to cancel; the guards in `Turn` and `Process` clean up.
        let failed = || self.kind.failed();
        // Whatever it is told, it changes and deletes files without a word to us, outside
        // the folder too. No preset short of full access can be promised.
        if self.kind == Kind::MiniMax && self.session.preset != PermissionPreset::FullAccess {
            return Err(LlmError::Unreachable(
                "MiniMax Code changes and deletes files without asking, even outside the folder, \
                 so it can only be used with full access. Choose full access for this session, \
                 or another agent."
                    .into(),
            ));
        }
        let turn_id = self
            .host
            .store
            .events(&self.session.id, 0, 0)
            .unwrap_or_default()
            .iter()
            .rev()
            .find_map(|event| match &event.body {
                EventBody::TurnStarted { turn_id, .. } => Some(turn_id.clone()),
                _ => None,
            })
            .ok_or_else(failed)?;
        // A folder can disappear between turns, even while a CLI is still running.
        // Never run in a different project with this session's permissions.
        if !Path::new(&self.session.cwd).is_dir() {
            self.host.warm.take(&self.session.id);
            return Err(unavailable_folder());
        }
        // The process of the turn before, if nothing it was started with has changed.
        let kept = self.host.warm.take(&self.session.id);
        // Until this request ends, however it does.
        let key = kept.as_ref().and_then(|kept| kept.key.clone());
        let lending = self.host.tools.offer(&self.session, &turn_id, key);
        let settings = json!([
            self.kind.id(),
            self.bin,
            self.session.cwd,
            self.session.preset,
            request.model,
            crate::local_agents::active(self.kind.id()),
            lending.names(),
        ]);
        // Read while the agent starts, which takes longer.
        let cwd = PathBuf::from(&self.session.cwd);
        let start = AbortOnDrop(tokio::spawn(async move { Start::take(&cwd).await }));
        let mut turn = Turn {
            kind: self.kind,
            session: &self.session,
            host: &self.host,
            turn_id,
            deltas,
            text: String::new(),
            reasoning: String::new(),
            sent: 0,
            calls: vec![],
            seen: HashSet::new(),
            aliases: HashMap::new(),
            refused: false,
            refused_at: 0,
            message: String::new(),
            unnamed: HashMap::new(),
            lending: &lending,
            files: TurnFiles::new(&self.session.cwd),
            users: vec![],
        };
        LOGGED.lock().unwrap().insert(self.session.id.clone(), 0);
        let users = user_texts(&request.messages);
        let saved = self.saved();
        let known = saved["users"].as_u64().unwrap_or(0) as usize;
        let resumable = saved["id"].as_str().filter(|_| {
            known > 0 && known < users.len() && saved["hash"] == json!(hash(&users[..known]))
        });

        let setup = tokio::time::timeout(SETUP_TIMEOUT, async {
            if let Some(mut kept) = kept
                && kept.settings == settings
                && resumable == Some(kept.process.session.as_str())
                && kept.process.settle().await
            {
                return Ok((kept.process, true, kept.blind));
            }
            let cwd = Path::new(&self.session.cwd);
            let preset = self.session.preset;
            let tools = lending.servers();
            let mut launch = Launch {
                cwd,
                preset,
                aside: None,
                model: &request.model,
                resume: resumable,
                tools,
            };
            let mut process = Process::start(self.kind, &self.bin, &launch)?;
            let mut about = process.initialize().await?;
            let mut resumed = false;
            if let Some(id) = resumable {
                let params = json!({"sessionId":id,"cwd":self.session.cwd,"mcpServers":tools});
                if process.call("session/resume", params).await.is_ok() {
                    process.session = id.into();
                    resumed = true;
                }
            }
            if !resumed {
                // Which conversation it holds was settled when it started.
                if self.kind == Kind::Claude && launch.resume.take().is_some() {
                    process = Process::start(self.kind, &self.bin, &launch)?;
                    about = process.initialize().await?;
                }
                let params = json!({"cwd":self.session.cwd,"mcpServers":tools});
                let new = process.call("session/new", params).await?;
                process.session = new["sessionId"].as_str().ok_or_else(failed)?.into();
            }
            let blind = about["agentCapabilities"]["promptCapabilities"]["image"] == false;
            let id = process.session.clone();
            if self.kind == Kind::MiniMax {
                process.ask_first(preset).await?;
            }
            if request.model != "default" {
                process.select_model(&request.model).await?;
            }
            let mode = match (self.kind, preset) {
                // Its permissions were set when it started.
                (Kind::DeepSeek, _) => None,
                (Kind::Antigravity, PermissionPreset::AcceptEdits) => Some("accept-edits"),
                (Kind::ZCode, PermissionPreset::ReadOnly) => Some("plan"),
                (Kind::ZCode, PermissionPreset::AcceptEdits) => Some("edit"),
                (Kind::ZCode, PermissionPreset::FullAccess) => Some("yolo"),
                (Kind::ZCode, _) => Some("build"),
                (Kind::Copilot, preset) => crate::copilot::mode(preset),
                (Kind::CodeBuddy, preset) => crate::codebuddy::mode(preset),
                (Kind::OpenCode, preset) => crate::opencode::mode(preset),
                // Theirs are set when they start, too.
                (Kind::Claude | Kind::Codex, _) => None,
                _ => Some("default"),
            };
            if let Some(mode) = mode {
                let params = json!({"sessionId":id,"modeId":mode});
                process.call("session/set_mode", params).await?;
            }
            Ok::<_, LlmError>((process, resumed, blind))
        });
        let started = Instant::now();
        let (mut process, resumed, blind) = setup.await.map_err(|_| failed())??;
        tracing::info!(
            agent = self.kind.id(),
            resumed,
            ms = started.elapsed().as_millis() as u64,
            "agent ready"
        );

        // In a huge folder the turn does without: only what is seen before an edit counts then.
        if let Ok(Ok(start)) = tokio::time::timeout(START_LIMIT, start).await {
            turn.files.start = start;
        }
        let mut prompt = prompt(&request.messages, if resumed { known } else { 0 });
        if blind && prompt.iter().any(|part| part["type"] == "image") {
            return Err(LlmError::Unreachable(format!(
                "{} cannot read images. Remove them or select another model.",
                self.kind.name()
            )));
        }
        // Before the turn: one that is stopped or refused is still in the conversation, and
        // must not be asked again with the next message.
        self.save(&process.session, &users);
        turn.users = users.iter().map(|text| text.to_string()).collect();
        let mut usage = Usage::default();
        let mut resumed_after_refusal = 0;
        loop {
            let ended = tokio::select! {
                ended = turn.run(&mut process, prompt) => Ok(ended?),
                call = lending.declined() => Err(call),
            };
            let (stop, used, feedback) = match ended {
                Ok(ended) => ended,
                Err(call) => {
                    turn.decline(&call);
                    return Err(LlmError::Cancelled);
                }
            };
            usage.input_tokens += used.input_tokens;
            usage.output_tokens += used.output_tokens;
            usage.cached_tokens += used.cached_tokens;
            // What the user wrote with a refusal continues the same conversation.
            if let Some(feedback) = feedback {
                prompt = vec![json!({"type":"text","text":feedback})];
                continue;
            }
            // Antigravity says it is done, without a word, where the others say cancelled.
            let silent = stop == "end_turn" && turn.sent == turn.refused_at;
            if (stop == "cancelled" || silent) && std::mem::take(&mut turn.refused) {
                resumed_after_refusal += 1;
                if resumed_after_refusal > 3 {
                    break;
                }
                let why = match self.session.preset {
                    PermissionPreset::ReadOnly => "This session is read-only",
                    _ => "Nobody could be asked for permission",
                };
                let text = format!(
                    "{why}, so that was not done. Go on without it, and say what is left undone."
                );
                prompt = vec![json!({"type":"text","text":text})];
                continue;
            }
            match stop.as_str() {
                "end_turn" => break,
                "max_tokens" | "max_turn_requests" => break,
                "cancelled" => return Err(LlmError::Cancelled),
                _ => return Err(failed()),
            }
        }
        turn.settle().await;
        LOGGED.lock().unwrap().remove(&self.session.id);
        // Only one that ended its turn itself is in a state to take the next.
        self.host.warm.keep(
            &self.session.id,
            Kept {
                process,
                blind,
                settings,
                key: lending.key(),
                since: Instant::now(),
            },
        );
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

/// How often a running turn looks for what the user has added to it.
const STEER_EVERY: Duration = Duration::from_millis(250);
/// How long an agent's process waits for the next message.
const IDLE: Duration = Duration::from_secs(600);
/// Each holds a few hundred megabytes.
const KEPT: usize = 4;

/// An agent's process between two turns.
struct Kept {
    process: Process,
    blind: bool,
    /// What it was started with; a change of any needs a new process.
    settings: Value,
    key: Option<Arc<Key>>,
    since: Instant,
}

/// Starting an agent takes one to several seconds, so the process of a session is kept for its
/// next message. Dropping one stops it.
pub struct Warm {
    idle: Duration,
    kept: Mutex<HashMap<String, Kept>>,
}

impl Default for Warm {
    fn default() -> Self {
        let set = std::env::var("D1V_AGENT_IDLE_SECS");
        let idle = set.ok().and_then(|secs| secs.parse().ok());
        Self {
            idle: idle.map_or(IDLE, Duration::from_secs),
            kept: Mutex::default(),
        }
    }
}

impl Warm {
    /// Stops the process kept for a session that will send no more.
    pub fn forget(&self, session: &str) {
        self.take(session);
    }

    pub fn clear(&self) {
        self.kept.lock().unwrap().clear();
    }

    fn take(&self, session: &str) -> Option<Kept> {
        self.kept.lock().unwrap().remove(session)
    }

    fn keep(self: &Arc<Self>, session: &str, kept: Kept) {
        if self.idle.is_zero() {
            return;
        }
        let since = kept.since;
        {
            let mut all = self.kept.lock().unwrap();
            if all.len() >= KEPT
                && let Some(oldest) = all
                    .iter()
                    .min_by_key(|(_, kept)| kept.since)
                    .map(|(session, _)| session.clone())
            {
                all.remove(&oldest);
            }
            all.insert(session.into(), kept);
        }
        let (warm, session) = (Arc::downgrade(self), session.to_owned());
        let idle = self.idle;
        tokio::spawn(async move {
            tokio::time::sleep(idle).await;
            let Some(warm) = warm.upgrade() else { return };
            let mut all = warm.kept.lock().unwrap();
            if all.get(&session).is_some_and(|kept| kept.since == since) {
                all.remove(&session);
            }
        });
    }
}

/// How long the start of a turn waits, once the agent is ready, for what the folder holds.
const START_LIMIT: Duration = Duration::from_secs(1);

struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Future for AbortOnDrop<T> {
    type Output = std::result::Result<T, tokio::task::JoinError>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        std::pin::Pin::new(&mut self.0).poll(cx)
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Serialises changes to the conversations file.
static SAVING: Mutex<()> = Mutex::new(());

impl WholeAgent {
    fn conversations(&self) -> PathBuf {
        let file = format!("{}.json", self.kind.id());
        self.host.conversations.join(file)
    }

    fn saved(&self) -> Value {
        crate::local_agents::read(self.conversations())[&self.session.id].take()
    }

    fn save(&self, id: &str, users: &[&str]) {
        remember(&self.conversations(), &self.session.id, id, users);
    }
}

/// Remembers which conversation holds these messages. After a rewind or a turn by another
/// model they no longer match, and a new conversation starts from the transcript.
fn remember(file: &Path, session: &str, id: &str, users: &[&str]) {
    let _guard = SAVING.lock().unwrap();
    let mut all = crate::local_agents::read(file);
    if !all.is_object() {
        all = json!({});
    }
    all[session] = json!({"id":id,"users":users.len(),"hash":hash(users)});
    let written = crate::models::write_private(file, all.to_string().as_bytes());
    if let Err(error) = written {
        tracing::warn!(%error, "could not remember the agent's conversation");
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
/// since is quoted; the agent's own reply to the last known message is not.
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

/// An option of a session's state, by its id.
fn option<'a>(state: &'a Value, id: &str) -> Option<&'a Value> {
    let options = state["configOptions"].as_array()?;
    options.iter().find(|option| option["id"] == id)
}

/// DeepSeek Harness names a model by a JSON pair of route and model. Clients see `route/model`.
fn model_id(value: &str) -> String {
    match serde_json::from_str::<(String, String)>(value) {
        Ok((route, model)) => format!("{route}/{model}"),
        Err(_) => value.into(),
    }
}

fn model_value(id: &str) -> String {
    match id.split_once('/') {
        Some(pair) => json!([pair.0, pair.1]).to_string(),
        None => id.into(),
    }
}

/// The models of a session's state, as (id, name).
fn models(kind: Kind, state: &Value) -> Vec<(String, String)> {
    let named = |item: &Value, id: &str| {
        let id = item[id].as_str()?;
        Some((model_id(id), item["name"].as_str().unwrap_or(id).to_owned()))
    };
    if kind != Kind::DeepSeek {
        let models = state["models"]["availableModels"].as_array();
        return models
            .into_iter()
            .flatten()
            .filter_map(|item| named(item, "modelId"))
            .collect();
    }
    let groups = option(state, "model").and_then(|option| option["options"].as_array());
    let mut found = vec![];
    for group in groups.into_iter().flatten() {
        for item in group["options"].as_array().into_iter().flatten() {
            if let Some((id, name)) = named(item, "value") {
                let route = group["name"].as_str().unwrap_or_default();
                found.push((id, format!("{name} · {route}")));
            }
        }
    }
    found
}

/// What an agent offers right now.
#[derive(Clone, Debug, PartialEq)]
pub enum Offer {
    Models(Vec<(String, String)>),
    SignedOut,
    Unknown,
}

/// Asks an agent for its models, without leaving a conversation behind. The answer is kept for
/// a minute: the model list and the usage panel are read together.
pub async fn offer(id: &str) -> Offer {
    type Kept = Arc<tokio::sync::Mutex<Option<(Instant, Offer)>>>;
    static LAST: LazyLock<Mutex<HashMap<String, Kept>>> = LazyLock::new(Mutex::default);
    let (Some(kind), Some(bin)) = (Kind::of(id), binary(id)) else {
        return Offer::Unknown;
    };
    // Never set up: starting it would only fill the user's home folder.
    if kind == Kind::ZCode
        && !d1v_core::home_dir().is_some_and(|home| crate::zcode::providers(&home).is_file())
    {
        return Offer::SignedOut;
    }
    let key = format!("{id} {}", bin.display());
    let kept = LAST.lock().unwrap().entry(key).or_default().clone();
    let asked = tokio::spawn(async move {
        // Held while asking, so that two readers ask once.
        let mut last = kept.lock().await;
        if let Some((at, offer)) = &*last
            && at.elapsed()
                < Duration::from_secs(match (offer, kind) {
                    (Offer::SignedOut, _) => 3,
                    // It takes several seconds to start.
                    (_, Kind::MiniMax) => 600,
                    _ => 60,
                })
        {
            return offer.clone();
        }
        let asked = tokio::time::timeout(SETUP_TIMEOUT, ask(kind, &bin)).await;
        let offer = match asked {
            Ok(Ok(models)) if !models.is_empty() => Offer::Models(models),
            // It lists what there is a key for.
            Ok(Ok(_)) if kind == Kind::ZCode => Offer::SignedOut,
            Ok(Err(error)) if error.to_string().contains("requires sign-in") => Offer::SignedOut,
            _ => return Offer::Unknown,
        };
        *last = Some((Instant::now(), offer.clone()));
        offer
    });
    // The first start after an installation can take longer than a client waits for the whole
    // list. It goes on, and the next reader gets the answer.
    match tokio::time::timeout(Duration::from_secs(10), asked).await {
        Ok(Ok(offer)) => offer,
        _ => Offer::Unknown,
    }
}

async fn ask(kind: Kind, bin: &Path) -> std::result::Result<Vec<(String, String)>, LlmError> {
    let folder = tempfile::tempdir().map_err(|_| kind.failed())?;
    let launch = Launch {
        cwd: folder.path(),
        preset: PermissionPreset::ReadOnly,
        aside: Some(folder.path()),
        model: "default",
        resume: None,
        tools: &[],
    };
    let mut process = Process::start(kind, bin, &launch)?;
    process.initialize().await?;
    let params = json!({"cwd":folder.path(),"mcpServers":[]});
    let mut state = process.call("session/new", params).await?;
    process.session = state["sessionId"].as_str().unwrap_or_default().into();
    let found = models(kind, &state);
    // DeepSeek Harness lists the selected model even when its route has no key. Selecting a
    // model of another route leaves only what can be used.
    if kind == Kind::DeepSeek
        && let Some(option) = option(&state, "model")
        && let Some((route, _)) = model_id(option["currentValue"].as_str().unwrap_or_default())
            .split_once('/')
            .map(|(route, model)| (route.to_owned(), model.to_owned()))
        && let Some((other, _)) = found
            .iter()
            .find(|(id, _)| !id.starts_with(&format!("{route}/")))
    {
        state = process.select_model(other).await?;
        return Ok(models(kind, &state));
    }
    Ok(found)
}

/// The agent serving the protocol. Dropping it cancels what is running and lets it leave on its own first, so the
/// commands it started end too.
struct Process {
    kind: Kind,
    child: Option<Child>,
    input: Option<ChildStdin>,
    output: Lines<BufReader<ChildStdout>>,
    /// For an agent with a protocol of its own, and the frames it has translated.
    bridge: Option<Box<dyn Dialect>>,
    ready: VecDeque<Value>,
    session: String,
    last_id: u64,
    /// Set while a turn runs that can be added to: [`Process::read`] then also says when to
    /// look for what the user has added.
    ticks: Option<tokio::time::Interval>,
}

impl Process {
    fn start(kind: Kind, bin: &Path, launch: &Launch) -> std::result::Result<Self, LlmError> {
        let failed = || kind.failed();
        let preset = launch.preset;
        let mut command = if kind == Kind::ZCode {
            crate::zcode::command(bin).ok_or_else(failed)?
        } else {
            command(bin)
        };
        // What speaks a protocol of its own is translated; the rest serve the shared one.
        let bridge: Option<Box<dyn Dialect>> = match kind {
            Kind::ZCode => Some(Box::<crate::zcode::Bridge>::default()),
            Kind::Claude => Some(crate::claude_code::serve(&mut command, launch)),
            Kind::Codex => Some(crate::codex::serve(&mut command, launch)),
            Kind::Copilot => Some(crate::copilot::serve(&mut command, launch)),
            Kind::CodeBuddy => Some(crate::codebuddy::serve(&mut command, launch)),
            Kind::OpenCode => Some(crate::opencode::serve(&mut command, launch)),
            Kind::Antigravity | Kind::DeepSeek | Kind::MiniMax => {
                command.args(kind.arguments());
                None
            }
        };
        if kind == Kind::DeepSeek {
            // Its sandbox decides what needs permission: in `read-only`, every change does.
            command.env(
                "DSH_PERMISSION_MODE",
                match preset {
                    PermissionPreset::FullAccess => "danger-full-access",
                    PermissionPreset::AcceptEdits => "workspace-write",
                    _ => "read-only",
                },
            );
            if let Some(aside) = launch.aside {
                let patch = aside.join("patch.yml");
                let root = json!(aside.join("sessions"));
                let text =
                    format!("- id: session-persistence-jsonl\n  config:\n    root: {root}\n");
                std::fs::write(&patch, text).map_err(|_| failed())?;
                command.arg("--patch").arg(patch);
            }
        }
        let mut child = command
            .current_dir(launch.cwd)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| {
                // The folder may have disappeared after the check at turn start.
                if launch.cwd.is_dir() {
                    failed()
                } else {
                    unavailable_folder()
                }
            })?;
        Ok(Self {
            kind,
            input: child.stdin.take(),
            output: BufReader::new(child.stdout.take().ok_or_else(failed)?).lines(),
            child: Some(child),
            bridge,
            ready: VecDeque::new(),
            session: String::new(),
            last_id: 0,
            ticks: None,
        })
    }

    async fn write(&mut self, message: Value) -> std::result::Result<(), LlmError> {
        let Some(bridge) = &mut self.bridge else {
            return self.send(message).await;
        };
        let frames = bridge.outgoing(message);
        self.pass(frames).await
    }

    async fn pass(&mut self, frames: Frames) -> std::result::Result<(), LlmError> {
        self.ready.extend(frames.to_client);
        for frame in frames.to_agent {
            self.send(frame).await?;
        }
        Ok(())
    }

    async fn send(&mut self, message: Value) -> std::result::Result<(), LlmError> {
        let failed = || self.kind.failed();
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
        let kind = self.kind;
        let failed = || kind.failed();
        loop {
            if let Some(frame) = self.ready.pop_front() {
                return Ok(frame);
            }
            let next = self.output.next_line();
            let line = match &mut self.ticks {
                Some(ticks) => tokio::select! {
                    // Reading a line can be given up at any point without losing any of it.
                    line = next => line,
                    _ = ticks.tick() => return Ok(json!({"d1v":"tick"})),
                },
                None => next.await,
            }
            .map_err(|_| failed())?;
            let frame = serde_json::from_str(&line.ok_or_else(failed)?).map_err(|_| failed())?;
            match &mut self.bridge {
                Some(bridge) => {
                    let frames = bridge.incoming(frame);
                    self.pass(frames).await?;
                }
                None => return Ok(frame),
            }
        }
    }

    async fn initialize(&mut self) -> std::result::Result<Value, LlmError> {
        let params = json!({"protocolVersion":1,"clientCapabilities":{}});
        self.call("initialize", params).await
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
                    Some(error) => Err(self.kind.refused(error)),
                    None => Ok(frame["result"].take()),
                };
            }
        }
    }

    /// Selects a model by the id [`models`] gave it. Returns the session's state after it.
    async fn select_model(&mut self, id: &str) -> std::result::Result<Value, LlmError> {
        let session = &self.session;
        let (method, params) = match self.kind {
            Kind::DeepSeek => (
                "session/set_config_option",
                json!({"sessionId":session,"configId":"model","value":model_value(id)}),
            ),
            Kind::OpenCode => (
                "session/set_config_option",
                json!({"sessionId":session,"configId":"model","value":id}),
            ),
            _ => (
                "session/set_model",
                json!({"sessionId":session,"modelId":id}),
            ),
        };
        self.call(method, params).await
    }

    /// MiniMax Code decides by itself what is safe unless told to ask. The setting holds for
    /// this process only, so the user's own is left as it is. Without it nothing may run:
    /// D1V promised to ask.
    async fn ask_first(&mut self, preset: PermissionPreset) -> std::result::Result<(), LlmError> {
        let wanted = match preset {
            PermissionPreset::FullAccess => "bypassPermissions",
            _ => "default",
        };
        let params = json!({"sessionId":self.session,"configId":"permissionMode","value":wanted});
        let state = self.call("session/set_config_option", params).await;
        match state {
            Ok(state)
                if option(&state, "permissionMode")
                    .is_some_and(|mode| mode["currentValue"] == wanted) =>
            {
                Ok(())
            }
            _ => Err(LlmError::Unreachable(
                "MiniMax Code did not accept this session's permissions, so nothing was run. \
                 Update MiniMax Code and try again."
                    .into(),
            )),
        }
    }

    /// Reads what the agent sent since its last turn, which belongs to none, and says whether
    /// it is still there.
    async fn settle(&mut self) -> bool {
        let quiet = Duration::from_millis(10);
        loop {
            match tokio::time::timeout(quiet, self.read()).await {
                Err(_) => break,
                Ok(Err(_)) => return false,
                Ok(Ok(frame)) if frame.get("method").is_some() => {
                    if self.decline(&frame).await.is_err() {
                        return false;
                    }
                }
                Ok(Ok(_)) => {}
            }
        }
        let child = self.child.as_mut();
        child.is_some_and(|child| matches!(child.try_wait(), Ok(None)))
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

/// Agent processes being closed. Each ends the commands it started on its way out, so the
/// daemon stays until they are gone: killing an agent leaves its commands running.
pub(crate) static CLOSING: AtomicUsize = AtomicUsize::new(0);

impl Drop for Process {
    fn drop(&mut self) {
        let (Some(mut child), Some(mut input)) = (self.child.take(), self.input.take()) else {
            return;
        };
        let mut cancel =
            json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":self.session}});
        if let Some(bridge) = &mut self.bridge {
            let mut frames = bridge.outgoing(cancel).to_agent;
            if frames.is_empty() {
                // Nothing to stop: closing its input ends it.
                cancel = Value::Null;
            } else {
                cancel = frames.remove(0);
            }
        }
        // Without a runtime (the daemon is exiting) the child is killed right here.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            CLOSING.fetch_add(1, Ordering::SeqCst);
            runtime.spawn(async move {
                if !cancel.is_null() {
                    let _ = input.write_all(format!("{cancel}\n").as_bytes()).await;
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                drop(input);
                let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
                CLOSING.fetch_sub(1, Ordering::SeqCst);
            });
        }
    }
}

struct Call {
    id: String,
    /// What the agent has said about it so far; a request for permission may only name the id.
    data: Value,
    /// First seen in a request for permission, which may have an id of its own.
    asked: bool,
    started: bool,
    denied: bool,
    /// The agent was told to go on; it need not say that it has begun.
    allowed: bool,
    /// One of D1V's own tools, which asks by itself.
    own: bool,
    /// What the app draws with the result, when the call is one of D1V's that says so.
    card: Option<Value>,
    /// What its files held before it.
    looks: Looks,
}

/// One turn being written to the session's log. Dropping it closes the calls that
/// have not reported back.
struct Turn<'a> {
    kind: Kind,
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
    /// Calls that go by another id in the log.
    aliases: HashMap<String, String>,
    /// Something was refused without the user: some agents end their turn there.
    refused: bool,
    /// How much text there was by then.
    refused_at: usize,
    /// The id of the message being written.
    message: String,
    /// Calls announced before anything about them is known.
    unnamed: HashMap<String, Value>,
    lending: &'a Lending,
    files: TurnFiles,
    /// The user messages the agent's conversation holds.
    users: Vec<String>,
}

type TurnEnd = (String, Usage, Option<String>);

impl Turn<'_> {
    fn append(&self, body: EventBody) {
        let path = ["main".to_owned()];
        match self.host.store.append_event(&self.session.id, &path, body) {
            Ok(event) => self.host.sink.event(&event),
            Err(error) => tracing::error!(%error, "could not record a step of the agent"),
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
        // The others take one message a turn: what is added waits for the next.
        process.ticks = matches!(self.kind, Kind::Claude | Kind::Codex)
            .then(|| tokio::time::interval(STEER_EVERY));
        let mut feedback = None;
        loop {
            let frame = process.read().await?;
            if frame["d1v"] == "tick" {
                self.steer(process).await?;
                continue;
            }
            if frame.get("method").is_none() {
                if frame["id"] != id {
                    continue;
                }
                if let Some(error) = frame.get("error") {
                    return Err(self.kind.refused(error));
                }
                let result = &frame["result"];
                let count = |key: &str| result["usage"][key].as_u64().unwrap_or(0);
                let usage = Usage {
                    input_tokens: count("inputTokens") + count("cachedReadTokens"),
                    output_tokens: count("outputTokens"),
                    cached_tokens: count("cachedReadTokens"),
                };
                let stop = result["stopReason"].as_str().unwrap_or_default();
                process.ticks = None;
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
                    let options = params["options"].as_array();
                    let choices = options.into_iter().flatten();
                    if choices.filter(|o| o["kind"] == "allow_once").count() > 1 {
                        // A question with several answers. None of them is ours to pick: the
                        // agent goes on without one, and can ask in its reply.
                        let decline = options.into_iter().flatten();
                        let outcome = match decline.into_iter().find(|o| o["kind"] == "reject_once")
                        {
                            Some(option) => {
                                json!({"outcome":"selected","optionId":option["optionId"]})
                            }
                            None => json!({"outcome":"cancelled"}),
                        };
                        let result = json!({"outcome":outcome});
                        process
                            .write(json!({"jsonrpc":"2.0","id":frame["id"],"result":result}))
                            .await?;
                        continue;
                    }
                    let asked = self.asked(&params["toolCall"]).await;
                    // A question about a command or a file is never one about our tools, whatever
                    // the call was called at first.
                    let own = self.call(&asked).is_some_and(|call| {
                        call.own
                            && [&call.data, &params["toolCall"]].iter().all(|said| {
                                said["name"] == "call_mcp_tool"
                                    || call.data["name"] == "call_mcp_tool"
                                    || !matches!(
                                        said["kind"].as_str(),
                                        Some("execute" | "edit" | "delete" | "move")
                                    )
                            })
                    });
                    let (allowed, said, stop) = if own {
                        // D1V checks and asks when the call reaches it.
                        (true, None, false)
                    } else {
                        self.permission(&asked).await
                    };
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
                    let mut result = json!({"outcome":outcome});
                    // The protocol has no place of its own for what the user wrote.
                    if let Some(said) = &said {
                        result["_meta"] = json!({"feedback":said});
                    }
                    let call = asked["toolCallId"].as_str();
                    if let Some(call) = self.calls.iter_mut().find(|c| Some(c.id.as_str()) == call)
                    {
                        call.denied = !allowed;
                        call.allowed = allowed;
                        // It may have changed while the user was thinking.
                        if allowed && !call.own && changes_files(&call.data) {
                            call.looks.clear();
                            self.files.look(&call.data, &mut call.looks);
                        }
                    }
                    process
                        .write(json!({"jsonrpc":"2.0","id":frame["id"],"result":result}))
                        .await?;
                    if stop {
                        return Err(LlmError::Cancelled);
                    }
                    if !allowed && said.is_none() {
                        self.refused = true;
                        self.refused_at = self.sent;
                    }
                    // Claude Code and Codex have read it already, within this turn.
                    if said.is_some() && !matches!(self.kind, Kind::Claude | Kind::Codex) {
                        feedback = said;
                        // Stopping the turn would also stop what else it is doing.
                        if self.kind == Kind::Copilot && self.calls.iter().all(|call| call.denied) {
                            // It would try another way before it hears what the user wrote.
                            let params = json!({"sessionId":process.session});
                            process
                                .write(json!({"jsonrpc":"2.0","method":"session/cancel","params":params}))
                                .await?;
                        }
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
                // Another message, not more of the one before: they must not run together.
                let message = update["messageId"].as_str().unwrap_or_default();
                if !message.is_empty() && message != self.message {
                    if !self.text.is_empty()
                        && !self.text.ends_with('\n')
                        && !chunk.starts_with('\n')
                    {
                        self.text.push_str("\n\n");
                        self.sent += 2;
                        let _ = self.deltas.send((StreamChannel::Text, "\n\n".into()));
                    }
                    self.message = message.into();
                }
                self.text.push_str(chunk);
                self.sent += chunk.len();
                let _ = self.deltas.send((StreamChannel::Text, chunk.into()));
            }
            Some("agent_thought_chunk") => {
                self.reasoning.push_str(chunk);
                let _ = self.deltas.send((StreamChannel::Reasoning, chunk.into()));
            }
            Some("plan") => {
                let steps = update["entries"].as_array().into_iter().flatten();
                let items = steps
                    .filter_map(|step| serde_json::from_value(step.clone()).ok())
                    .collect();
                self.append(EventBody::Todo {
                    turn_id: self.turn_id.clone(),
                    items,
                });
            }
            // The first word on a call can also be its last.
            Some("tool_call" | "tool_call_update") => {
                let announced = update["toolCallId"].as_str().unwrap_or_default();
                if self.kind == Kind::MiniMax
                    && update["sessionUpdate"] == "tool_call"
                    && update["rawInput"].is_null()
                    && update["status"].is_null()
                {
                    self.unnamed.insert(announced.into(), update.clone());
                    return;
                }
                let mut whole;
                let update = match self.unnamed.get(announced) {
                    None => update,
                    // Nothing about it yet.
                    Some(_) if update["rawInput"].is_null() && update["status"].is_null() => return,
                    Some(_) => {
                        whole = self.unnamed.remove(announced).unwrap_or_default();
                        merge(&mut whole, update);
                        &whole
                    }
                };
                self.begin(update, false).await;
                let id = self.logged_id(update);
                let id = id.as_str();
                let Some(index) = self.calls.iter().position(|call| call.id == id) else {
                    return;
                };
                merge(&mut self.calls[index].data, update);
                let status = update["status"].as_str().unwrap_or_default();
                let ended = matches!(status, "completed" | "failed");
                if !ended {
                    self.look(index);
                }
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
                    let changed = self.changed(&call, status == "failed").await;
                    let (output, detail) = result(&call.data, &self.session.cwd);
                    let detail = with_changed(call.card.clone().or(detail), changed);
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
    async fn begin(&mut self, call: &Value, asked: bool) {
        let id = call["toolCallId"].as_str().unwrap_or_default();
        if id.is_empty() || !self.seen.insert(id.into()) {
            return;
        }
        // A request for permission and the call it is about can have different ids.
        let same = self.calls.iter_mut().find(|other| {
            other.asked != asked
                && !(other.asked && other.started)
                && call["rawInput"].is_object()
                && other.data["rawInput"] == call["rawInput"]
                && tool(&other.data) == tool(call)
        });
        if let Some(other) = same {
            other.asked = false;
            self.aliases.insert(id.into(), other.id.clone());
            return;
        }
        self.flush().await;
        LOGGED
            .lock()
            .unwrap()
            .insert(self.session.id.clone(), self.sent);
        let own = self.lending.own(call);
        let ours = own.is_some();
        // The agent records the result, so what the app draws is added here.
        let shown = own
            .as_ref()
            .filter(|(name, _)| name == CONNECT_BROWSER_TOOL)
            .map(|_| connect_browser::card());
        let (name, arguments) = own.unwrap_or_else(|| card(call, &self.session.cwd, self.kind));
        self.append(EventBody::ToolCall {
            turn_id: self.turn_id.clone(),
            call_id: id.into(),
            name,
            arguments,
        });
        self.calls.push(Call {
            id: id.into(),
            data: call.clone(),
            asked,
            started: false,
            denied: false,
            allowed: false,
            own: ours,
            card: shown,
            looks: Looks::new(),
        });
    }

    fn call(&self, asked: &Value) -> Option<&Call> {
        let id = asked["toolCallId"].as_str()?;
        self.calls.iter().find(|call| call.id == id)
    }

    /// The user refused this call when D1V itself asked.
    fn decline(&mut self, id: &str) {
        if let Some(call) = self.calls.iter_mut().find(|call| call.id == id) {
            call.denied = true;
        }
    }

    /// Notes what the files of a call hold as soon as it names them.
    fn look(&mut self, index: usize) {
        let call = &mut self.calls[index];
        if !call.own && changes_files(&call.data) {
            self.files.look(&call.data, &mut call.looks);
        }
    }

    /// Journals what a call did to files. `None` for one that does not edit.
    async fn changed(&mut self, call: &Call, failed: bool) -> Option<Vec<String>> {
        if call.own || call.denied || !changes_files(&call.data) {
            return None;
        }
        let edit = Edit {
            data: &call.data,
            failed,
            store: self.host.store.as_ref(),
            session_id: &self.session.id,
            turn_id: &self.turn_id,
        };
        let changed = self.files.finish(&edit, &call.looks).await;
        let mut paths = vec![];
        for (path, now) in changed {
            // Calls announced together start from what this one left.
            for other in &mut self.calls {
                if let Some(look) = other.looks.get_mut(&path) {
                    *look = Some(now.clone());
                }
            }
            paths.push(d1v_tools::restore::display(&path));
        }
        Some(paths)
    }

    /// Forward live input in the same format as the initial prompt.
    async fn steer(&mut self, process: &mut Process) -> std::result::Result<(), LlmError> {
        let store = &self.host.store;
        let route = (self.session.provider.clone(), self.session.model.clone());
        let items = store
            .take_steer_for(&self.session.id, &route)
            .map_err(|e| LlmError::Unreachable(e.to_string()))?;
        if items.is_empty() {
            return Ok(());
        }
        for item in items {
            // A command of the agent's own starts a turn by itself.
            if item.text.trim_start().starts_with('/') {
                let extras = MessageExtras {
                    target: None,
                    attachments: item.attachments,
                    mentions: item.mentions,
                };
                let _ = store.push_inbox_with(
                    &self.session.id,
                    item.source,
                    &item.text,
                    Delivery::Queue,
                    extras,
                );
                continue;
            }
            self.flush().await;
            let agent = self.host.tools.agent().map_err(|_| LlmError::Cancelled)?;
            let message = agent.inbox_message(&item, &self.session.model);
            let parts = prompt(std::slice::from_ref(&message), 0);
            self.users
                .extend(user_texts(&[message]).into_iter().map(str::to_owned));
            self.append(EventBody::Message {
                source: item.source,
                text: item.text,
                attachments: item.attachments,
                mentions: item.mentions,
            });
            let params = json!({"sessionId":process.session,"prompt":parts});
            let steer = json!({"jsonrpc":"2.0","method":"session/steer","params":params});
            process.write(steer).await?;
            // It has this one now: the next turn must not tell it again.
            let users: Vec<&str> = self.users.iter().map(String::as_str).collect();
            remember(&self.file(), &self.session.id, &process.session, &users);
        }
        self.host.sink.inbox_changed(&self.session.id);
        Ok(())
    }

    /// Records what has been said up to here, before the step that follows it.
    async fn flush(&mut self) {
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
    }

    fn file(&self) -> PathBuf {
        self.host
            .conversations
            .join(format!("{}.json", self.kind.id()))
    }

    fn logged_id(&self, call: &Value) -> String {
        let id = call["toolCallId"].as_str().unwrap_or_default();
        self.aliases.get(id).map_or(id, String::as_str).into()
    }

    /// The call a request for permission is about, with everything known about it.
    async fn asked(&mut self, call: &Value) -> Value {
        self.begin(call, true).await;
        let id = self.logged_id(call);
        let mut known = match self.calls.iter().find(|known| known.id == id) {
            Some(known) => known.data.clone(),
            None => json!({}),
        };
        merge(&mut known, call);
        known["toolCallId"] = json!(id);
        known
    }

    /// Closes what was allowed but never reported on, once the turn has ended well.
    async fn settle(&mut self) {
        let (silent, open) = std::mem::take(&mut self.calls)
            .into_iter()
            .partition(|call: &Call| call.asked && !call.denied);
        self.calls = open;
        for call in silent {
            let changed = self.changed(&call, false).await;
            self.append(EventBody::ToolResult {
                turn_id: self.turn_id.clone(),
                call_id: call.id,
                status: ToolStatus::Ok,
                output: String::new(),
                detail: with_changed(None, changed),
            });
        }
    }

    /// Whether this is an edit that "accept edits" covers for an agent without such a mode of
    /// its own: inside the session's folder, and not in Git's own files.
    fn accepts(&self, call: &Value) -> bool {
        let covered = |path: &str| {
            let path = Path::new(path);
            path.is_relative()
                && path.components().all(|part| {
                    matches!(part, Component::Normal(name) if !name.eq_ignore_ascii_case(".git"))
                        || part == Component::CurDir
                })
        };
        let cwd = &self.session.cwd;
        let mut paths: Vec<String> = call["locations"]
            .as_array()
            .into_iter()
            .chain(call["content"].as_array())
            .flatten()
            .filter_map(|item| item["path"].as_str())
            .map(|path| shown(path, cwd))
            .collect();
        paths.extend(path(call, cwd));
        matches!(
            self.kind,
            Kind::Copilot | Kind::Codex | Kind::OpenCode | Kind::CodeBuddy
        ) && !paths.is_empty()
            && paths.iter().all(|path| covered(path))
    }

    /// Whether the agent may do what it asks, what the user wrote with a refusal, and
    /// whether the refusal ends the turn (one without a word does, as for D1V's own tools).
    async fn permission(&self, call: &Value) -> (bool, Option<String>, bool) {
        let kind = kind_of(call);
        match rule(self.session.preset, kind, self.accepts(call)) {
            Rule::Allow => return (true, None, false),
            Rule::Refuse => return (false, None, false),
            Rule::Ask => {}
        }
        let cwd = &self.session.cwd;
        let (tool, arguments) = card(call, cwd, self.kind);
        let title = call["title"].as_str().unwrap_or(&tool);
        let agent = self.kind.name();
        let subject = match (&arguments["command"], path(call, cwd)) {
            (Value::String(command), _) => command.clone(),
            (_, Some(path)) => path,
            _ => title.into(),
        };
        let summary = match kind {
            "execute" => format!("{agent} wants to run a command"),
            "edit" => format!("Edit {subject}"),
            _ => format!("{agent}: {title}"),
        };
        // Why it needs more than its sandbox allows.
        let summary = match call["rawInput"]["justification"].as_str() {
            Some(reason) if !reason.trim().is_empty() => format!("{summary}: {}", reason.trim()),
            _ => summary,
        };
        let approval = Approval {
            id: new_id("apr"),
            call_id: call["toolCallId"].as_str().unwrap_or_default().into(),
            tool,
            summary,
            subject,
            diff: diff(call, cwd)
                .or_else(|| written(call, cwd))
                .map(|(_, diff)| diff),
            // They only offer to allow it once.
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
            if (call.started || call.allowed) && !call.denied {
                let edit = Edit {
                    data: &call.data,
                    failed: true,
                    store: self.host.store.as_ref(),
                    session_id: &self.session.id,
                    turn_id: &self.turn_id,
                };
                self.files.stopped(&edit, &call.looks);
            }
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

/// The session's permission preset, applied to what the agent asks for. Rules the user has set
/// in the agent itself come first: it does not ask about those.
fn rule(preset: PermissionPreset, kind: &str, accepted: bool) -> Rule {
    match preset {
        PermissionPreset::FullAccess => Rule::Allow,
        PermissionPreset::AcceptEdits if kind == "edit" && accepted => Rule::Allow,
        PermissionPreset::ReadOnly if !matches!(kind, "read" | "search" | "fetch" | "think") => {
            Rule::Refuse
        }
        _ => Rule::Ask,
    }
}

/// A path as D1V shows it: relative inside the session's folder.
pub(crate) fn shown(path: &str, cwd: &str) -> String {
    // An agent may name the folder by its real path (`/private/tmp` for `/tmp`).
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
        .or_else(|| input(call, &["Path", "file_path", "path"]))
        .map(|path| shown(path, cwd))
}

/// The first of these inputs that is there. Every agent has its own names for them.
fn input<'a>(call: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| call["rawInput"][key].as_str())
}

/// The agent's own name for the tool.
fn tool(call: &Value) -> &str {
    let name = call["name"].as_str().filter(|name| !name.is_empty());
    name.or_else(|| call["title"].as_str()).unwrap_or_default()
}

/// What kind of tool it is. DeepSeek Harness calls every one `other`.
fn kind_of(call: &Value) -> &str {
    match call["kind"].as_str() {
        Some(kind) if kind != "other" => kind,
        _ => match tool(call).to_ascii_lowercase().as_str() {
            "bash" | "pwsh" => "execute",
            "write" | "edit" | "apply_patch" => "edit",
            "read" | "read_image" => "read",
            "grep" | "glob" => "search",
            "web_fetch" | "web_search" | "webfetch" | "websearch" => "fetch",
            _ => "other",
        },
    }
}

/// Whether the files a call names are ones it writes.
fn changes_files(call: &Value) -> bool {
    matches!(kind_of(call), "edit" | "delete" | "move")
}

/// Adds the files a call changed to its result, for a rewind (`d1v_tools::restore`).
fn with_changed(detail: Option<Value>, changed: Option<Vec<String>>) -> Option<Value> {
    let Some(changed) = changed else {
        return detail;
    };
    let mut detail = detail.unwrap_or_else(|| json!({}));
    detail["changed"] = json!(changed);
    Some(detail)
}

/// Adds what an update says to what is known.
fn merge(known: &mut Value, update: &Value) {
    for (key, value) in update.as_object().into_iter().flatten() {
        if !value.is_null() {
            known[key.as_str()] = value.clone();
        }
    }
}

/// The call as D1V's own tool of that kind, so clients show the card they already have.
fn card(call: &Value, cwd: &str, agent: Kind) -> (String, Value) {
    let raw = &call["rawInput"];
    let title = call["title"].as_str().unwrap_or_default();
    match (kind_of(call), path(call, cwd)) {
        ("execute", _) => {
            let command = input(call, &["CommandLine", "command"]).unwrap_or(title);
            let mut arguments = json!({"command":command});
            if let Some(summary) = input(call, &["toolSummary", "description"]) {
                arguments["description"] = json!(summary);
            }
            ("shell".into(), arguments)
        }
        ("edit", Some(path)) => match input(call, &["Content", "content"]) {
            Some(content) => ("write".into(), json!({"path":path,"content":content})),
            None => (
                "edit".into(),
                json!({"path":path,"oldString":input(call, &OLD).unwrap_or_default(),
                       "newString":input(call, &NEW).unwrap_or_default()}),
            ),
        },
        ("read", Some(path)) => ("read".into(), json!({"path":path})),
        _ => {
            let name = match agent {
                // Its titles are sentences, not names.
                Kind::Antigravity => call["name"].as_str().unwrap_or_default(),
                _ => tool(call),
            };
            let arguments = if raw.is_object() {
                raw.clone()
            } else {
                json!({})
            };
            let name = if name.is_empty() { agent.id() } else { name };
            (name.into(), arguments)
        }
    }
}

const OLD: [&str; 3] = ["Target", "old_string", "oldText"];
const NEW: [&str; 3] = ["Replacement", "new_string", "newText"];

/// What writing a whole file would change. Only true before it is written.
fn written(call: &Value, cwd: &str) -> Option<(String, String)> {
    if kind_of(call) != "edit" {
        return None;
    }
    let new = input(call, &["Content", "content"])?;
    let path = path(call, cwd)?;
    let old = std::fs::read_to_string(Path::new(cwd).join(&path)).unwrap_or_default();
    let diff = d1v_tools::unified_diff(&path, &old, new);
    Some((path, diff))
}

/// The files a call changes, as (first path, unified diff).
fn diff(call: &Value, cwd: &str) -> Option<(String, String)> {
    // MiniMax's old and new text carry line numbers; its patch is clean.
    if let Some(patch) = call["rawOutput"]["details"]["patch"].as_str()
        && let Some(path) = path(call, cwd).or_else(|| {
            let items = call["content"].as_array().into_iter().flatten();
            items
                .filter_map(|item| item["path"].as_str())
                .map(|path| shown(path, cwd))
                .next()
        })
    {
        return Some((path, patch.to_owned()));
    }
    let mut first = None;
    let mut all = String::new();
    for item in call["content"].as_array().into_iter().flatten() {
        if item["type"] == "diff"
            && let Some(path) = item["path"].as_str()
        {
            let path = shown(path, cwd);
            // Some report the patch itself, which also says where in the file it is.
            if let Some(patch) = item["patch"].as_str() {
                all.push_str(patch);
                first.get_or_insert(path);
                continue;
            }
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
    if first.is_none()
        && kind_of(call) == "edit"
        && let (Some(path), Some(old), Some(new)) =
            (path(call, cwd), input(call, &OLD), input(call, &NEW))
    {
        // Not reported, but the input says it.
        let diff = d1v_tools::unified_diff(&path, &format!("{old}\n"), &format!("{new}\n"));
        return Some((path, diff));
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
    if output.is_empty() {
        let parts = update["rawOutput"]["content"]
            .as_array()
            .into_iter()
            .flatten();
        let texts: Vec<&str> = parts.filter_map(|part| part["text"].as_str()).collect();
        output = texts.join("\n");
    }
    if output.len() > OUTPUT_LIMIT {
        // The end is where a command says what went wrong.
        let head = output.floor_char_boundary(OUTPUT_LIMIT / 2);
        let tail = output.ceil_char_boundary(output.len() - OUTPUT_LIMIT / 2);
        output = format!("{}\n… (cut) …\n{}", &output[..head], &output[tail..]);
    }
    let changed = if update["status"] == "failed" {
        None
    } else {
        diff(update, cwd)
    };
    let detail = match changed {
        Some((path, diff)) => {
            if output.is_empty() {
                output = format!("Edited {path}");
            }
            Some(json!({"path":path,"diff":diff}))
        }
        None => update["rawOutput"]
            .get("exit_code")
            .or_else(|| update["rawOutput"].pointer("/details/execution/exitCode"))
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
            card(&edit, "/w", Kind::Antigravity),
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
            card(&run, "/w", Kind::Antigravity),
            ("shell".into(), json!({"command":"ls -l"}))
        );
        let other = json!({"kind":"other","name":"browser","rawInput":{"Url":"x"}});
        assert_eq!(
            card(&other, "/w", Kind::Antigravity),
            ("browser".into(), json!({"Url":"x"}))
        );
    }

    #[test]
    fn deepseek_tools_and_models_are_understood() {
        let edit = json!({"kind":"other","title":"edit","status":"completed",
            "rawInput":{"file_path":"/w/a.txt","old_string":"two","new_string":"TWO"}});
        assert_eq!(kind_of(&edit), "edit");
        assert_eq!(
            card(&edit, "/w", Kind::DeepSeek),
            (
                "edit".into(),
                json!({"path":"a.txt","oldString":"two","newString":"TWO"})
            )
        );
        assert!(
            result(&edit, "/w").1.unwrap()["diff"]
                .as_str()
                .unwrap()
                .contains("-two\n+TWO")
        );
        let mut failed = edit.clone();
        failed["status"] = json!("failed");
        assert_eq!(result(&failed, "/w").1, None);
        let run = json!({"kind":"other","title":"bash","rawInput":{"command":"ls"}});
        assert_eq!(
            card(&run, "/w", Kind::DeepSeek),
            ("shell".into(), json!({"command":"ls"}))
        );
        let other = json!({"kind":"other","title":"todo_write","rawInput":{"todos":[]}});
        assert_eq!(card(&other, "/w", Kind::DeepSeek).0, "todo_write");

        let value = r#"["deepseek-account","deepseek-flash"]"#;
        assert_eq!(model_id(value), "deepseek-account/deepseek-flash");
        assert_eq!(model_value(&model_id(value)), value);
        let state = json!({"configOptions":[{"id":"model","options":[{"name":"DeepSeek Account",
            "options":[{"value":value,"name":"Flash"}]}]}]});
        assert_eq!(
            models(Kind::DeepSeek, &state),
            [(
                "deepseek-account/deepseek-flash".to_owned(),
                "Flash · DeepSeek Account".to_owned()
            )]
        );
        let text = Kind::DeepSeek
            .refused(&json!({"code":-32603,"message":"turn failed: Insufficient Balance (request_id: x)"}))
            .to_string();
        assert!(text.contains("balance") && !text.contains("request_id"));
    }

    #[test]
    fn presets_decide_before_the_user_is_asked() {
        use PermissionPreset::*;
        assert_eq!(rule(FullAccess, "execute", false), Rule::Allow);
        assert_eq!(rule(ReadOnly, "edit", false), Rule::Refuse);
        assert_eq!(rule(ReadOnly, "read", false), Rule::Ask);
        assert_eq!(rule(Ask, "edit", false), Rule::Ask);
        assert_eq!(rule(AcceptEdits, "execute", false), Rule::Ask);
        assert_eq!(rule(AcceptEdits, "edit", true), Rule::Allow);
        assert_eq!(rule(AcceptEdits, "execute", true), Rule::Ask);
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
        let text = Kind::Antigravity
            .refused(&json!({"code":1,"message":"quota for a@b.c exhausted"}))
            .to_string();
        assert!(text.contains("quota is used up") && !text.contains("a@b.c"));
        let text = Kind::Antigravity
            .refused(&json!({"code":-32000,"message":"x"}))
            .to_string();
        assert!(text.contains("requires sign-in"));
    }
}

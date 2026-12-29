//! Makes Claude Code's stream of JSON look like the Agent Client Protocol to [`crate::acp_agents`].
//!
//! `claude -p` with `stream-json` both ways runs its own turns and asks its host about each
//! step that needs permission, as its SDK does. It stays the user's Claude Code: its system
//! prompt, settings, `CLAUDE.md`, skills, hooks and MCP servers are left as they are, and rules
//! the user has set there come first. Only what decides about permissions as a whole is set here.
use crate::{
    local_agents,
    whole::{Dialect, Frames, Launch},
};
use d1v_proto::PermissionPreset;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    io::Write,
    path::{Component, Path, PathBuf},
};
use tokio::process::Command;

/// The tools of a read-only session. None of them changes a file or runs a command.
const READING: &str = "Read,Grep,Glob,WebFetch,WebSearch,TodoWrite,Skill";
/// Refused as well in a read-only session: a rule that denies wins over all that allow, also
/// for the commands inside a skill.
const CHANGING: &str = "Bash,PowerShell,Edit,MultiEdit,Write,NotebookEdit,Agent,Task,Workflow";
/// These outlive the turn, which ends this process, or leave the session's folder.
const ELSEWHERE: &str = "Monitor,ScheduleWakeup,EnterWorktree,ExitWorktree,ListAgents";

/// Sets up `command` to run Claude Code for the session.
pub fn serve(command: &mut Command, launch: &Launch) -> Box<dyn Dialect> {
    for (name, _) in std::env::vars_os() {
        if !inherited(&name) {
            command.env_remove(name);
        }
    }
    if local_agents::active("claude") != "default" {
        command.env("CLAUDE_CONFIG_DIR", local_agents::config("claude"));
        for name in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_SECURESTORAGE_CONFIG_DIR",
        ] {
            command.env_remove(name);
        }
    }
    command
        // They would end with this process, so commands and subagents are waited for.
        .env("CLAUDE_CODE_DISABLE_BACKGROUND_TASKS", "1")
        .env("CLAUDE_CODE_DISABLE_CRON", "1")
        .args(["-p", "--verbose", "--include-partial-messages"])
        .args(["--input-format", "stream-json"])
        .args(["--output-format", "stream-json"])
        // Says when a message has been taken up, one added to a running turn too.
        .arg("--replay-user-messages")
        .args(["--permission-prompt-tool", "stdio"]);

    let read_only = launch.preset == PermissionPreset::ReadOnly;
    let mut settings = json!({"showThinkingSummaries":true});
    // `acceptEdits` would also let `rm` and `mv` through, so edits are accepted here instead.
    let mut mode = "default";
    if launch.preset == PermissionPreset::FullAccess {
        // It refuses to start in this mode for root. Asked, D1V allows everything as well.
        if !root() {
            mode = "bypassPermissions";
        }
    } else {
        // In its sandbox, commands would run without a question.
        settings["sandbox"] = json!({"autoAllowBashIfSandboxed":false});
    }
    // `-p` does not ask whether the folder is trusted, and its settings can allow commands and
    // run hooks. Without that trust only the user's own settings count; what the project tells
    // the model is still passed on.
    if launch.preset != PermissionPreset::FullAccess && !trusted(launch.cwd) {
        command.args(["--setting-sources", "user"]);
        if let Some(text) = instructions(launch.cwd) {
            command.args(["--append-system-prompt", &text]);
        }
    }
    let mut denied = ELSEWHERE.to_owned();
    if read_only {
        // Hooks are commands, and other servers' tools could change something.
        settings["disableAllHooks"] = json!(true);
        denied = format!("{denied},{CHANGING}");
        command
            .arg("--strict-mcp-config")
            .arg(format!("--tools={READING}"));
    }
    command
        .args(["--permission-mode", mode])
        .arg(format!("--disallowedTools={denied}"))
        .args(["--settings", &settings.to_string()]);
    if launch.model != "default" {
        command.args(["--model", launch.model]);
    }
    if launch.aside.is_some() {
        command.arg("--no-session-persistence");
    }
    let session = match launch.resume {
        Some(id) => {
            command.args(["--resume", id]);
            id.to_owned()
        }
        // It names its session only after the first message, which is too late.
        None => {
            let id = uuid();
            command.args(["--session-id", &id]);
            id
        }
    };
    let servers = servers(launch.tools);
    if let Some(file) = &servers {
        command.arg("--mcp-config").arg(file.path());
    }
    Box::new(Bridge {
        session,
        cwd: launch.cwd.to_owned(),
        preset: launch.preset,
        _servers: servers,
        ..Default::default()
    })
}

/// Whether the user has told Claude Code to trust this folder or one it is in.
fn trusted(cwd: &Path) -> bool {
    let file = match local_agents::active("claude") != "default" {
        true => local_agents::config("claude").join(".claude.json"),
        false => match std::env::var_os("CLAUDE_CONFIG_DIR") {
            Some(dir) => PathBuf::from(dir).join(".claude.json"),
            None => match d1v_core::home_dir() {
                Some(home) => home.join(".claude.json"),
                None => return false,
            },
        },
    };
    let real = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_owned());
    trusts(&local_agents::read(file)["projects"], &real)
}

fn trusts(projects: &Value, folder: &Path) -> bool {
    folder.ancestors().any(|folder| {
        let known = folder.to_str().map(|folder| &projects[folder]);
        known.is_some_and(|known| known["hasTrustDialogAccepted"] == true)
    })
}

/// The project's `CLAUDE.md`, which goes with its settings.
fn instructions(cwd: &Path) -> Option<String> {
    let text = [cwd.join("CLAUDE.md"), cwd.join(".claude/CLAUDE.md")]
        .iter()
        .filter_map(|file| std::fs::read_to_string(file).ok())
        .collect::<Vec<_>>()
        .join("\n\n");
    // An argument has a limit, also as part of a Windows command line.
    let text: String = text.chars().take(8_000).collect();
    (!text.trim().is_empty()).then(|| format!("The project's CLAUDE.md:\n\n{text}"))
}

/// Whether Claude Code gets this variable. A daemon started from a Claude Code session has
/// that session's own variables, which change how another one behaves.
fn inherited(name: &OsStr) -> bool {
    let name = name.to_string_lossy();
    if !name.starts_with("CLAUDE") {
        return true;
    }
    matches!(
        &*name,
        "CLAUDE_CONFIG_DIR"
            | "CLAUDE_CODE_OAUTH_TOKEN"
            | "CLAUDE_CODE_API_KEY_HELPER_TTL_MS"
            | "CLAUDE_CODE_CERT_STORE"
            | "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"
            | "CLAUDE_CODE_GIT_BASH_PATH"
            | "CLAUDE_CODE_SHELL"
    ) || name.starts_with("CLAUDE_CODE_USE_")
        || name.starts_with("CLAUDE_CODE_CLIENT_")
        || name.starts_with("CLAUDE_CODE_SKIP_") && name.ends_with("_AUTH")
}

fn root() -> bool {
    #[cfg(unix)]
    {
        // SAFETY: geteuid has no preconditions and cannot fail.
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(unix))]
    false
}

/// A new id in the form Claude Code wants.
fn uuid() -> String {
    let id = d1v_core::new_id("c");
    let id = id.trim_start_matches("c_");
    let parts = [&id[..8], &id[8..12], &id[12..16], &id[16..20], &id[20..]];
    parts.join("-")
}

/// D1V's servers in a file of their own, as arguments can be read by every user of the machine.
fn servers(tools: &[Value]) -> Option<tempfile::NamedTempFile> {
    if tools.is_empty() {
        return None;
    }
    let mut servers = json!({});
    for tool in tools {
        let mut env = json!({});
        for item in tool["env"].as_array().into_iter().flatten() {
            env[item["name"].as_str().unwrap_or_default()] = item["value"].clone();
        }
        servers[tool["name"].as_str().unwrap_or_default()] =
            json!({"command":tool["command"],"args":tool["args"],"env":env});
    }
    let written = tempfile::NamedTempFile::new().and_then(|mut file| {
        file.write_all(json!({"mcpServers":servers}).to_string().as_bytes())?;
        Ok(file)
    });
    written
        .inspect_err(|error| tracing::warn!(%error, "Claude Code runs without D1V's tools"))
        .ok()
}

/// The id of our request to initialize. Its own requests have random ones.
const HELLO: &str = "d1v-initialize";

#[derive(Default)]
struct Bridge {
    /// What was added to the running turn and it has not yet said it took up.
    unread: Vec<Value>,
    session: String,
    cwd: PathBuf,
    preset: PermissionPreset,
    /// Deleted with the process.
    _servers: Option<tempfile::NamedTempFile>,
    /// The request to open a conversation, answered once Claude Code is ready.
    opening: Option<Value>,
    /// The request whose turn is running.
    prompt: Option<Value>,
    cancelled: bool,
    /// What it asked to use, by the id of the question: the call's id and its input.
    questions: HashMap<String, (Value, Value)>,
    /// The ids of the turn's tool calls.
    calls: HashSet<String>,
    /// What has been streamed of the current message, which also comes as a whole.
    text: String,
    thought: String,
    /// Whether the turn has said something, and whether that needs a break before the next text.
    said: bool,
    pause: bool,
    /// What Claude Code calls the error that ends the turn.
    error: Option<String>,
}

impl Dialect for Bridge {
    fn outgoing(&mut self, frame: Value) -> Frames {
        let mut out = Frames::default();
        let id = &frame["id"];
        let params = &frame["params"];
        match frame["method"].as_str() {
            // Without the process: it may already have ended over the conversation to resume.
            Some("initialize") => out.to_client.push(json!({"id":id,"result":{
                "agentCapabilities":{"promptCapabilities":{"image":true}}}})),
            Some("session/new" | "session/resume") => {
                self.opening = Some(id.clone());
                out.to_agent
                    .push(json!({"type":"control_request","request_id":HELLO,
                    "request":{"subtype":"initialize"}}));
            }
            Some("session/prompt") => {
                self.prompt = Some(id.clone());
                self.said = false;
                self.error = None;
                let content: Vec<Value> = params["prompt"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(block)
                    .collect();
                self.unread.clear();
                out.to_agent.push(user_message(content));
            }
            Some("session/steer") if self.prompt.is_some() => {
                let parts = params["prompt"].as_array().into_iter().flatten();
                let message = user_message(parts.filter_map(block).collect());
                self.unread.push(message["message"]["content"].clone());
                out.to_agent.push(message);
            }
            Some("session/steer") => {}
            // Outside a turn there is nothing to stop.
            Some("session/cancel") if self.prompt.is_some() => {
                self.cancelled = true;
                out.to_agent.push(
                    json!({"type":"control_request","request_id":"d1v-interrupt",
                    "request":{"subtype":"interrupt"}}),
                );
            }
            Some("session/cancel") => {}
            // The model and the permissions were set when it started.
            Some(_) => out.to_client.push(json!({"id":id,"result":{}})),
            None => {
                let question = id.as_str().unwrap_or_default();
                if let Some((call, input)) = self.questions.remove(question) {
                    let allowed = frame["result"]["outcome"]["optionId"] == "allow";
                    let answer = if allowed {
                        out.to_client.push(self.update(json!({
                            "sessionUpdate":"tool_call_update","toolCallId":call,
                            "status":"in_progress"})));
                        allow(&input)
                    } else {
                        let said = frame["result"]["_meta"]["feedback"].as_str();
                        deny(&match (said, self.preset) {
                            (Some(said), _) => {
                                format!("The user declined this and said: {said}")
                            }
                            (None, PermissionPreset::ReadOnly) => {
                                "This session is read-only.".into()
                            }
                            _ => "This was not allowed now. Do not work around it: go on with \
                                  the rest, or say in your reply what you need."
                                .to_owned(),
                        })
                    };
                    out.to_agent.push(reply(question, answer));
                }
            }
        }
        out
    }

    fn incoming(&mut self, frame: Value) -> Frames {
        let mut out = Frames::default();
        match frame["type"].as_str() {
            Some("control_response") if frame["response"]["request_id"] == HELLO => {
                if let Some(id) = self.opening.take() {
                    out.to_client
                        .push(if frame["response"]["subtype"] == "success" {
                            self.opened(&id, &frame["response"]["response"])
                        } else {
                            failure(&id, "", frame["response"]["error"].as_str())
                        });
                }
            }
            Some("control_request") => self.question(&frame, &mut out),
            Some("stream_event") if frame["parent_tool_use_id"].is_null() => {
                self.stream(&frame["event"], &mut out);
            }
            Some("assistant") => self.message(&frame, &mut out),
            Some("user") if frame["isReplay"] == true => {
                let content = &frame["message"]["content"];
                if let Some(taken) = self.unread.iter().position(|sent| sent == content) {
                    self.unread.remove(taken);
                }
            }
            Some("user") => self.results(&frame, &mut out),
            // A call that takes long also has heartbeats, under ids of their own
            // ("<call>-heartbeat-0"): each would show as a tool that never ends.
            Some("tool_progress")
                if self
                    .calls
                    .contains(frame["tool_use_id"].as_str().unwrap_or_default()) =>
            {
                out.to_client.push(self.update(json!({
                    "sessionUpdate":"tool_call_update","toolCallId":frame["tool_use_id"],
                    "status":"in_progress"})));
            }
            Some("result") => self.end(&frame, &mut out),
            _ => {}
        }
        out
    }
}

fn user_message(content: Vec<Value>) -> Value {
    json!({"type":"user","parent_tool_use_id":null,"message":{"role":"user","content":content}})
}

impl Bridge {
    fn update(&self, update: Value) -> Value {
        json!({"method":"session/update","params":{"sessionId":self.session,"update":update}})
    }

    fn opened(&self, id: &Value, about: &Value) -> Value {
        let listed = about["models"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        // "Default (recommended)" does not say which one that is today.
        let default = listed
            .iter()
            .find(|model| model["value"] == "default")
            .and_then(|default| {
                listed.iter().find(|model| {
                    model["value"] != "default"
                        && model["resolvedModel"] == default["resolvedModel"]
                })
            })
            .and_then(|model| model["displayName"].as_str())
            .map(|name| format!("Claude Code · Default ({name})"));
        let models: Vec<Value> = listed
            .iter()
            .filter(|model| model["value"].is_string())
            .filter_map(|model| {
                let name = match model["value"] == "default" {
                    true => json!(default.as_ref()?),
                    false => model["displayName"].clone(),
                };
                Some(json!({"modelId":model["value"],"name":name}))
            })
            .collect();
        json!({"id":id,"result":{"sessionId":self.session,"models":{"availableModels":models}}})
    }

    /// Something Claude Code wants from its host.
    fn question(&mut self, frame: &Value, out: &mut Frames) {
        let id = frame["request_id"].as_str().unwrap_or_default();
        let request = &frame["request"];
        if request["subtype"] != "can_use_tool" {
            // It waits for an answer to whatever it asks.
            out.to_agent
                .push(json!({"type":"control_response","response":{
                "subtype":"error","request_id":id,"error":"Not supported by D1V"}}));
            return;
        }
        let tool = request["tool_name"].as_str().unwrap_or_default();
        let input = &request["input"];
        let answer = match tool {
            // Not ours to answer, and nobody can in this protocol.
            "AskUserQuestion" => deny(
                "Questions cannot be answered with this tool here. Ask in your reply and end \
                 your turn if you cannot go on without the answer.",
            ),
            // It only keeps itself from changing anything. Leaving that mode is asked about.
            "EnterPlanMode" => allow(input),
            _ if self.accepts(request) => allow(input),
            _ => {
                let call = request["tool_use_id"].clone();
                self.questions
                    .insert(id.into(), (call.clone(), input.clone()));
                let call = describe(&call, tool, input);
                out.to_client.push(
                    json!({"id":id,"method":"session/request_permission","params":{
                    "sessionId":self.session,"toolCall":call,"options":[
                        {"optionId":"allow","kind":"allow_once"},
                        {"optionId":"deny","kind":"reject_once"}]}}),
                );
                return;
            }
        };
        out.to_agent.push(reply(id, answer));
    }

    /// Whether this is an edit that "accept edits" covers. Claude Code gives a reason when it
    /// asks for more than being told to: a path outside the folder, also behind a link, or a
    /// file that decides what it may do. The path is checked here too.
    fn accepts(&self, request: &Value) -> bool {
        let suggestions = request["permission_suggestions"].as_array();
        let (kind, path) = about(
            request["tool_name"].as_str().unwrap_or_default(),
            &request["input"],
        );
        self.preset == PermissionPreset::AcceptEdits
            && kind == "edit"
            && request["decision_reason"].is_null()
            && suggestions
                .into_iter()
                .flatten()
                .any(|item| item["type"] == "setMode" && item["mode"] == "acceptEdits")
            && path.is_some_and(|path| self.inside(Path::new(path)))
    }

    fn inside(&self, path: &Path) -> bool {
        let real = std::fs::canonicalize(&self.cwd);
        let relative = if path.is_relative() {
            path
        } else if let Some(path) = [Some(&self.cwd), real.as_ref().ok()]
            .into_iter()
            .flatten()
            .find_map(|folder| path.strip_prefix(folder).ok())
        {
            path
        } else {
            return false;
        };
        relative.components().all(|part| match part {
            Component::Normal(name) => ![".git", ".claude"]
                .iter()
                .any(|kept| name.eq_ignore_ascii_case(kept)),
            part => part == Component::CurDir,
        })
    }

    fn stream(&mut self, event: &Value, out: &mut Frames) {
        let delta = &event["delta"];
        match (event["type"].as_str(), delta["type"].as_str()) {
            (Some("message_start"), _) => {
                self.text.clear();
                self.thought.clear();
                self.pause = self.said;
            }
            (Some("content_block_delta"), Some("text_delta")) => {
                let text = delta["text"].as_str().unwrap_or_default();
                self.text.push_str(text);
                self.say(text, out);
            }
            (Some("content_block_delta"), Some("thinking_delta")) => {
                let text = delta["thinking"].as_str().unwrap_or_default();
                self.thought.push_str(text);
                self.think(text, out);
            }
            _ => {}
        }
    }

    fn say(&mut self, text: &str, out: &mut Frames) {
        if text.is_empty() {
            return;
        }
        // Two messages in a row are two paragraphs.
        let text = match std::mem::take(&mut self.pause) {
            true => format!("\n\n{text}"),
            false => text.into(),
        };
        self.said = true;
        out.to_client.push(self.update(json!({
            "sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}})));
    }

    fn think(&self, text: &str, out: &mut Frames) {
        if !text.is_empty() {
            out.to_client.push(self.update(json!({
                "sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":text}})));
        }
    }

    /// A part of a message as a whole: only what was not streamed is new.
    fn message(&mut self, frame: &Value, out: &mut Frames) {
        // What a subagent says is for the agent that started it. Its steps are shown.
        let own = frame["parent_tool_use_id"].is_null();
        if own && let Some(error) = frame["error"].as_str() {
            // The text says the same to the user. The turn's result follows.
            self.error = Some(error.into());
            return;
        }
        for part in frame["message"]["content"].as_array().into_iter().flatten() {
            match part["type"].as_str() {
                Some("text") if own => {
                    let whole = part["text"].as_str().unwrap_or_default();
                    let streamed = std::mem::take(&mut self.text);
                    self.say(whole.strip_prefix(&*streamed).unwrap_or(whole), out);
                }
                Some("thinking") if own => {
                    let whole = part["thinking"].as_str().unwrap_or_default();
                    let streamed = std::mem::take(&mut self.thought);
                    self.think(whole.strip_prefix(&*streamed).unwrap_or(whole), out);
                }
                Some("tool_use") => {
                    let name = part["name"].as_str().unwrap_or_default();
                    let mut call = describe(&part["id"], name, &part["input"]);
                    call["sessionUpdate"] = json!("tool_call");
                    call["status"] = json!(match self.preset {
                        PermissionPreset::FullAccess => "in_progress",
                        // It may still have to ask.
                        _ => "pending",
                    });
                    self.calls.extend(part["id"].as_str().map(str::to_owned));
                    // The step ends the paragraph.
                    (self.said, self.pause) = (false, false);
                    out.to_client.push(self.update(call));
                }
                _ => {}
            }
        }
    }

    fn results(&self, frame: &Value, out: &mut Frames) {
        let parts = frame["message"]["content"].as_array().into_iter().flatten();
        for part in parts.filter(|part| part["type"] == "tool_result") {
            let failed = part["is_error"] == true;
            let text = match &part["content"] {
                Value::String(text) => text.clone(),
                content => {
                    let parts = content.as_array().into_iter().flatten();
                    let texts: Vec<&str> = parts.filter_map(|part| part["text"].as_str()).collect();
                    texts.join("\n")
                }
            };
            let mut update = json!({"sessionUpdate":"tool_call_update",
                "toolCallId":part["tool_use_id"],
                "status":if failed { "failed" } else { "completed" }});
            let details = &frame["tool_use_result"];
            // The change says more than "has been updated successfully".
            update["content"] = match changed(details).filter(|_| !failed) {
                Some(change) => json!([change]),
                None => json!([{"type":"content","content":{"type":"text","text":text}}]),
            };
            let code = if failed {
                text.strip_prefix("Exit code ")
                    .and_then(|rest| rest.lines().next()?.trim().parse::<i64>().ok())
            } else {
                details["stdout"].is_string().then_some(0)
            };
            if let Some(code) = code {
                update["rawOutput"] = json!({"exit_code":code});
            }
            out.to_client.push(self.update(update));
        }
    }

    /// The end of a turn, or of the attempt to resume a conversation it does not have.
    fn end(&mut self, frame: &Value, out: &mut Frames) {
        let said = frame["result"].as_str();
        let error = self.error.take().unwrap_or_default();
        if let Some(id) = self.opening.take() {
            let reason = said.or(frame["errors"][0].as_str());
            out.to_client.push(failure(&id, &error, reason));
            return;
        }
        // A message that came as the turn was ending has a turn of its own coming: it is part
        // of this one.
        if !self.unread.is_empty() && !self.cancelled && frame["subtype"] == "success" {
            return;
        }
        let Some(id) = self.prompt.take() else {
            return;
        };
        self.calls.clear();
        let stop = match frame["subtype"].as_str() {
            _ if std::mem::take(&mut self.cancelled) => "cancelled",
            Some("error_max_turns") => "max_turn_requests",
            Some("success") if frame["is_error"] != true => match frame["stop_reason"].as_str() {
                Some("max_tokens") => "max_tokens",
                _ => "end_turn",
            },
            _ => {
                let reason = said.or(frame["errors"][0].as_str());
                out.to_client.push(failure(&id, &error, reason));
                return;
            }
        };
        // Some answers, as those of its own commands, may only come here.
        if stop == "end_turn" && !self.said {
            self.say(said.unwrap_or_default(), out);
        }
        let count = |key: &str| frame["usage"][key].as_u64().unwrap_or(0);
        let usage = json!({
            "inputTokens":count("input_tokens") + count("cache_creation_input_tokens"),
            "cachedReadTokens":count("cache_read_input_tokens"),
            "outputTokens":count("output_tokens")});
        out.to_client
            .push(json!({"id":id,"result":{"stopReason":stop,"usage":usage}}));
    }
}

/// A part of the prompt as Claude Code reads it.
fn block(part: &Value) -> Option<Value> {
    match part["type"].as_str()? {
        "text" if part["text"] != "" => Some(json!({"type":"text","text":part["text"]})),
        "image" => Some(json!({"type":"image","source":{"type":"base64",
            "media_type":part["mimeType"],"data":part["data"]}})),
        _ => None,
    }
}

fn allow(input: &Value) -> Value {
    json!({"behavior":"allow","updatedInput":input})
}

fn deny(message: &str) -> Value {
    json!({"behavior":"deny","message":message})
}

fn reply(id: &str, answer: Value) -> Value {
    json!({"type":"control_response","response":{
        "subtype":"success","request_id":id,"response":answer}})
}

/// An error with the words by which [`crate::acp_agents`] tells what is wrong.
fn failure(id: &Value, error: &str, said: Option<&str>) -> Value {
    let said = said.unwrap_or("Claude Code failed");
    let has = |words: &[&str]| words.iter().any(|word| said.contains(word));
    let (code, message) = match error {
        "authentication_failed" | "oauth_org_not_allowed" => (-32000, said.into()),
        _ if has(&["/login", "Invalid API key"]) => (-32000, said.into()),
        "billing_error" => (-32603, format!("Insufficient balance: {said}")),
        "rate_limit" => (-32603, format!("Quota: {said}")),
        _ => (-32603, said.into()),
    };
    json!({"id":id,"error":{"code":code,"message":message}})
}

/// What kind of tool it is, and the file it is about.
fn about<'a>(tool: &str, input: &'a Value) -> (&'static str, Option<&'a str>) {
    let kind = match tool {
        "Read" => "read",
        "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => "edit",
        "Bash" | "PowerShell" => "execute",
        "Grep" | "Glob" => "search",
        "WebFetch" | "WebSearch" => "fetch",
        // Its own lists, and instructions to read.
        "TodoWrite" | "Skill" => "think",
        _ => "other",
    };
    let path = match kind {
        "read" | "edit" => input["file_path"]
            .as_str()
            .or(input["notebook_path"].as_str()),
        _ => None,
    };
    (kind, path)
}

/// A call as the shared protocol describes it, under D1V's name where the tool is the same.
fn describe(id: &Value, tool: &str, input: &Value) -> Value {
    let (kind, path) = about(tool, input);
    let name = match tool {
        "Grep" => "grep",
        "Glob" => "glob",
        "TodoWrite" => "todo",
        _ => tool,
    };
    let of = |key: &str| input[key].as_str().unwrap_or_default();
    let title = match tool {
        "WebFetch" => format!("Fetch {}", of("url")),
        "WebSearch" => format!("Search the web for {}", of("query")),
        "Skill" => format!("Use the skill {}", of("skill")),
        "Agent" | "Task" => format!("Start an agent: {}", of("description")),
        "ExitPlanMode" => "Carry out the plan".into(),
        _ => tool.into(),
    };
    let mut call = json!({"toolCallId":id,"name":name,"title":title,"kind":kind,"rawInput":input});
    if let Some(path) = path {
        call["locations"] = json!([{"path":path}]);
        if let Some(edits) = input["edits"].as_array() {
            let diff = |edit: &Value| {
                json!({"type":"diff","path":path,
                "oldText":edit["old_string"],"newText":edit["new_string"]})
            };
            call["content"] = edits.iter().map(diff).collect();
        }
    }
    call
}

/// The change an edit reports, with the whole file before and after it.
fn changed(details: &Value) -> Option<Value> {
    let (path, old, new) = if let Some(path) = details["notebook_path"].as_str() {
        let new = details["updated_file"].as_str()?;
        (path, details["original_file"].as_str()?, new.to_owned())
    } else {
        let path = details["filePath"].as_str()?;
        let old = details["originalFile"].as_str();
        if let Some(content) = details["content"].as_str() {
            // Without the old text, only a new file is known to have had none.
            let old = old.or((details["type"] == "create").then_some(""))?;
            (path, old, content.to_owned())
        } else {
            let (from, to) = (
                details["oldString"].as_str()?,
                details["newString"].as_str()?,
            );
            let old = old?;
            let count = match details["replaceAll"] == true {
                true => usize::MAX,
                false => 1,
            };
            (path, old, old.replacen(from, to, count))
        }
    };
    Some(json!({"type":"diff","path":path,"oldText":old,"newText":new}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_is_trusted_with_the_one_it_is_in() {
        let projects = json!({"/work":{"hasTrustDialogAccepted":true},
            "/other":{"hasTrustDialogAccepted":false}});
        assert!(trusts(&projects, Path::new("/work/app")));
        assert!(trusts(&projects, Path::new("/work")));
        assert!(!trusts(&projects, Path::new("/workshop")));
        assert!(!trusts(&projects, Path::new("/other")));
        assert!(!trusts(&Value::Null, Path::new("/work")));
    }

    fn bridge(preset: PermissionPreset) -> Bridge {
        let mut bridge = Bridge {
            session: "s".into(),
            cwd: "/w".into(),
            preset,
            ..Default::default()
        };
        bridge.outgoing(json!({"id":7,"method":"session/prompt",
            "params":{"prompt":[{"type":"text","text":"go"}]}}));
        bridge
    }

    /// What clients are told, as (kind of update, its text or status).
    fn told(bridge: &mut Bridge, frames: Vec<Value>) -> Vec<(String, String)> {
        let frames = frames
            .into_iter()
            .flat_map(|f| bridge.incoming(f).to_client);
        let word = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        frames
            .map(|frame| {
                let update = &frame["params"]["update"];
                match update["status"].as_str() {
                    Some(status) => (word(&update["toolCallId"]), status.into()),
                    None if update.is_null() => (word(&frame["result"]["stopReason"]), "".into()),
                    None => (
                        word(&update["sessionUpdate"]),
                        word(&update["content"]["text"]),
                    ),
                }
            })
            .collect()
    }

    fn text(text: &str) -> Value {
        json!({"type":"stream_event","parent_tool_use_id":null,"event":{
            "type":"content_block_delta","delta":{"type":"text_delta","text":text}}})
    }

    fn whole(parent: Value, part: Value) -> Value {
        json!({"type":"assistant","parent_tool_use_id":parent,"message":{"content":[part]}})
    }

    fn asks(tool: &str, input: Value) -> Value {
        json!({"type":"control_request","request_id":"r","request":{"subtype":"can_use_tool",
            "tool_name":tool,"input":input,"tool_use_id":"t",
            "permission_suggestions":[{"type":"setMode","mode":"acceptEdits"}]}})
    }

    #[test]
    fn a_message_is_told_once_and_subagents_keep_theirs() {
        let mut bridge = bridge(PermissionPreset::Ask);
        let start = json!({"type":"stream_event","event":{"type":"message_start"}});
        let run = json!({"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}});
        let said = |text: &str| json!({"type":"text","text":text});
        let frames = vec![
            start.clone(),
            text("Hel"),
            text("lo"),
            whole(Value::Null, said("Hello")),
            start,
            text("Next"),
            whole(Value::Null, said("Next one")),
            whole(json!("t0"), said("for the agent")),
            whole(json!("t0"), run),
            json!({"type":"user","parent_tool_use_id":"t0","message":{"content":[
                {"type":"tool_result","tool_use_id":"t1","content":"a"}]}}),
            json!({"type":"something_new"}),
            text("Done"),
            json!({"type":"result","subtype":"success","result":"Done"}),
        ];
        let expected = [
            ("agent_message_chunk", "Hel"),
            ("agent_message_chunk", "lo"),
            ("agent_message_chunk", "\n\nNext"),
            ("agent_message_chunk", " one"),
            ("t1", "pending"),
            ("t1", "completed"),
            ("agent_message_chunk", "Done"),
            ("end_turn", ""),
        ];
        let expected = expected.map(|(a, b)| (a.to_owned(), b.to_owned()));
        assert_eq!(told(&mut bridge, frames), expected);
    }

    #[test]
    fn a_heartbeat_is_not_a_tool_call() {
        let mut bridge = bridge(PermissionPreset::FullAccess);
        let run = json!({"type":"tool_use","id":"t1","name":"Bash","input":{"command":"sleep 90"}});
        let progress = |id: &str| {
            json!({"type":"tool_progress","tool_use_id":id,
            "tool_name":"Bash","parent_tool_use_id":null,"elapsed_time_seconds":30})
        };
        let frames = vec![
            whole(Value::Null, run),
            progress("t1-heartbeat-0"),
            progress("t1"),
            progress("t1-heartbeat-1"),
        ];
        let call = ("t1".to_owned(), "in_progress".to_owned());
        assert_eq!(told(&mut bridge, frames), [call.clone(), call]);
    }

    #[test]
    fn accept_edits_covers_plain_edits_in_the_folder_only() {
        let accepted = |preset, tool: &str, input: Value, reason: Value| {
            let mut frame = asks(tool, input);
            frame["request"]["decision_reason"] = reason;
            let out = bridge(preset).incoming(frame);
            assert_eq!(out.to_agent.len() + out.to_client.len(), 1);
            !out.to_agent.is_empty()
        };
        let edits = PermissionPreset::AcceptEdits;
        let file = |path: &str| json!({"file_path":path,"content":"x"});
        assert!(accepted(edits, "Write", file("/w/a/b.txt"), Value::Null));
        assert!(!accepted(
            PermissionPreset::Ask,
            "Write",
            file("/w/a.txt"),
            Value::Null
        ));
        for path in [
            "/x/a.txt",
            "/w/../x",
            "/w/.git/config",
            "/w/.Claude/settings.json",
        ] {
            assert!(!accepted(edits, "Write", file(path), Value::Null), "{path}");
        }
        assert!(!accepted(edits, "Write", file("/w/a.txt"), json!("a link")));
        assert!(!accepted(
            edits,
            "Bash",
            json!({"command":"rm a"}),
            Value::Null
        ));
    }

    #[test]
    fn every_request_gets_an_answer() {
        let mut bridge = bridge(PermissionPreset::Ask);
        let request =
            json!({"type":"control_request","request_id":"x","request":{"subtype":"new"}});
        let answer = &bridge.incoming(request).to_agent[0]["response"];
        assert_eq!(
            (&answer["subtype"], &answer["request_id"]),
            (&json!("error"), &json!("x"))
        );

        let answer = &bridge.incoming(asks("AskUserQuestion", json!({}))).to_agent[0]["response"];
        assert_eq!(answer["response"]["behavior"], "deny");
        assert!(
            answer["response"]["message"]
                .as_str()
                .unwrap()
                .contains("in your reply")
        );

        for (option, behavior) in [("allow", "allow"), ("deny", "deny")] {
            let asked = bridge.incoming(asks("Bash", json!({"command":"make"})));
            assert_eq!(asked.to_client[0]["params"]["toolCall"]["kind"], "execute");
            let out = bridge.outgoing(json!({"id":"r","result":{"outcome":{"optionId":option}}}));
            let answer = &out.to_agent[0]["response"]["response"];
            assert_eq!(answer["behavior"], behavior);
            assert_eq!(
                answer["updatedInput"]["command"] == "make",
                option == "allow"
            );
        }
        // What the user wrote is the reason it reads.
        bridge.incoming(asks("Bash", json!({"command":"make"})));
        let out = bridge.outgoing(json!({"id":"r","result":{
            "outcome":{"optionId":"deny"},"_meta":{"feedback":"use ninja"}}}));
        let message = &out.to_agent[0]["response"]["response"]["message"];
        assert!(message.as_str().unwrap().contains("use ninja"));
        // D1V could not make sense of it: that is no permission.
        bridge.incoming(asks("Bash", json!({"command":"make"})));
        let out = bridge.outgoing(json!({"id":"r","error":{"code":-32601}}));
        assert_eq!(out.to_agent[0]["response"]["response"]["behavior"], "deny");
    }

    #[test]
    fn a_turn_ends_with_its_usage_or_the_reason() {
        let end = |error: Option<&str>, result: Value| {
            let mut bridge = bridge(PermissionPreset::Ask);
            if let Some(error) = error {
                let mut frame = whole(Value::Null, json!({"type":"text","text":"why"}));
                frame["error"] = json!(error);
                assert_eq!(bridge.incoming(frame), Frames::default());
            }
            bridge.incoming(result).to_client.pop().unwrap()
        };
        let done = end(
            None,
            json!({"type":"result","subtype":"success","result":"x","usage":{"input_tokens":1,
                "cache_creation_input_tokens":2,"cache_read_input_tokens":4,"output_tokens":8}}),
        );
        let usage = json!({"inputTokens":3,"cachedReadTokens":4,"outputTokens":8});
        assert_eq!(
            done["result"],
            json!({"stopReason":"end_turn","usage":usage})
        );
        let turns = end(
            None,
            json!({"type":"result","subtype":"error_max_turns","is_error":true}),
        );
        assert_eq!(turns["result"]["stopReason"], "max_turn_requests");
        let failed = |error, said: &str| {
            end(
                error,
                json!({"type":"result","subtype":"success","is_error":true,"result":said}),
            )["error"]
                .clone()
        };
        assert_eq!(
            failed(None, "Not logged in · Please run /login")["code"],
            -32000
        );
        let limit = failed(Some("rate_limit"), "You've hit your limit");
        assert!(limit["message"].as_str().unwrap().starts_with("Quota"));
    }

    #[test]
    fn cancelling_only_interrupts_a_running_turn() {
        let cancel = json!({"method":"session/cancel"});
        let mut bridge = bridge(PermissionPreset::Ask);
        let out = bridge.outgoing(cancel.clone());
        assert_eq!(out.to_agent[0]["request"]["subtype"], "interrupt");
        let ended = json!({"type":"result","subtype":"error_during_execution","is_error":true});
        let out = bridge.incoming(ended);
        assert_eq!(out.to_client[0]["result"]["stopReason"], "cancelled");
        assert_eq!(bridge.outgoing(cancel), Frames::default());
    }

    #[test]
    fn an_edit_shows_the_whole_change() {
        let edit = json!({"filePath":"/w/a","oldString":"b","newString":"B",
            "originalFile":"a\nb\nb\n","replaceAll":false});
        assert_eq!(changed(&edit).unwrap()["newText"], "a\nB\nb\n");
        let new = json!({"type":"create","filePath":"/w/a","content":"x","originalFile":null});
        assert_eq!(changed(&new).unwrap()["oldText"], "");
        assert_eq!(changed(&json!({"stdout":"x"})), None);
    }

    #[test]
    fn our_servers_are_written_as_it_reads_them() {
        assert!(servers(&[]).is_none());
        let tool = json!({"name":"d1v","command":"/d1v","args":["mcp"],
            "env":[{"name":"KEY","value":"v"}]});
        let file = servers(&[tool]).unwrap();
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(file.path()).unwrap()).unwrap();
        let server = json!({"command":"/d1v","args":["mcp"],"env":{"KEY":"v"}});
        assert_eq!(written, json!({"mcpServers":{"d1v":server}}));
    }

    #[test]
    fn variables_of_another_session_are_left_out() {
        for name in [
            "CLAUDECODE",
            "CLAUDE_CODE_ENTRYPOINT",
            "CLAUDE_CODE_SIMPLE",
            "CLAUDE_EFFORT",
        ] {
            assert!(!inherited(OsStr::new(name)), "{name}");
        }
        for name in [
            "PATH",
            "ANTHROPIC_API_KEY",
            "CLAUDE_CONFIG_DIR",
            "CLAUDE_CODE_USE_BEDROCK",
        ] {
            assert!(inherited(OsStr::new(name)), "{name}");
        }
        let id = uuid();
        assert_eq!(
            id.split('-').map(str::len).collect::<Vec<_>>(),
            [8, 4, 4, 4, 12]
        );
    }
}

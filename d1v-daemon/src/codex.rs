//! Makes Codex's app server look like the Agent Client Protocol to [`crate::acp_agents`].
//!
//! `codex app-server` is what Codex's own apps drive: requests, notifications and questions as
//! lines of JSON. It stays the user's Codex, with its prompt, settings, `AGENTS.md` and MCP
//! servers. Only what decides about permissions is set here.
//!
//! Unless everything is allowed, commands run in Codex's read-only sandbox, where they can
//! neither write nor use the network. One that needs more is asked about and then runs outside
//! of it. So reading needs no question, and nobody has to guess from its text what a command does.
//!
//! What Codex remembers as always allowed would run outside the sandbox without a question:
//! rules, hooks that answer for the user, and tools of MCP servers. Rules cannot be turned off,
//! so Codex gets a home folder that has everything of the real one but them. The rest is
//! overridden for the conversation.
use crate::{
    acp_agents::shown,
    local_agents,
    whole::{Dialect, Frames, Launch},
};
use d1v_proto::PermissionPreset;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    collections::VecDeque,
    io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::process::Command;

const RULES: &str = "codex rules";
const PRESET: &str = "codex preset";
const OUTDATED: &str = "codex outdated";
const TOO_LONG: &str = "codex context";
const NO_MODEL: &str = "codex model";
const BUSY: &str = "codex busy";

/// Codex says itself when to ask, but not for the kind of asking used here. It only notices by
/// itself that its sandbox has stopped a command when that fails at once.
const ESCALATE: &str = "\
Commands run in a sandbox that can only read files and has no network. To run one that needs \
more, set `sandbox_permissions` to `require_escalated` and put a short question into \
`justification`: the user is asked, and once allowed the command runs outside the sandbox. Do \
so right away for commands that write files (builds, tests, installs, commits) or use the \
network, and again for one that failed because of the sandbox, instead of reporting that \
failure. Your tool for patches asks by itself.";

/// What the user is told for an error this module has named.
pub fn words(message: &str) -> Option<&'static str> {
    Some(match message {
        RULES => {
            "Codex has rules that let it run commands without asking, and D1V cannot set them \
             aside here. Remove them (the folder rules in ~/.codex or in the project's .codex), \
             or choose full access for this session."
        }
        PRESET => {
            "Codex did not accept this session's permissions, so nothing was run. Its settings \
             may be managed by an organization."
        }
        OUTDATED => "This version of Codex is too old for D1V. Update Codex and try again.",
        TOO_LONG => "The conversation is too long for this Codex model. Start a new session.",
        NO_MODEL => "Codex does not offer this model to your account. Select another model.",
        BUSY => "Codex's servers are overloaded. Try again later.",
        _ => return None,
    })
}

/// Sets up `command` to run Codex for the session.
pub fn serve(command: &mut Command, launch: &Launch) -> Box<dyn Dialect> {
    // Those of a Codex session that this daemon may have been started from.
    for name in [
        "CODEX_SANDBOX",
        "CODEX_SANDBOX_NETWORK_DISABLED",
        "CODEX_PERMISSION_PROFILE",
        "CODEX_THREAD_ID",
        "CODEX_SESSION_ID",
        "CODEX_TOOL_CALL_ID",
        "CODEX_INTERNAL_ORIGINATOR_OVERRIDE",
        "CODEX_EXEC_SERVER_URL",
    ] {
        command.env_remove(name);
    }
    let home = local_agents::config("codex");
    let account = local_agents::active("codex");
    if account != "default" {
        command
            .env("CODEX_HOME", &home)
            .env_remove("OPENAI_API_KEY")
            .env_remove("CODEX_API_KEY");
    }
    let mut bridge = Bridge {
        cwd: launch.cwd.to_owned(),
        preset: launch.preset,
        aside: launch.aside.is_some(),
        model: Some(launch.model.to_owned()).filter(|model| model != "default"),
        tools: servers(launch.tools),
        ..Default::default()
    };
    if launch.preset != PermissionPreset::FullAccess && has_rules(&home) {
        let place = d1v_core::Paths::default_root().join("codex").join(account);
        match without_rules(&home, &place) {
            Ok(()) => {
                command.env("CODEX_HOME", &place);
                if std::env::var_os("CODEX_SQLITE_HOME").is_none() {
                    command.env("CODEX_SQLITE_HOME", &home);
                }
                bridge.homes = Some((home, place));
            }
            Err(error) => {
                tracing::warn!(%error, "could not set Codex's rules aside");
                bridge.refusal = Some(RULES);
            }
        }
    }
    command.arg("app-server");
    Box::new(bridge)
}

/// Whether Codex would find rules in this folder.
fn has_rules(folder: &Path) -> bool {
    let files = std::fs::read_dir(folder.join("rules"));
    files
        .into_iter()
        .flatten()
        .flatten()
        .any(|file| file.path().extension().is_some_and(|kind| kind == "rules"))
}

/// Makes `place` a Codex home of links to everything in `home` but its rules, so sign-in,
/// settings and conversations stay the same ones.
fn without_rules(home: &Path, place: &Path) -> io::Result<()> {
    let home = home.canonicalize()?;
    // Without this file the sign-in is in the keychain, under the name of the folder.
    if !home.join("auth.json").is_file() {
        return Err(io::Error::other("the sign-in is not in a file"));
    }
    std::fs::create_dir_all(home.join("sessions"))?;
    std::fs::create_dir_all(place)?;
    if place.join("rules").symlink_metadata().is_ok() {
        return Err(io::Error::other("the folder has rules of its own"));
    }
    for entry in std::fs::read_dir(&home)? {
        let name = entry?.file_name();
        // Its databases are found by another variable.
        if name == "rules" || name.to_string_lossy().contains(".sqlite") {
            continue;
        }
        let (target, link) = (home.join(&name), place.join(&name));
        match std::fs::read_link(&link) {
            Ok(old) if old == target => continue,
            Ok(_) => std::fs::remove_file(&link)?,
            // Codex made it before there was one in the real home.
            Err(_) if link.exists() => continue,
            Err(_) => {}
        }
        match symlink(&target, &link) {
            // Another session was faster.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            done => done?,
        }
    }
    // A sign-in that was renewed in a copy would end the one in the real home.
    match std::fs::read_link(place.join("auth.json")) {
        Ok(_) => Ok(()),
        Err(_) => Err(io::Error::other("the sign-in is not shared")),
    }
}

#[cfg(unix)]
fn symlink(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn symlink(target: &Path, link: &Path) -> io::Result<()> {
    if target.is_dir() {
        std::os::windows::fs::symlink_dir(target, link)
    } else {
        std::os::windows::fs::symlink_file(target, link)
    }
}

/// D1V's servers as Codex's settings have them.
fn servers(tools: &[Value]) -> Value {
    let mut servers = json!({});
    for tool in tools {
        let mut env = json!({});
        for item in tool["env"].as_array().into_iter().flatten() {
            env[item["name"].as_str().unwrap_or_default()] = item["value"].clone();
        }
        servers[tool["name"].as_str().unwrap_or_default()] =
            // A call waits for the user's answer, for which the usual minute can be short.
            json!({"command":tool["command"],"args":tool["args"],"env":env,
                   "tool_timeout_sec":86_400});
    }
    servers
}

// The ids of our own requests; those of the caller are numbers.
const ACCOUNT: &str = "d1v-account";
const CONFIG: &str = "d1v-config";
const HOOKS: &str = "d1v-hooks";
const THREAD: &str = "d1v-thread";
const TURN: &str = "d1v-turn";
const STOP: &str = "d1v-stop";
const STEER: &str = "d1v-steer";

#[derive(Default)]
struct Bridge {
    cwd: PathBuf,
    preset: PermissionPreset,
    aside: bool,
    model: Option<String>,
    tools: Value,
    /// The real home and the one without rules, when that is used.
    homes: Option<(PathBuf, PathBuf)>,
    /// Why no conversation may be opened.
    refusal: Option<&'static str>,
    /// The request that greets Codex.
    hello: Value,
    /// The request to open a conversation, answered after several of our own.
    opening: Value,
    /// The user's settings, as they are in the session's folder.
    config: Value,
    thread: String,
    /// The request whose turn is running, and Codex's id of the turn.
    prompt: Option<Value>,
    turn: String,
    /// What was added to the running turn: sent and not yet answered, and waiting for the
    /// turn to have an id.
    steering: VecDeque<Value>,
    waiting: Vec<Value>,
    /// The end of a turn, held until Codex has answered about what was added.
    ended: Option<Value>,
    /// Tokens of each conversation, before the turn and now. Subagents have their own.
    tokens: HashMap<String, ([u64; 3], [u64; 3])>,
    /// Questions of Codex, by id: whether each is about the tool of an MCP server.
    asked: HashMap<String, bool>,
    /// Changes and tools that have started: a question about one only refers to it.
    open: Vec<(String, Value)>,
    /// How much of each message has been passed on.
    streamed: HashMap<String, usize>,
    /// Whether there was text since the last step.
    said: bool,
    thought: bool,
    /// Since when the turn has only been reconnecting. Codex waits for a network forever.
    stalled: Option<Instant>,
}

/// How long a turn may do nothing but reconnect before it is ended with the reason.
const STALL: Duration = Duration::from_secs(60);

fn request(id: impl Into<Value>, method: &str, params: Value) -> Value {
    json!({"id":id.into(),"method":method,"params":params})
}

fn input(prompt: &Value) -> Vec<Value> {
    let parts = prompt.as_array().into_iter().flatten();
    parts
        .map(|part| match (part["data"].as_str(), &part["mimeType"]) {
            (Some(data), Value::String(kind)) => {
                json!({"type":"image","url":format!("data:{kind};base64,{data}")})
            }
            _ => json!({"type":"text","text":part["text"]}),
        })
        .collect()
}

fn failure(id: &Value, message: &str) -> Value {
    json!({"id":id,"error":{"code":-32603,"message":message}})
}

impl Dialect for Bridge {
    fn outgoing(&mut self, frame: Value) -> Frames {
        let mut out = Frames::default();
        let id = &frame["id"];
        let params = &frame["params"];
        match frame["method"].as_str() {
            Some("initialize") => {
                self.hello = id.clone();
                let client =
                    json!({"name":"d1v","title":"D1V","version":env!("CARGO_PKG_VERSION")});
                // Asking after the sandbox has stopped a command is behind this flag.
                let able = json!({"experimentalApi":true,"requestAttestation":false});
                let params = json!({"clientInfo":client,"capabilities":able});
                out.to_agent.push(request(id.clone(), "initialize", params));
            }
            Some("session/new" | "session/resume") => match self.refusal {
                Some(reason) => out.to_client.push(failure(id, reason)),
                None => {
                    self.opening = json!({"id":id,"thread":params["sessionId"]});
                    let params = json!({"refreshToken":false});
                    out.to_agent.push(request(ACCOUNT, "account/read", params));
                }
            },
            // It was given with the conversation.
            Some("session/set_model") => out.to_client.push(json!({"id":id,"result":{}})),
            Some("session/prompt") => {
                self.prompt = Some(id.clone());
                self.turn.clear();
                for (before, now) in self.tokens.values_mut() {
                    *before = *now;
                }
                let params = self.turn(&params["prompt"]);
                out.to_agent.push(request(TURN, "turn/start", params));
            }
            Some("session/steer") if self.prompt.is_some() => {
                let parts = frame["params"]["prompt"].clone();
                match self.turn.is_empty() {
                    true => self.waiting.push(parts),
                    false => self.steer(parts, &mut out),
                }
            }
            Some("session/cancel") if self.prompt.is_some() && !self.turn.is_empty() => {
                let params = json!({"threadId":self.thread,"turnId":self.turn});
                out.to_agent.push(request(STOP, "turn/interrupt", params));
            }
            Some(_) => {}
            None => {
                if let Some(tool) = self.asked.remove(&id.to_string()) {
                    let allowed = frame["result"]["outcome"]["optionId"] == "allow";
                    let answer = if allowed { "accept" } else { "decline" };
                    let result = match tool {
                        true => json!({"action":answer,"content":null,"_meta":null}),
                        false => json!({"decision":answer}),
                    };
                    out.to_agent.push(json!({"id":id,"result":result}));
                    // The answer has no room for the reason, and Codex goes on to its next
                    // step at once: it is added to the running turn right behind it.
                    if let Some(said) = frame["result"]["_meta"]["feedback"].as_str() {
                        let parts = json!([{"type":"text","text":said}]);
                        match self.turn.is_empty() {
                            true => self.waiting.push(parts),
                            false => self.steer(parts, &mut out),
                        }
                    }
                }
            }
        }
        out
    }

    fn incoming(&mut self, frame: Value) -> Frames {
        let mut out = Frames::default();
        match (frame["method"].as_str(), frame.get("id")) {
            (Some(method), Some(id)) => self.question(method, id, &frame["params"], &mut out),
            (Some("error"), None) => self.trouble(&frame["params"], Instant::now(), &mut out),
            (Some(method), None) => {
                let updates = self.event(method, &frame["params"]);
                out.to_client.extend(updates);
            }
            (None, _) => self.answer(&frame, &mut out),
        }
        out
    }
}

impl Bridge {
    /// When Codex asks. `granular` lets it ask again once its sandbox has stopped a command.
    /// Permissions for the rest of a turn are never asked for: commands would then go unasked.
    fn policy(&self) -> Value {
        match self.preset {
            // `never` would refuse commands like `rm -rf`. D1V answers these questions with yes.
            PermissionPreset::FullAccess => json!("on-request"),
            PermissionPreset::ReadOnly => json!("never"),
            _ => json!({"granular":{"sandbox_approval":true,"rules":true,"skill_approval":true,
                "request_permissions":false,"mcp_elicitations":true}}),
        }
    }

    fn sandbox(&self) -> Value {
        match self.preset {
            PermissionPreset::FullAccess => json!({"type":"dangerFullAccess"}),
            _ => json!({"type":"readOnly","networkAccess":false}),
        }
    }

    /// Settings for this conversation only, over those of the user.
    fn settings(&self, hooks: &Value) -> Value {
        let mut settings = json!({});
        if self.preset != PermissionPreset::FullAccess {
            for part in ["mcp_servers", "plugins", "apps"] {
                if let Some(changed) = asking(&self.config[part]) {
                    settings[part] = changed;
                }
            }
            // Input for a command that was allowed is a command too.
            settings["features"] =
                json!({"write_stdin_approval":true,"tool_call_mcp_elicitation":true});
            if self.preset == PermissionPreset::ReadOnly {
                // They are commands, outside the sandbox.
                settings["features"]["hooks"] = json!(false);
            } else {
                settings["hooks"] = json!({"state":self.hooks(hooks)});
            }
        }
        for (name, server) in self.tools.as_object().into_iter().flatten() {
            settings["mcp_servers"][name.as_str()] = server.clone();
        }
        settings
    }

    /// The user's hooks, except those that answer questions of permission. Codex knows the ones
    /// the user trusts by the path of their file, which is another one in the home without rules.
    fn hooks(&self, found: &Value) -> Value {
        let mut state = json!({});
        let folders = found["data"].as_array().into_iter().flatten();
        for hook in folders.flat_map(|folder| folder["hooks"].as_array().into_iter().flatten()) {
            let key = hook["key"].as_str().unwrap_or_default();
            if hook["eventName"] == "permissionRequest" {
                state[key] = json!({"enabled":false});
            } else if let Some((home, place)) = &self.homes
                && let Some(rest) = key.strip_prefix(&*real(place).to_string_lossy())
                && let Some(known) = [home.clone(), real(home)].iter().find_map(|home| {
                    let key = format!("{}{rest}", home.display());
                    self.config["hooks"]["state"].get(key)
                })
            {
                state[key] = known.clone();
            }
        }
        state
    }

    /// Whether a project the user trusts has rules, which cannot be set aside.
    fn project_rules(&self, config: &Value) -> bool {
        let layers = config["layers"].as_array().into_iter().flatten();
        layers
            .filter(|layer| layer["disabledReason"].is_null())
            .filter_map(|layer| layer["name"]["dotCodexFolder"].as_str())
            .any(|folder| has_rules(Path::new(folder)))
    }

    fn thread(&self, hooks: &Value) -> Value {
        let resume = &self.opening["thread"];
        let mode = match self.preset {
            PermissionPreset::FullAccess => "danger-full-access",
            _ => "read-only",
        };
        let mut params = json!({"cwd":self.cwd,"approvalPolicy":self.policy(),
            "approvalsReviewer":"user","sandbox":mode,"config":self.settings(hooks)});
        if matches!(
            self.preset,
            PermissionPreset::Ask | PermissionPreset::AcceptEdits
        ) {
            // It takes the place of what the user has set.
            let own = self.config["developer_instructions"].as_str();
            let all: Vec<&str> = own.into_iter().chain([ESCALATE]).collect();
            params["developerInstructions"] = json!(all.join("\n\n"));
        }
        if let Some(model) = &self.model {
            params["model"] = json!(model);
        }
        if !resume.is_string() {
            params["ephemeral"] = json!(self.aside);
            return request(THREAD, "thread/start", params);
        }
        if self.model.is_none() {
            // Otherwise it would keep the one of the last turn.
            params["model"] = self.config["model"].clone();
        }
        params["threadId"] = resume.clone();
        params["excludeTurns"] = json!(true);
        request(THREAD, "thread/resume", params)
    }

    fn turn(&self, prompt: &Value) -> Value {
        let mut params = json!({"threadId":self.thread,"input":input(prompt),
            "approvalPolicy":self.policy(),"approvalsReviewer":"user",
            "sandboxPolicy":self.sandbox()});
        if let Some(model) = &self.model {
            params["model"] = json!(model);
        }
        // A spoken, read-only guide asks for a single visual cue. Keep the
        // model and explicit configuration intact for other kinds of work.
        if self.model.as_deref() == Some("gpt-6-luna")
            && self.config["model_reasoning_effort"].is_null()
            && params["input"][0]["text"]
                .as_str()
                .is_some_and(|s| s.starts_with("[Voice command] ") && s.contains("\nGuide only."))
        {
            params["effort"] = json!("low");
        }
        // What it thinks is only summed up on request.
        if self.config["model_reasoning_summary"].is_null() {
            params["summary"] = json!("auto");
        }
        params
    }

    /// A response to one of our requests.
    fn answer(&mut self, frame: &Value, out: &mut Frames) {
        let result = &frame["result"];
        let id = &frame["id"];
        if *id == self.hello && !id.is_null() {
            self.hello = Value::Null;
            out.to_agent.push(json!({"method":"initialized"}));
            out.to_client.push(match frame.get("error") {
                Some(error) => json!({"id":id,"error":error}),
                None => json!({"id":id,"result":{}}),
            });
            return;
        }
        let opening = self.opening["id"].clone();
        let step = id.as_str().unwrap_or_default();
        if step == STEER {
            let Some(parts) = self.steering.pop_front() else {
                return;
            };
            if frame.get("error").is_some() && self.prompt.is_some() {
                // The turn had ended: what was added gets one more, as part of this one.
                self.ended = None;
                self.turn.clear();
                let params = self.turn(&parts);
                out.to_agent.push(request(TURN, "turn/start", params));
            } else if self.steering.is_empty()
                && let Some(turn) = self.ended.take()
            {
                out.to_client.extend(self.finished(&turn));
            }
            return;
        }
        if let Some(error) = frame.get("error") {
            match step {
                ACCOUNT | CONFIG | HOOKS | THREAD => {
                    out.to_client
                        .push(json!({"id":opening,"error":reason(error)}));
                }
                TURN => {
                    if let Some(id) = self.prompt.take() {
                        out.to_client.push(json!({"id":id,"error":reason(error)}));
                    }
                }
                _ => {}
            }
            return;
        }
        match step {
            ACCOUNT if result["account"].is_null() && result["requiresOpenaiAuth"] == true => {
                let error = json!({"code":-32000,"message":"not signed in"});
                out.to_client.push(json!({"id":opening,"error":error}));
            }
            ACCOUNT => {
                let params = json!({"cwd":self.cwd,"includeLayers":true});
                out.to_agent.push(request(CONFIG, "config/read", params));
            }
            CONFIG => {
                self.config = result["config"].clone();
                match self.preset {
                    PermissionPreset::FullAccess => out.to_agent.push(self.thread(&Value::Null)),
                    _ if self.project_rules(result) => {
                        out.to_client.push(failure(&opening, RULES));
                    }
                    _ => {
                        let params = json!({"cwds":[self.cwd]});
                        out.to_agent.push(request(HOOKS, "hooks/list", params));
                    }
                }
            }
            HOOKS => out.to_agent.push(self.thread(result)),
            THREAD => {
                // An organization can restrict what may be chosen.
                let kept = holds(&self.policy(), &result["approvalPolicy"])
                    && holds(&self.sandbox(), &result["sandbox"])
                    && result["approvalsReviewer"] == "user";
                if !kept {
                    out.to_client.push(failure(&opening, PRESET));
                    return;
                }
                let thread = result["thread"]["id"].as_str().unwrap_or_default();
                self.thread = thread.into();
                out.to_client
                    .push(json!({"id":opening,"result":{"sessionId":thread}}));
            }
            TURN => {
                self.turn = result["turn"]["id"].as_str().unwrap_or_default().into();
                for parts in std::mem::take(&mut self.waiting) {
                    self.steer(parts, out);
                }
            }
            _ => {}
        }
    }

    /// A request of Codex. Subagents ask here too, with a conversation of their own.
    fn question(&mut self, method: &str, id: &Value, params: &Value, out: &mut Frames) {
        let item = params["itemId"].as_str().unwrap_or_default();
        let (call, tool) = match method {
            "item/commandExecution/requestApproval" => {
                let host = &params["networkApprovalContext"]["host"];
                let command = match (params["command"].as_str(), host.as_str()) {
                    (_, Some(host)) => format!("Use the network: {host}"),
                    (Some(command), _) => inner(command),
                    _ => "Send input to a running command".into(),
                };
                let mut call = json!({"toolCallId":item,"kind":"execute","title":command,
                    "rawInput":{"command":command}});
                // Its own words for every command that the sandbox has stopped say nothing.
                if let Some(why) = params["reason"].as_str()
                    && !why.starts_with("command failed; retry")
                {
                    call["rawInput"]["justification"] = json!(why);
                }
                (call, false)
            }
            "item/fileChange/requestApproval" => {
                let known = self.open.iter().find(|(id, _)| id == item);
                let mut call = match known {
                    Some((_, call)) => call.clone(),
                    None => json!({"toolCallId":item,"kind":"edit","title":"Change files",
                        "locations":[]}),
                };
                if params["grantRoot"].is_string()
                    && let Some(places) = call["locations"].as_array_mut()
                {
                    places.push(json!({"path":params["grantRoot"]}));
                }
                (call, false)
            }
            "mcpServer/elicitation/request"
                if params["_meta"]["codex_approval_kind"] == "mcp_tool_call" =>
            {
                let meta = &params["_meta"];
                let name = tool_name(&params["serverName"], &meta["tool_name"]);
                let known = self.open.iter().rev().find(|(_, call)| {
                    call["name"] == name.as_str()
                        && (meta["tool_params"].is_null()
                            || call["rawInput"] == meta["tool_params"])
                });
                let call = match known {
                    Some((_, call)) => call.clone(),
                    None => json!({"toolCallId":format!("question-{id}"),"kind":"other",
                        "name":name,"title":name,"rawInput":meta["tool_params"]}),
                };
                (call, true)
            }
            _ => {
                let answer = match method {
                    // Questions to the user are not ours to answer. It can ask in its reply.
                    "item/tool/requestUserInput" => json!({"answers":{}}),
                    "mcpServer/elicitation/request" => {
                        json!({"action":"decline","content":null,"_meta":null})
                    }
                    "item/permissions/requestApproval" => json!({"permissions":{},"scope":"turn"}),
                    _ => {
                        let error = json!({"code":-32601,"message":"Method not found"});
                        out.to_agent.push(json!({"id":id,"error":error}));
                        return;
                    }
                };
                out.to_agent.push(json!({"id":id,"result":answer}));
                return;
            }
        };
        self.asked.insert(id.to_string(), tool);
        self.step();
        let options = json!([{"optionId":"allow","kind":"allow_once"},
            {"optionId":"decline","kind":"reject_once"}]);
        out.to_client.push(request(
            id.clone(),
            "session/request_permission",
            json!({"sessionId":self.thread,"toolCall":call,"options":options}),
        ));
    }

    fn event(&mut self, method: &str, params: &Value) -> Vec<Value> {
        let item = &params["item"];
        let ours = params["threadId"] == self.thread.as_str();
        // Anything the model does means it was reached again.
        if ours && method.starts_with("item/") {
            self.stalled = None;
        }
        match method {
            "thread/tokenUsage/updated" => self.count(params),
            "turn/started" if ours && self.prompt.is_some() => {
                self.turn = params["turn"]["id"].as_str().unwrap_or_default().into();
            }
            "turn/completed" if ours && params["turn"]["id"] == self.turn.as_str() => {
                return self.finished(&params["turn"]).into_iter().collect();
            }
            "item/started" | "item/completed" => {
                let call = self.call(item, method == "item/completed");
                // A question about a subagent's change comes here, but its steps do not.
                if let Some(call) = &call {
                    let id = item["id"].as_str().unwrap_or_default();
                    self.open.retain(|(open, _)| open != id);
                    if method == "item/started" {
                        self.open.push((id.into(), call.clone()));
                    }
                }
                if !ours {
                    return vec![];
                }
                if let Some(mut call) = call {
                    call["sessionUpdate"] = json!(match method {
                        "item/started" => "tool_call",
                        _ => "tool_call_update",
                    });
                    self.step();
                    return vec![self.update(call)];
                }
                if method == "item/completed" && item["type"] == "agentMessage" {
                    // What has not been streamed.
                    let id = item["id"].as_str().unwrap_or_default();
                    let sent = self.streamed.get(id).copied().unwrap_or(0);
                    let text = item["text"].as_str().unwrap_or_default();
                    return self.say(id, text.get(sent..).unwrap_or_default());
                }
            }
            "item/agentMessage/delta" if ours => {
                let id = params["itemId"].as_str().unwrap_or_default();
                return self.say(id, params["delta"].as_str().unwrap_or_default());
            }
            "item/reasoning/summaryPartAdded" if ours && self.thought => {
                return vec![self.chunk("agent_thought_chunk", "\n\n")];
            }
            "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" if ours => {
                self.thought = true;
                let text = params["delta"].as_str().unwrap_or_default();
                return vec![self.chunk("agent_thought_chunk", text)];
            }
            "turn/plan/updated" if ours => {
                let steps = params["plan"].as_array().into_iter().flatten();
                let entries: Vec<Value> = steps
                    .map(|step| {
                        let status = match step["status"].as_str() {
                            Some("inProgress") => "in_progress",
                            status => status.unwrap_or("pending"),
                        };
                        json!({"content":step["step"],"status":status})
                    })
                    .collect();
                return vec![self.update(json!({"sessionUpdate":"plan","entries":entries}))];
            }
            _ => {}
        }
        vec![]
    }

    /// An error of a running turn. Those Codex gets over by itself were once dropped, which
    /// left a turn that could not reach its model "thinking" for good: the first is now said,
    /// and a turn that gets nowhere is ended with what Codex said. The last error of a turn
    /// that fails arrives with `turn/completed`.
    fn trouble(&mut self, params: &Value, now: Instant, out: &mut Frames) {
        if params["threadId"] != self.thread.as_str()
            || params["willRetry"] != true
            || self.prompt.is_none()
        {
            return;
        }
        let error = &params["error"];
        let why = error["additionalDetails"]
            .as_str()
            .or_else(|| error["message"].as_str())
            .unwrap_or_default();
        let Some(since) = self.stalled else {
            self.stalled = Some(now);
            let note = format!("Codex cannot reach its model and is trying again: {why}\n\n");
            out.to_client.push(self.chunk("agent_thought_chunk", &note));
            return;
        };
        if now.duration_since(since) < STALL {
            return;
        }
        self.stalled = None;
        if !self.turn.is_empty() {
            let params = json!({"threadId":self.thread,"turnId":self.turn});
            out.to_agent.push(request(STOP, "turn/interrupt", params));
        }
        self.steering.clear();
        self.waiting.clear();
        if let Some(id) = self.prompt.take() {
            let message = format!(
                "Codex could not reach its model. Check this computer's network or proxy, then \
                 try again. {why}"
            );
            out.to_client
                .push(json!({"id":id,"error":{"code":-32603,"d1v":message}}));
        }
    }

    fn update(&self, update: Value) -> Value {
        json!({"method":"session/update","params":{"sessionId":self.thread,"update":update}})
    }

    fn chunk(&self, kind: &str, text: &str) -> Value {
        self.update(json!({"sessionUpdate":kind,"content":{"type":"text","text":text}}))
    }

    /// A step ends the text before it.
    fn step(&mut self) {
        self.said = false;
        self.thought = false;
    }

    /// Text of one message. The next one starts a new paragraph.
    fn say(&mut self, id: &str, text: &str) -> Vec<Value> {
        if text.is_empty() {
            return vec![];
        }
        let mut out = vec![];
        let sent = self.streamed.entry(id.into()).or_default();
        let first = *sent == 0;
        *sent += text.len();
        if first && self.said {
            out.push(self.chunk("agent_message_chunk", "\n\n"));
        }
        self.said = true;
        out.push(self.chunk("agent_message_chunk", text));
        out
    }

    fn count(&mut self, params: &Value) {
        let read = |part: &str| {
            ["inputTokens", "cachedInputTokens", "outputTokens"]
                .map(|key| params["tokenUsage"][part][key].as_u64().unwrap_or(0))
        };
        let (total, last) = (read("total"), read("last"));
        let thread = params["threadId"].as_str().unwrap_or_default();
        // A conversation that goes on starts with the count of its last turn.
        if thread == self.thread && params["turnId"] != self.turn.as_str() {
            self.tokens.insert(thread.into(), (total, total));
            return;
        }
        let before = [0, 1, 2].map(|i| total[i].saturating_sub(last[i]));
        self.tokens
            .entry(thread.into())
            .or_insert((before, total))
            .1 = total;
    }

    fn steer(&mut self, parts: Value, out: &mut Frames) {
        let params = json!({"threadId":self.thread,"expectedTurnId":self.turn,
            "input":input(&parts)});
        self.steering.push_back(parts);
        out.to_agent.push(request(STEER, "turn/steer", params));
    }

    fn finished(&mut self, turn: &Value) -> Option<Value> {
        if turn["status"] == "completed" && !self.steering.is_empty() {
            self.ended = Some(turn.clone());
            return None;
        }
        self.steering.clear();
        self.waiting.clear();
        let id = self.prompt.take()?;
        let stop = match turn["status"].as_str() {
            Some("completed") => "end_turn",
            Some("interrupted") => "cancelled",
            _ => return Some(json!({"id":id,"error":reason(&turn["error"])})),
        };
        let mut used = [0; 3];
        for (before, now) in self.tokens.values() {
            for (used, (now, before)) in used.iter_mut().zip(now.iter().zip(before)) {
                *used += now.saturating_sub(*before);
            }
        }
        let [input, cached, output] = used;
        let usage = json!({"inputTokens":input.saturating_sub(cached),"cachedReadTokens":cached,
            "outputTokens":output});
        Some(json!({"id":id,"result":{"stopReason":stop,"usage":usage}}))
    }

    /// An item of a turn as a tool call, if it is one.
    fn call(&self, item: &Value, ended: bool) -> Option<Value> {
        let text = |text: &str| json!([{"type":"content","content":{"type":"text","text":text}}]);
        let mut call = match item["type"].as_str()? {
            // Waiting for a command, or input for it.
            "commandExecution" if item["source"] == "unifiedExecInteraction" => return None,
            "commandExecution" => {
                let mut call = command(item, &self.cwd);
                if ended {
                    let output = item["aggregatedOutput"].as_str().unwrap_or_default();
                    call["content"] = text(output);
                    if item["exitCode"].is_number() {
                        call["rawOutput"] = json!({"exit_code":item["exitCode"]});
                    }
                }
                call
            }
            "fileChange" => {
                let mut call = change(&item["changes"], &self.cwd);
                if ended && item["status"] == "failed" {
                    call["content"] = text("The change could not be applied.");
                }
                call
            }
            "mcpToolCall" => {
                let name = tool_name(&item["server"], &item["tool"]);
                let mut call = json!({"kind":"other","name":name,"title":name,
                    "rawInput":item["arguments"]});
                if ended {
                    let parts = item["result"]["content"].as_array().into_iter().flatten();
                    let mut said: Vec<String> = parts
                        .map(|part| match part["text"].as_str() {
                            Some(text) => text.into(),
                            None => format!("[{}]", part["type"].as_str().unwrap_or("content")),
                        })
                        .collect();
                    said.extend(item["error"]["message"].as_str().map(String::from));
                    call["content"] = text(&said.join("\n"));
                }
                call
            }
            // What it looks for is only known at the end.
            "webSearch" if ended => {
                let action = &item["action"];
                let mut input = json!({"query":item["query"]});
                for key in ["url", "pattern"] {
                    if action[key].is_string() {
                        input[key] = action[key].clone();
                    }
                }
                json!({"kind":"fetch","name":"web_search","title":"web_search","rawInput":input})
            }
            "imageView" => json!({"kind":"read","name":"read","title":"read",
                "locations":[{"path":item["path"]}],"rawInput":{"path":item["path"]}}),
            "imageGeneration" if ended => json!({"kind":"other","name":"image_generation",
                "title":"image_generation","rawInput":{"prompt":item["revisedPrompt"]}}),
            "collabAgentToolCall" => {
                let name = item["tool"].as_str().unwrap_or("agent");
                json!({"kind":"other","name":name,"title":name,
                    "rawInput":{"prompt":item["prompt"]}})
            }
            _ => return None,
        };
        call["toolCallId"] = item["id"].clone();
        call["status"] = json!(match item["status"].as_str() {
            _ if !ended => "in_progress",
            Some("failed" | "declined") => "failed",
            _ => "completed",
        });
        if ended && item["status"] == "declined" {
            call["content"] = text("This was not allowed.");
        }
        Some(call)
    }
}

/// Settings that make Codex ask where these allow something for good.
fn asking(settings: &Value) -> Option<Value> {
    let mut changed = json!({});
    for (key, value) in settings.as_object()? {
        let value = match key.as_str() {
            "approval_mode" | "default_tools_approval_mode" if *value == "approve" => json!("auto"),
            "approvals_reviewer" if value.is_string() => json!("user"),
            _ => match asking(value) {
                Some(value) => value,
                None => continue,
            },
        };
        changed[key.as_str()] = value;
    }
    changed
        .as_object()
        .is_some_and(|it| !it.is_empty())
        .then_some(changed)
}

/// Whether everything that was wanted is there. Newer versions may say more.
fn holds(wanted: &Value, got: &Value) -> bool {
    match wanted.as_object() {
        Some(wanted) => wanted.iter().all(|(key, value)| holds(value, &got[key])),
        None => wanted == got,
    }
}

/// An error of Codex in the terms of [`crate::acp_agents`]: a code for a missing sign-in, a
/// name for what it knows, and no words of the provider that would pass for one.
fn reason(error: &Value) -> Value {
    let info = &error["codexErrorInfo"];
    let status = info.as_object().and_then(|info| {
        info.values()
            .find_map(|info| info["httpStatusCode"].as_u64())
    });
    let message = error["message"].as_str().unwrap_or_default();
    let has = |words: &[&str]| words.iter().any(|word| message.contains(word));
    let message = match (info.as_str(), status) {
        (Some("unauthorized"), _) | (_, Some(401)) => {
            return json!({"code":-32000,"message":"not signed in"});
        }
        (Some("usageLimitExceeded" | "sessionBudgetExceeded" | "rateLimitExceeded"), _)
        | (_, Some(429)) => "quota",
        (Some("contextWindowExceeded"), _) => TOO_LONG,
        (Some("serverOverloaded"), _) | (_, Some(503)) => BUSY,
        (Some("modelNotFound"), _) => NO_MODEL,
        _ if has(&["model is not supported", "model does not exist"]) => NO_MODEL,
        _ if has(&["unknown variant", "requires experimentalApi"]) => OUTDATED,
        _ => "failed",
    };
    json!({"code":-32603,"message":message})
}

/// As D1V names the tools of MCP servers.
fn tool_name(server: &Value, tool: &Value) -> String {
    let part = |part: &Value| part.as_str().unwrap_or_default().to_owned();
    format!("mcp__{}__{}", part(server), part(tool))
}

/// A command. One that only reads a file or searches is shown as that.
fn command(item: &Value, cwd: &Path) -> Value {
    let line = inner(item["command"].as_str().unwrap_or_default());
    let actions = item["commandActions"].as_array().map(Vec::as_slice);
    if let Some([action]) = actions {
        let path = action["path"].as_str();
        match (action["type"].as_str(), path, action["query"].as_str()) {
            (Some("read"), Some(path), _) => {
                let path = cwd.join(path);
                return json!({"kind":"read","name":"read","title":line,
                    "locations":[{"path":path}],"rawInput":{"path":path,"command":line}});
            }
            (Some("search"), path, Some(query)) => {
                let mut input = json!({"pattern":query});
                if let Some(path) = path {
                    input["path"] = json!(path);
                }
                return json!({"kind":"search","name":"grep","title":"grep","rawInput":input});
            }
            _ => {}
        }
    }
    json!({"kind":"execute","title":line,"rawInput":{"command":line}})
}

/// The command in `/bin/zsh -lc '…'`, or the line as it is.
fn inner(line: &str) -> String {
    let parts = line.split_once(" -lc ").or_else(|| line.split_once(" -c "));
    let command = parts.and_then(|(shell, rest)| {
        let shell = shell.rsplit('/').next()?;
        matches!(shell, "zsh" | "bash" | "sh").then(|| word(rest))?
    });
    command.unwrap_or_else(|| line.into())
}

/// A text that is one word to a shell, without its quotes.
fn word(text: &str) -> Option<String> {
    let mut out = String::new();
    let mut quote = None;
    let mut rest = text.chars();
    while let Some(c) = rest.next() {
        match (quote, c) {
            (Some(open), c) if c == open => quote = None,
            (Some('\''), c) => out.push(c),
            (Some(_), '\\') => match rest.next()? {
                c @ ('"' | '\\' | '$' | '`') => out.push(c),
                c => out.extend(['\\', c]),
            },
            (Some(_), c) => out.push(c),
            (None, '\'' | '"') => quote = Some(c),
            (None, '\\') => out.push(rest.next()?),
            (None, c) if c.is_whitespace() => return None,
            (None, c) => out.push(c),
        }
    }
    quote.is_none().then_some(out)
}

/// Where a path really is, so that a link does not lead out of the session's folder unseen.
/// Its last parts may not exist yet.
fn real(path: &Path) -> PathBuf {
    if let Ok(path) = path.canonicalize() {
        return path;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => real(parent).join(name),
        _ => path.to_owned(),
    }
}

/// A change of one or more files, with a diff for each.
fn change(changes: &Value, cwd: &Path) -> Value {
    let mut places = vec![];
    let mut diffs = vec![];
    let mut input = Value::Null;
    let folder = cwd.to_string_lossy();
    for change in changes.as_array().into_iter().flatten() {
        let path = real(&cwd.join(change["path"].as_str().unwrap_or_default()));
        let path = path.to_string_lossy().into_owned();
        let diff = change["diff"].as_str().unwrap_or_default();
        places.push(json!({"path":path}));
        let (first, mut item) = match change["kind"]["type"].as_str() {
            Some("add") => (
                json!({"path":path,"content":diff}),
                json!({"oldText":"","newText":diff}),
            ),
            Some("delete") => (
                json!({"path":path,"old_string":diff,"new_string":""}),
                json!({"oldText":diff,"newText":""}),
            ),
            _ => {
                let mut new = path.clone();
                if let Some(to) = change["kind"]["move_path"].as_str() {
                    new = real(&cwd.join(to)).to_string_lossy().into_owned();
                    places.push(json!({"path":new}));
                }
                let hunks = match diff.rfind("\n\nMoved to: ") {
                    Some(end) if new != path => &diff[..end],
                    _ => diff,
                };
                let side = |other: char| -> String {
                    let lines = hunks
                        .lines()
                        .filter(|line| !line.starts_with(other) && !line.starts_with(['@', '\\']));
                    let lines: Vec<&str> = lines.map(|line| line.get(1..).unwrap_or("")).collect();
                    lines.join("\n")
                };
                let mut patch = format!(
                    "--- a/{}\n+++ b/{}\n{hunks}",
                    shown(&path, &folder),
                    shown(&new, &folder)
                );
                if !patch.ends_with('\n') {
                    patch.push('\n');
                }
                (
                    json!({"path":path,"old_string":side('+'),"new_string":side('-')}),
                    json!({"patch":patch}),
                )
            }
        };
        if input.is_null() {
            input = first;
        }
        item["type"] = json!("diff");
        item["path"] = json!(path);
        diffs.push(item);
    }
    json!({"kind":"edit","name":"apply_patch","title":"Change files","locations":places,
        "rawInput":input,"content":diffs})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spoken_guide_respects_configured_effort() {
        let mut bridge = Bridge {
            model: Some("gpt-6-luna".into()),
            ..Default::default()
        };
        let cue = json!([{"text":"[Voice command] 圈出按钮\nGuide only."}]);
        assert_eq!(bridge.turn(&cue)["effort"], "low");
        assert!(bridge.turn(&json!([{"text":"Plan the release"}]))["effort"].is_null());
        bridge.config = json!({"model_reasoning_effort":"high"});
        assert!(bridge.turn(&cue)["effort"].is_null());
    }

    #[test]
    fn the_reason_for_a_refusal_joins_the_running_turn() {
        let mut bridge = Bridge {
            turn: "t1".into(),
            prompt: Some(json!(1)),
            ..Default::default()
        };
        bridge.asked.insert(json!("q").to_string(), false);
        let frames = bridge.outgoing(json!({"id":"q","result":{
            "outcome":{"outcome":"selected","optionId":"deny"},
            "_meta":{"feedback":"use mv instead"}}}));
        assert_eq!(frames.to_agent[0]["result"]["decision"], "decline");
        assert_eq!(frames.to_agent[1]["method"], "turn/steer");
        assert_eq!(frames.to_agent[1]["params"]["expectedTurnId"], "t1");
        assert_eq!(
            frames.to_agent[1]["params"]["input"][0]["text"],
            "use mv instead"
        );
    }

    #[test]
    fn a_turn_that_only_reconnects_says_why_and_ends() {
        let mut bridge = Bridge {
            thread: "th".into(),
            turn: "t1".into(),
            prompt: Some(json!(7)),
            ..Default::default()
        };
        let params = json!({"threadId":"th","willRetry":true,
            "error":{"message":"Reconnecting... 2/5","additionalDetails":"Connection refused"}});
        let start = Instant::now();
        let mut out = Frames::default();
        bridge.trouble(&params, start, &mut out);
        bridge.trouble(&params, start + Duration::from_secs(10), &mut out);
        assert_eq!(out.to_client.len(), 1);
        let text = &out.to_client[0]["params"]["update"]["content"]["text"];
        assert!(text.as_str().unwrap().contains("Connection refused"));

        bridge.trouble(&params, start + STALL, &mut out);
        assert_eq!(out.to_agent[0]["method"], "turn/interrupt");
        assert_eq!(out.to_client[1]["id"], 7);
        let message = out.to_client[1]["error"]["d1v"].as_str().unwrap();
        assert!(message.contains("proxy") && message.contains("Connection refused"));
        assert!(bridge.prompt.is_none());
    }

    #[test]
    fn progress_starts_the_wait_again() {
        let mut bridge = Bridge {
            thread: "th".into(),
            prompt: Some(json!(7)),
            stalled: Some(Instant::now()),
            ..Default::default()
        };
        bridge.event(
            "item/agentMessage/delta",
            &json!({"threadId":"th","itemId":"a","delta":"x"}),
        );
        assert!(bridge.stalled.is_none());
    }

    #[test]
    fn the_command_inside_the_shell_is_shown() {
        assert_eq!(inner("/bin/zsh -lc 'ls -l'"), "ls -l");
        assert_eq!(inner("/bin/zsh -lc ls"), "ls");
        assert_eq!(inner(r#"bash -lc "echo \"a\" '\$b'""#), r#"echo "a" '$b'"#);
        assert_eq!(inner(r#"/bin/sh -c 'a'"'"'b'"#), "a'b");
        // Not one word, or not a shell: nothing may be left out.
        assert_eq!(inner("/bin/zsh -lc ls -l"), "/bin/zsh -lc ls -l");
        assert_eq!(inner("python3 -c 'x'"), "python3 -c 'x'");
        assert_eq!(inner("/bin/zsh -lc 'open"), "/bin/zsh -lc 'open");
    }

    #[test]
    fn a_command_that_only_reads_looks_like_it() {
        let of = |actions: Value| {
            let item = json!({"command":"/bin/zsh -lc 'x y'","commandActions":actions});
            command(&item, Path::new("/w"))
        };
        let read = of(json!([{"type":"read","path":"a.txt"}]));
        assert_eq!(
            (read["kind"].as_str(), read["locations"][0]["path"].as_str()),
            (Some("read"), Some("/w/a.txt"))
        );
        let search = of(json!([{"type":"search","query":"a","path":null}]));
        assert_eq!(search["rawInput"], json!({"pattern":"a"}));
        let both = of(json!([{"type":"read","path":"a"},{"type":"read","path":"b"}]));
        assert_eq!(both["rawInput"]["command"], "x y");
        assert_eq!(of(Value::Null)["kind"], "execute");
    }

    #[test]
    fn changes_become_diffs() {
        let call = change(
            &json!([
                {"path":"/none/a","kind":{"type":"update","move_path":"/none/b"},
                 "diff":"@@ -3,2 +3,2 @@\n same\n-old\n+new\n\n\nMoved to: /none/b"},
                {"path":"/none/c","kind":{"type":"delete"},"diff":"gone\n"}
            ]),
            Path::new("/none"),
        );
        let places: Vec<&str> = call["locations"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|place| place["path"].as_str())
            .collect();
        assert_eq!(places, ["/none/a", "/none/b", "/none/c"]);
        assert_eq!(call["rawInput"]["old_string"], "same\nold");
        assert_eq!(call["rawInput"]["new_string"], "same\nnew");
        assert_eq!(
            call["content"][0]["patch"],
            "--- a/a\n+++ b/b\n@@ -3,2 +3,2 @@\n same\n-old\n+new\n"
        );
        assert_eq!(call["content"][1]["oldText"], "gone\n");
    }

    #[test]
    fn nothing_stays_allowed_for_good() {
        let servers = json!({
            "a":{"command":"x","env":{"KEY":"secret"},"default_tools_approval_mode":"approve",
                 "tools":{"t":{"approval_mode":"approve"},"u":{"approval_mode":"prompt"}}},
            "b":{"command":"y"}
        });
        assert_eq!(
            asking(&servers),
            Some(
                json!({"a":{"default_tools_approval_mode":"auto","tools":{"t":{"approval_mode":"auto"}}}})
            )
        );
        assert_eq!(asking(&json!({"b":{"command":"y"}})), None);
    }

    #[test]
    fn errors_get_a_name() {
        let of = |info: Value| {
            let error = json!({"message":"a@b.c","codexErrorInfo":info});
            reason(&error)["message"].as_str().unwrap().to_owned()
        };
        assert_eq!(of(json!("contextWindowExceeded")), TOO_LONG);
        let status = json!({"responseTooManyFailedAttempts":{"httpStatusCode":429}});
        assert_eq!(of(status), "quota");
        assert_eq!(of(json!("other")), "failed");
        let error = json!({"codexErrorInfo":{"httpConnectionFailed":{"httpStatusCode":401}}});
        assert_eq!(reason(&error)["code"], -32000);
        assert!(words(TOO_LONG).is_some() && words("quota").is_none());
    }
}

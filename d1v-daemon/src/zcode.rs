//! Makes ZCode's own protocol look like the Agent Client Protocol to [`crate::acp_agents`].
//!
//! ZCode does not serve that protocol. Its open-source CLI has `app-server --stdio`, which its
//! desktop app drives: requests, notifications and questions as lines of JSON, much alike but
//! with other names. This only renames frames; what they mean is decided there.
//!
//! The server reads the user's own model providers and their API keys itself. For the plans of
//! a Z.ai or BigModel account it asks its host for the sign-in instead. That would mean reading
//! ZCode's credentials, so it is refused, and such models are not offered.
use crate::whole::{Dialect, Frames};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};
use tokio::process::Command;

/// What [`crate::acp_agents`] looks for to tell that a plan of an account was asked for.
pub const ACCOUNT_PLAN: &str = "zcode account plan";

/// Locate the desktop installation. Its executable is never used to run the CLI.
#[cfg(target_os = "macos")]
pub fn app(home: &Path) -> Option<PathBuf> {
    [home.join("Applications"), "/Applications".into()]
        .map(|root| root.join("ZCode.app/Contents/MacOS/ZCode"))
        .into_iter()
        .find(|bin| bin.is_file())
}

/// Where ZCode keeps the user's model providers. It is only ever looked for, not read.
pub fn providers(home: &Path) -> PathBuf {
    home.join(".zcode/v2/provider_config.json")
}

/// Runs the bundled CLI with a Node executable, so discovery cannot open the Electron app.
pub fn command(bin: &Path) -> Option<Command> {
    let mut command = if bin.ends_with("ZCode.app/Contents/MacOS/ZCode") {
        let home = d1v_core::home_dir()?;
        let resources = bin.ancestors().nth(2)?.join("Resources");
        let entrypoint = resources.join("glm/zcode.cjs");
        if !entrypoint.is_file() {
            return None;
        }
        let node = node_runtime(&resources, &home)?;
        let builtin = resources.join("config/provider/zcode-builtin.json");
        let mut command = crate::local_agents::command(&node);
        command
            .env("ZCODE_BUILTIN_PROVIDER_CONFIG_FILE", &builtin)
            .env("ZCODE_BUILTIN_PROVIDER_BUNDLED_CONFIG_FILE", &builtin)
            .env("ZCODE_PERSONAL_PROVIDER_CONFIG_FILE", providers(&home))
            .arg(entrypoint);
        command
    } else {
        crate::local_agents::command(bin)
    };
    command.args(["app-server", "--stdio"]);
    Some(command)
}

fn node_runtime(resources: &Path, home: &Path) -> Option<PathBuf> {
    let runtime = resources.join("glm/node-runtime");
    let path = std::env::var_os("PATH").unwrap_or_default();
    [runtime.join("bin"), runtime, home.join(".local/bin")]
        .into_iter()
        .chain(std::env::split_paths(&path).filter(|dir| dir.is_absolute()))
        .chain([
            PathBuf::from("/opt/homebrew/bin"),
            PathBuf::from("/usr/local/bin"),
        ])
        .chain(crate::local_agents::node_dirs(home))
        .map(|dir| dir.join("node"))
        .find(|node| node.is_file())
}

/// One connection's translation.
#[derive(Default)]
pub struct Bridge {
    /// Requests waiting for a response that is not passed on as it is, by id.
    waiting: HashMap<u64, Waiting>,
    /// The request whose turn is running.
    prompt: Option<Value>,
    session: String,
    /// The reasoning level each model starts with. Selecting a model needs one.
    levels: HashMap<String, Value>,
    /// The server's own answers for the options of a permission request, by its id and theirs.
    answers: HashMap<String, HashMap<String, Value>>,
    account_plan: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Waiting {
    State,
    Prompt,
}

impl Dialect for Bridge {
    fn outgoing(&mut self, frame: Value) -> Frames {
        let mut out = Frames::default();
        let id = &frame["id"];
        let params = &frame["params"];
        let session = &params["sessionId"];
        let mut ask = |method: &str, params: Value| {
            out.to_agent
                .push(json!({"id":id,"method":method,"params":params}));
        };
        let workspace = json!({"workspacePath":params["cwd"],"workspaceKey":params["cwd"]});
        match frame["method"].as_str() {
            // Pictures would have to be uploaded in a way of its own.
            Some("initialize") => out.to_client.push(json!({"id":id,"result":{
                "agentCapabilities":{"promptCapabilities":{"image":false}}}})),
            Some("session/new") => {
                // `deferred`: it is not kept until there is a message.
                ask(
                    "session/create",
                    json!({"workspace":workspace,"mode":"plan","persistence":"deferred",
                           "titleGenerationEnabled":false}),
                );
                self.wait(id, Waiting::State);
            }
            Some("session/resume") => {
                ask(
                    "session/resume",
                    json!({"sessionId":session,"workspace":workspace}),
                );
                self.wait(id, Waiting::State);
            }
            Some("session/set_mode") => ask(
                "session/setMode",
                json!({"sessionId":session,"mode":params["modeId"]}),
            ),
            Some("session/set_model") => {
                let model = params["modelId"].as_str().unwrap_or_default();
                let (provider, name) = model.split_once('/').unwrap_or(("", model));
                let mut selection = json!({"providerId":provider,"modelId":name});
                if let Some(level) = self.levels.get(model) {
                    selection["options"] = json!({"reasoningLevel":level});
                }
                ask(
                    "session/setModel",
                    json!({"sessionId":session,"model":selection,
                           "persistAsWorkspaceLastUsed":false}),
                );
            }
            Some("session/prompt") => {
                let parts = params["prompt"].as_array().into_iter().flatten();
                let texts: Vec<&str> = parts.filter_map(|part| part["text"].as_str()).collect();
                ask(
                    "session/send",
                    json!({"sessionId":session,"content":texts.join("\n\n")}),
                );
                self.wait(id, Waiting::Prompt);
                self.prompt = Some(id.clone());
            }
            Some("session/cancel") => out.to_agent.push(json!({"id":0,"method":"session/stop",
                "params":{"sessionId":session}})),
            Some(_) => {}
            None => {
                let answers = self.answers.remove(id.as_str().unwrap_or_default());
                let answer = match answers {
                    Some(mut answers) => {
                        let option = frame["result"]["outcome"]["optionId"].as_str();
                        let answer = option.and_then(|option| answers.remove(option));
                        let answer = answer.unwrap_or_else(|| json!({"decision":"deny"}));
                        json!({"id":id,"result":answer})
                    }
                    None => {
                        let mut frame = frame.clone();
                        if let Some(frame) = frame.as_object_mut() {
                            frame.remove("jsonrpc");
                        }
                        frame
                    }
                };
                out.to_agent.push(answer);
            }
        }
        out
    }

    fn incoming(&mut self, frame: Value) -> Frames {
        let mut out = Frames::default();
        let id = frame["id"].clone();
        let Some(method) = frame["method"].as_str() else {
            let waiting = id.as_u64().and_then(|id| self.waiting.remove(&id));
            match waiting {
                _ if frame.get("error").is_some() => {
                    if waiting == Some(Waiting::Prompt) {
                        self.prompt = None;
                    }
                    out.to_client.push(frame);
                }
                // It only says that the message has arrived. The turn's end is an event.
                Some(Waiting::Prompt) => {}
                Some(Waiting::State) => {
                    let state = self.state(&frame["result"]);
                    // Its events come only when asked for.
                    out.to_agent
                        .push(json!({"id":0,"method":"session/subscribe","params":{
                        "sessionId":self.session,"deliveryKind":"desktop-continuous"}}));
                    out.to_client.push(json!({"id":id,"result":state}));
                }
                None => out.to_client.push(frame),
            }
            return out;
        };
        let params = &frame["params"];
        let mut reply = |result: Value| out.to_agent.push(json!({"id":id,"result":result}));
        match method {
            "session/event" if params["sessionId"] == self.session.as_str() => {
                out.to_client.extend(self.event(params));
            }
            // The defaults, but no agents in the background: they would end with this process.
            "session/requestRuntimePreferences" => reply(
                json!({"nativeSearchEnhancementsEnabled":false,"agentAlwaysBackgroundEnabled":false}),
            ),
            "session/readReplyLanguage" => reply(json!({"language":null})),
            // A question is not ours to answer. It can ask in its reply.
            "interaction/requestUserInput" => reply(json!({"action":"decline"})),
            "interaction/requestPermission" => {
                let mut answers = HashMap::new();
                let mut options = vec![];
                for option in params["options"].as_array().into_iter().flatten() {
                    let name = option["optionId"].as_str().unwrap_or_default();
                    answers.insert(name.to_owned(), option["response"].clone());
                    let kind = match option["kind"].as_str() {
                        Some("deny") => "reject_once",
                        kind => kind.unwrap_or_default(),
                    };
                    options.push(json!({"optionId":name,"kind":kind}));
                }
                if let Some(id) = id.as_str() {
                    self.answers.insert(id.into(), answers);
                }
                // One of an agent it started belongs to the session too.
                let call = json!({"toolCallId":params["toolCallId"],"title":params["toolName"],
                    "rawInput":params["input"]});
                out.to_client.push(
                    json!({"id":id,"method":"session/request_permission","params":{
                    "sessionId":self.session,"toolCall":call,"options":options}}),
                );
            }
            "interaction/requestProviderRuntimeHeaders" => {
                self.account_plan = true;
                out.to_agent.push(unsupported(&id));
            }
            _ if !id.is_null() => out.to_agent.push(unsupported(&id)),
            _ => {}
        }
        out
    }
}

impl Bridge {
    fn wait(&mut self, id: &Value, what: Waiting) {
        if let Some(id) = id.as_u64() {
            self.waiting.insert(id, what);
        }
    }

    /// The session's state after it was created or resumed.
    fn state(&mut self, result: &Value) -> Value {
        self.session = result["session"]["sessionId"]
            .as_str()
            .unwrap_or_default()
            .into();
        let mut models = vec![];
        let available = result["settings"]["model"]["available"].as_array();
        for model in available.into_iter().flatten() {
            let (Some(provider), Some(name)) = (
                model["ref"]["providerId"].as_str(),
                model["ref"]["modelId"].as_str(),
            ) else {
                continue;
            };
            if model["disabledReason"].is_string() {
                continue;
            }
            let id = format!("{provider}/{name}");
            let reasoning = &model["reasoning"];
            let level = [&reasoning["defaultLevel"], &reasoning["levels"][0]["value"]]
                .into_iter()
                .find(|level| level.is_string());
            if let Some(level) = level {
                self.levels.insert(id.clone(), level.clone());
            }
            let label = model["label"].as_str().unwrap_or(name);
            let label = match model["providerLabel"].as_str() {
                Some(provider) => format!("{label} · {provider}"),
                None => label.into(),
            };
            models.push(json!({"modelId":id,"name":label}));
        }
        json!({"sessionId":self.session,"models":{"availableModels":models}})
    }

    fn event(&mut self, params: &Value) -> Option<Value> {
        let payload = &params["payload"];
        let call = &payload["toolCallId"];
        let text = |text: &Value| json!([{"type":"content","content":{"type":"text","text":text}}]);
        let update = match (params["type"].as_str()?, payload["kind"].as_str()) {
            ("model.streaming", Some("text_delta")) => json!({"sessionUpdate":
                "agent_message_chunk","content":{"type":"text","text":payload["delta"]}}),
            ("model.streaming", Some("reasoning_delta")) => json!({"sessionUpdate":
                "agent_thought_chunk","content":{"type":"text","text":payload["delta"]}}),
            ("model.streaming", Some("tool_call")) => json!({"sessionUpdate":"tool_call",
                "toolCallId":call,"title":payload["toolName"],"status":"pending",
                "rawInput":payload["input"]}),
            ("tool.updated", Some("started")) => json!({"sessionUpdate":"tool_call_update",
                "toolCallId":call,"title":payload["toolName"],"status":"in_progress"}),
            ("tool.updated", _) if payload["error"].is_object() => json!({"sessionUpdate":
                "tool_call_update","toolCallId":call,"status":"failed",
                "content":text(&payload["error"]["message"])}),
            ("tool.updated", Some("result")) => {
                let result = &payload["result"];
                let status = match result["success"].as_bool() {
                    Some(false) => "failed",
                    _ => "completed",
                };
                json!({"sessionUpdate":"tool_call_update","toolCallId":call,"status":status,
                       "content":text(&result["content"])})
            }
            // Refused by the user or by the mode: nothing else is said about the call.
            ("permission.resolved", _) if payload["decision"] == "deny" => json!({"sessionUpdate":
                "tool_call_update","toolCallId":call,"status":"failed",
                "content":text(&payload["reason"])}),
            ("turn.completed", _) => {
                let stop = match payload["resultType"].as_str() {
                    Some("success") => "end_turn",
                    Some("cancelled") => "cancelled",
                    Some("error_max_turns") => "max_turn_requests",
                    _ => "refusal",
                };
                let count = |key: &str| payload["usage"][key].as_u64().unwrap_or(0);
                let cached = count("cacheReadTokens");
                let usage = json!({"inputTokens":count("inputTokens").saturating_sub(cached),
                    "outputTokens":count("outputTokens"),"cachedReadTokens":cached});
                let id = self.prompt.take()?;
                return Some(json!({"id":id,"result":{"stopReason":stop,"usage":usage}}));
            }
            ("turn.failed", _) => {
                let id = self.prompt.take()?;
                let message = match self.account_plan {
                    true => json!(ACCOUNT_PLAN),
                    false => payload["error"]["message"].clone(),
                };
                return Some(json!({"id":id,"error":{"code":-32603,"message":message}}));
            }
            _ => return None,
        };
        Some(json!({"method":"session/update","params":{
            "sessionId":self.session,"update":update}}))
    }
}

fn unsupported(id: &Value) -> Value {
    json!({"id":id,"error":{"code":-32601,"message":"Method not found"}})
}

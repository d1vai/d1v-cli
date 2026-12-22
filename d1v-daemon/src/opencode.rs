//! OpenCode over the Agent Client Protocol.
//!
//! By default it changes files and runs commands without asking. `opencode acp` starts a server
//! of its own, whose settings are the user's, then those in the file `OPENCODE_CONFIG` names,
//! then the project's. For permission rules the last one that matches holds, so a project could
//! undo ours; for policies it is the first. So D1V names a file of its own with policies, which
//! also hold for agents with rules of their own and for what was allowed for good. Only
//! policies in the user's own settings come before them: with those nothing is run.
//!
//! The file also names an agent, and until OpenCode lists it nothing is run: an older version
//! may work in a background service that never reads the file.
use crate::{
    acp_common::{Connection, refusal, to_agent, to_client},
    whole::{Dialect, Frames, Launch},
};
use d1v_proto::PermissionPreset;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};
use tokio::process::Command;

/// The agent that shows that our settings are in force.
const MARK: &str = "d1v";
/// What changes nothing.
const HARMLESS: [&str; 13] = [
    "read",
    "glob",
    "grep",
    "list",
    "lsp",
    "webfetch",
    "websearch",
    "skill",
    "question",
    "todoread",
    "todowrite",
    "subagent",
    "doom_loop",
];
/// What OpenCode asks about by itself, unless a project tells it not to.
const PRIVATE: [&str; 3] = ["external_directory:*", "read:*.env", "read:*.env.*"];
const TOO_OLD: &str = "D1V needs OpenCode 2.5 or later. Update OpenCode and try again.";
const OWN_POLICIES: &str = "Your OpenCode settings have policies that allow tools, which D1V \
                            cannot override. Remove them from opencode.json, or choose full \
                            access for this session.";
const NOT_WRITTEN: &str = "D1V could not write the permissions for OpenCode, so nothing was run.";

pub fn serve(command: &mut Command, launch: &Launch) -> Box<dyn Dialect> {
    command.arg("acp");
    let mut bridge = Bridge::default();
    if let Some(settings) = settings(launch.preset) {
        bridge.marked = true;
        let allowing = global().iter().any(|file| allows(file));
        match write(launch.preset, &settings) {
            _ if allowing => bridge.refusal = Some(OWN_POLICIES),
            None => bridge.refusal = Some(NOT_WRITTEN),
            Some(file) => {
                // What the user has named there still counts, after ours.
                if let Some(theirs) = std::env::var_os("OPENCODE_CONFIG")
                    && std::env::var_os("OPENCODE_CONFIG_CONTENT").is_none()
                    && let Ok(theirs) = std::fs::read_to_string(theirs)
                {
                    command.env("OPENCODE_CONFIG_CONTENT", theirs);
                }
                command.env("OPENCODE_CONFIG", file);
            }
        }
    }
    Box::new(bridge)
}

fn write(preset: PermissionPreset, settings: &Value) -> Option<PathBuf> {
    let folder = d1v_core::Paths::default_root().join("opencode");
    let name = match preset {
        PermissionPreset::ReadOnly => "read-only.json",
        _ => "ask.json",
    };
    std::fs::create_dir_all(&folder).ok()?;
    let file = folder.join(name);
    crate::models::write_private(&file, settings.to_string().as_bytes()).ok()?;
    Some(file)
}

/// The settings for a permission preset.
fn settings(preset: PermissionPreset) -> Option<Value> {
    let (effect, policy) = match preset {
        PermissionPreset::FullAccess => return None,
        PermissionPreset::ReadOnly => ("deny", "tool.use"),
        // Also for accepted edits: D1V decides which those are.
        _ => ("ask", "experimental.tool.auto"),
    };
    let rule = |action: &str, resource: &str, effect: &str| json!({"action":action,"resource":resource,"effect":effect});
    let mut policies = vec![
        rule("experimental.permission.save", "*", "deny"),
        rule(policy, "*", "deny"),
    ];
    policies.extend(HARMLESS.map(|tool| rule(policy, &format!("{tool}:*"), "allow")));
    policies.push(rule(policy, "external_directory:*", "allow"));
    policies.extend(PRIVATE.map(|what| rule("experimental.tool.auto", what, "deny")));
    let mut agents = json!({});
    agents[MARK] = json!({"mode":"primary","description":"D1V"});
    Some(json!({
        "permissions":[rule("edit", "*", effect), rule("shell", "*", effect)],
        "policies":policies,
        "agents":agents,
    }))
}

/// The user's own settings, which are only read.
fn global() -> Vec<PathBuf> {
    let set = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    let folder = set("OPENCODE_CONFIG_DIR").map(PathBuf::from).or_else(|| {
        let config = set("XDG_CONFIG_HOME").map(PathBuf::from);
        let config = config.or_else(|| Some(d1v_core::home_dir()?.join(".config")))?;
        Some(config.join("opencode"))
    });
    ["opencode.json", "opencode.jsonc"]
        .iter()
        .filter_map(|name| Some(folder.as_ref()?.join(name)))
        .collect()
}

/// Whether settings have a policy that allows a tool. With comments in them they cannot be
/// read here, so naming one is enough.
fn allows(file: &Path) -> bool {
    const ACTIONS: [&str; 3] = [
        "tool.use",
        "experimental.tool.auto",
        "experimental.permission.save",
    ];
    let Ok(text) = std::fs::read_to_string(file) else {
        return false;
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(settings) => settings["policies"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|policy| {
                policy["effect"] != "deny" && ACTIONS.iter().any(|name| policy["action"] == *name)
            }),
        Err(_) => ACTIONS.iter().any(|name| text.contains(name)),
    }
}

/// The session mode for a permission preset. Its modes are agents, and the user's own default
/// stays: what may run is settled when it starts.
pub fn mode(_preset: PermissionPreset) -> Option<&'static str> {
    None
}

#[derive(Default)]
struct Bridge {
    connection: Connection,
    /// Our settings have to be in force.
    marked: bool,
    /// What each call writes to a whole file.
    written: HashMap<String, String>,
    /// Why nothing may run.
    refusal: Option<&'static str>,
    /// The request that opens a conversation, and how often it was sent again.
    opening: Value,
    tries: u8,
    /// The opened conversation, held back until they are.
    opened: Option<Value>,
}

impl Bridge {
    /// It shows what an edit changed, but of a new file only when it asks.
    fn created(&mut self, call: &mut Value) {
        let id = call["toolCallId"].as_str().unwrap_or_default().to_owned();
        if let Some(content) = call["rawInput"]["content"].as_str() {
            self.written.insert(id, content.into());
            return;
        }
        if call["status"] != "completed" {
            return;
        }
        let Some(written) = self.written.remove(&id) else {
            return;
        };
        let path = call["locations"][0]["path"].clone();
        if let Some(content) = call["content"].as_array_mut()
            && content.iter().all(|part| part["type"] != "diff")
            && content.iter().any(|part| {
                part["content"]["text"]
                    .as_str()
                    .is_some_and(|text| text.starts_with("Created file"))
            })
        {
            content.push(json!({"type":"diff","path":path,"newText":written}));
        }
    }
}

impl Dialect for Bridge {
    fn outgoing(&mut self, frame: Value) -> Frames {
        let mut out = Frames::default();
        if let Some((call, true)) = self.connection.decided(&frame) {
            out.to_client.push(self.connection.started(&call));
        }
        if matches!(
            frame["method"].as_str(),
            Some("session/new" | "session/resume")
        ) {
            self.opening = frame.clone();
            self.tries = 0;
        }
        out.to_agent.push(self.connection.outgoing(frame));
        out
    }

    fn incoming(&mut self, mut frame: Value) -> Frames {
        match frame["method"].as_str() {
            None => {
                // Its models are not there yet either while a plugin loads. It waits a while
                // before it says so.
                let early = frame["error"]["data"]["errorName"] == "CatalogNotReady";
                if early && frame["id"] == self.opening["id"] && self.tries < 5 {
                    self.tries += 1;
                    return to_agent(self.opening.clone());
                }
                let running = self.connection.in_turn();
                let opened = self.connection.answered(&frame);
                if let Some(words) = self.refusal {
                    return to_client(refusal(&frame["id"], words));
                }
                let version = frame["result"]["agentInfo"]["version"].as_str();
                if version.is_some_and(|version| !new_enough(version)) {
                    return to_client(refusal(&frame["id"], TOO_OLD));
                }
                if opened && self.marked && !marked(&frame["result"]) {
                    // It answers with its defaults when a plugin takes long to load, and says
                    // so once the settings hold. Until then nothing may run.
                    self.opened = Some(frame);
                    return Frames::default();
                }
                let mut out = Frames::default();
                if running && !self.connection.in_turn() {
                    for held in self.connection.release_all() {
                        out.to_client.push(self.connection.update(held));
                    }
                    // It counts what it thinks apart from what it says.
                    let usage = &mut frame["result"]["usage"];
                    if let Some(thought) = usage["thoughtTokens"].as_u64() {
                        let said = usage["outputTokens"].as_u64().unwrap_or(0);
                        usage["outputTokens"] = json!(said + thought);
                    }
                }
                out.to_client.push(frame);
                out
            }
            Some("session/update") if !self.connection.in_turn() => {
                let settled = marked(&frame["params"]["update"]);
                match self.opened.take_if(|_| settled) {
                    Some(opened) => to_client(opened),
                    None => Frames::default(),
                }
            }
            Some("session/update") => {
                let said = frame["params"]["update"].take();
                if !matches!(
                    said["sessionUpdate"].as_str(),
                    Some("tool_call" | "tool_call_update")
                ) {
                    frame["params"]["update"] = said;
                    return to_client(frame);
                }
                // At first it only has a name.
                let known = said["sessionUpdate"] == "tool_call_update";
                let Some(mut call) = self.connection.hold(said, known) else {
                    return Frames::default();
                };
                // It says so before it asks.
                if call["status"] == "in_progress" && self.marked {
                    call["status"] = json!("pending");
                }
                if let Some(code) = call["rawOutput"]["metadata"]["exit"].as_i64() {
                    call["rawOutput"] = json!({"exit_code":code});
                }
                self.connection.complete(&mut call);
                self.created(&mut call);
                to_client(self.connection.update(call))
            }
            Some("session/request_permission") => {
                let mut out = Frames::default();
                let call = &mut frame["params"]["toolCall"];
                self.connection.complete(call);
                if let Some(held) = self.connection.release(call) {
                    out.to_client.push(self.connection.update(held));
                }
                self.connection.asks(&frame);
                out.to_client.push(frame);
                out
            }
            Some(_) => to_client(frame),
        }
    }
}

/// Whether D1V has been tested with this version: before 2.5 its policies are not known to hold.
fn new_enough(version: &str) -> bool {
    let mut parts = version.trim_start_matches('v').split('.');
    let mut next = || parts.next().and_then(|part| part.parse::<u32>().ok());
    match (next(), next()) {
        (Some(major), Some(minor)) => (major, minor) >= (2, 5),
        // A build of one's own.
        _ => true,
    }
}

/// Whether an opened conversation offers the agent that only our settings name.
fn marked(state: &Value) -> bool {
    let options = state["configOptions"].as_array();
    options
        .into_iter()
        .flatten()
        .filter(|option| option["id"] == "mode")
        .flat_map(|option| option["options"].as_array().into_iter().flatten())
        .any(|mode| mode["value"] == MARK)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(modes: &[&str]) -> Value {
        let options: Vec<Value> = modes.iter().map(|mode| json!({"value":mode})).collect();
        json!({"sessionId":"s","configOptions":[{"id":"mode","options":options}]})
    }

    fn opening() -> Bridge {
        let mut bridge = Bridge {
            marked: true,
            ..Bridge::default()
        };
        bridge.outgoing(json!({"id":2,"method":"session/new"}));
        bridge
    }

    /// What the first policy that matches says, as OpenCode reads them: the last in a file.
    fn policy(settings: &Value, action: &str, resource: &str) -> bool {
        let matches = |pattern: &str| match pattern.split_once('*') {
            Some((start, end)) => resource.starts_with(start) && resource.ends_with(end),
            None => pattern == resource,
        };
        let policies = settings["policies"].as_array().unwrap();
        let found = policies.iter().rfind(|policy| {
            policy["action"] == action && matches(policy["resource"].as_str().unwrap())
        });
        found.is_none_or(|policy| policy["effect"] == "allow")
    }

    #[test]
    fn every_change_is_asked_about_or_denied() {
        const AUTO: &str = "experimental.tool.auto";
        for preset in [PermissionPreset::Ask, PermissionPreset::AcceptEdits] {
            let settings = settings(preset).unwrap();
            for what in ["edit:a", "shell:ls", "mcp_x:*", "read:a/.env", "execute:*"] {
                assert!(!policy(&settings, AUTO, what), "{what}");
            }
            assert!(policy(&settings, AUTO, "read:a.txt"));
            assert!(policy(&settings, "tool.use", "edit:a"));
            assert!(!policy(&settings, "experimental.permission.save", "edit:a"));
        }
        let settings = settings(PermissionPreset::ReadOnly).unwrap();
        for what in ["edit:a", "shell:ls", "mcp_x:*"] {
            assert!(!policy(&settings, "tool.use", what), "{what}");
        }
        assert!(policy(&settings, "tool.use", "read:a.txt"));
        assert!(!policy(&settings, AUTO, "external_directory:/x/*"));
        assert!(super::settings(PermissionPreset::FullAccess).is_none());
    }

    #[test]
    fn nothing_runs_until_our_settings_hold() {
        let mut bridge = opening();
        let answer = json!({"id":2,"result":state(&["build"])});
        assert!(bridge.incoming(answer.clone()).to_client.is_empty());
        let mut told = state(&["build", "plan"]);
        told["sessionUpdate"] = json!("config_option_update");
        let frame = json!({"method":"session/update","params":{"update":told}});
        assert!(bridge.incoming(frame).to_client.is_empty());
        let mut told = state(&["build", MARK]);
        told["sessionUpdate"] = json!("config_option_update");
        let frame = json!({"method":"session/update","params":{"update":told}});
        assert_eq!(bridge.incoming(frame).to_client, [answer]);
    }

    #[test]
    fn a_conversation_is_opened_again_while_a_plugin_loads() {
        let mut bridge = opening();
        let early = json!({"id":2,"error":{"data":{"errorName":"CatalogNotReady"}}});
        for _ in 0..5 {
            let frames = bridge.incoming(early.clone());
            assert_eq!(frames.to_agent[0]["method"], "session/new");
        }
        assert_eq!(bridge.incoming(early.clone()).to_client, [early]);
    }

    #[test]
    fn an_old_version_is_refused() {
        for (version, enough) in [
            ("1.4.2", false),
            ("0.15.0", false),
            ("2.4.9", false),
            ("2.5.0", true),
            ("v3.0.0", true),
            ("local", true),
        ] {
            assert_eq!(new_enough(version), enough, "{version}");
        }
    }

    #[test]
    fn only_policies_that_allow_something_are_in_the_way() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("opencode.json");
        assert!(!allows(&file));
        for (text, expected) in [
            (
                r#"{"permissions":[{"action":"edit","effect":"allow"}]}"#,
                false,
            ),
            (
                r#"{"policies":[{"action":"tool.use","resource":"shell:rm *","effect":"deny"}]}"#,
                false,
            ),
            (
                r#"{"policies":[{"action":"experimental.tool.auto","resource":"*","effect":"allow"}]}"#,
                true,
            ),
            (
                "{ // mine\n \"policies\":[{\"action\":\"tool.use\"}]}",
                true,
            ),
            ("{ // mine\n }", false),
        ] {
            std::fs::write(&file, text).unwrap();
            assert_eq!(allows(&file), expected, "{text}");
        }
    }
}

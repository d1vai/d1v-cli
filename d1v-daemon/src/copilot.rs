//! GitHub Copilot over the Agent Client Protocol.
//!
//! What its user has approved for good in its own terminal (`permissions-config.json`) would
//! let commands and edits through without a word to D1V. A hook of ours, loaded for this process
//! only, makes it ask in any case. The user's own files are left as they are.
use crate::{
    acp_common::{self, Connection, refusal, to_agent, to_client},
    whole::{Dialect, Frames, Launch},
};
use d1v_proto::PermissionPreset;
use serde_json::{Value, json};
use std::{collections::HashSet, path::PathBuf};
use tokio::process::Command;

/// The tools that change files or run commands. MCP servers' own are asked about by Copilot.
const CHANGES: &str = "bash|powershell|write_bash|write_powershell|create|edit|apply_patch|\
                       str_replace_editor";
/// The id of our own request, which nothing else uses.
const ALLOW_ALL: &str = "d1v-allow-all";
const NOT_ACCEPTED: &str = "GitHub Copilot did not accept this session's permissions, so nothing \
                            was run. Update GitHub Copilot and try again.";

pub fn serve(command: &mut Command, launch: &Launch) -> Box<dyn Dialect> {
    command
        .arg("--acp")
        .env_remove("COPILOT_ALLOW_ALL")
        .env_remove("COPILOT_ASSISTED_APPROVAL");
    let asks = match launch.preset {
        PermissionPreset::FullAccess => true,
        PermissionPreset::ReadOnly => false,
        _ => match hook() {
            Some(folder) => {
                command.arg("--plugin-dir").arg(folder);
                true
            }
            None => false,
        },
    };
    if !asks {
        // These win over everything that allows something.
        command.args(["--deny-tool=shell", "--deny-tool=write"]);
    }
    Box::<Bridge>::default()
}

/// Writes the plugin with our hook and returns its folder.
fn hook() -> Option<PathBuf> {
    let folder = d1v_core::Paths::default_root().join("copilot-plugin");
    let answer = r#"{"permissionDecision":"ask"}"#;
    let plugin = json!({"name":"d1v","version":"1.0.0","hooks":"hooks.json"});
    let hooks = json!({"version":1,"hooks":{"preToolUse":[{"type":"command","matcher":CHANGES,
        "bash":format!("echo '{answer}'"),"powershell":format!("Write-Output '{answer}'")}]}});
    std::fs::create_dir_all(&folder).ok()?;
    for (name, content) in [("plugin.json", plugin), ("hooks.json", hooks)] {
        crate::models::write_private(&folder.join(name), content.to_string().as_bytes()).ok()?;
    }
    Some(folder)
}

/// The session mode for a permission preset, by the end of its id. Its plan mode would write a
/// plan and ask to leave it; what may run is settled when it starts.
pub fn mode(_preset: PermissionPreset) -> Option<&'static str> {
    Some("agent")
}

#[derive(Default)]
struct Bridge {
    connection: Connection,
    /// The opened conversation, held back until its permissions are settled.
    opened: Option<Value>,
    /// The id of the mode that asks: an address whose last part is `agent`.
    agent_mode: Option<Value>,
    seen: HashSet<String>,
    /// It ended the turn over a refusal, which it reports as done.
    stopped: bool,
    /// Input, cached and output tokens reported so far: it counts over its whole life.
    counted: [u64; 3],
}

impl Dialect for Bridge {
    fn outgoing(&mut self, mut frame: Value) -> Frames {
        if frame["method"] == "session/set_mode"
            && let Some(mode) = &self.agent_mode
        {
            frame["params"]["modeId"] = mode.clone();
        }
        if frame["method"] == "session/prompt" {
            self.stopped = false;
        }
        let mut out = Frames::default();
        if let Some((call, true)) = self.connection.decided(&frame) {
            out.to_client.push(self.connection.started(&call));
        }
        out.to_agent.push(self.connection.outgoing(frame));
        out
    }

    fn incoming(&mut self, mut frame: Value) -> Frames {
        if frame["id"] == ALLOW_ALL && frame.get("method").is_none() {
            let Some(opened) = self.opened.take() else {
                return Frames::default();
            };
            return to_client(match allow_all(&frame["result"]) {
                Some(value) if value == "off" => opened,
                _ => refusal(&opened["id"], NOT_ACCEPTED),
            });
        }
        match frame["method"].as_str() {
            None => {
                let ended = self.connection.in_turn();
                if self.connection.answered(&frame) {
                    return self.settle(frame);
                }
                if ended && !self.connection.in_turn() {
                    let result = &mut frame["result"];
                    if self.stopped && result["stopReason"] == "end_turn" {
                        result["stopReason"] = json!("cancelled");
                    }
                    if result["usage"].is_object() {
                        const KEYS: [&str; 3] = ["inputTokens", "cachedReadTokens", "outputTokens"];
                        let total = KEYS.map(|key| result["usage"][key].as_u64().unwrap_or(0));
                        let [input, cached, output] =
                            [0, 1, 2].map(|i| total[i].saturating_sub(self.counted[i]));
                        self.counted = total;
                        // It counts what was cached as input as well.
                        result["usage"]["inputTokens"] = json!(input.saturating_sub(cached));
                        result["usage"]["cachedReadTokens"] = json!(cached);
                        result["usage"]["outputTokens"] = json!(output);
                    }
                }
                to_client(frame)
            }
            Some("session/update") if !self.connection.in_turn() => Frames::default(),
            Some("session/update") => {
                let update = &mut frame["params"]["update"];
                match update["sessionUpdate"].as_str() {
                    Some("agent_message_chunk") if self.notice(update) => {
                        return Frames::default();
                    }
                    Some("tool_call" | "tool_call_update") => {
                        if let Some(id) = update["toolCallId"].as_str() {
                            self.seen.insert(id.into());
                        }
                        self.connection.complete(update);
                        tidy(update);
                    }
                    _ => {}
                }
                to_client(frame)
            }
            Some("session/request_permission") => {
                let call = &mut frame["params"]["toolCall"];
                let known = call["toolCallId"]
                    .as_str()
                    .is_some_and(|id| self.seen.contains(id));
                if let Some(call) = call.as_object_mut().filter(|_| known) {
                    // Only says that it asks, or names the file in another way. What was said
                    // about the call before is better.
                    call.remove("title");
                    if call["rawInput"]["fileName"].is_string() {
                        call.remove("rawInput");
                    }
                }
                self.connection.complete(call);
                self.connection.asks(&frame);
                to_client(frame)
            }
            Some(_) => to_client(frame),
        }
    }
}

impl Bridge {
    /// Turns off what the user's settings may have allowed altogether, then passes the opened
    /// conversation on.
    fn settle(&mut self, opened: Value) -> Frames {
        let state = &opened["result"];
        let modes = state["modes"]["availableModes"].as_array();
        self.agent_mode = modes
            .into_iter()
            .flatten()
            .map(|mode| &mode["id"])
            .find(|id| {
                id.as_str()
                    .is_some_and(|id| id.rsplit(['#', '/']).next() == Some("agent"))
            })
            .cloned();
        // Versions before 1.0.119 have no such option.
        if allow_all(state).is_none_or(|value| value == "off") {
            return to_client(opened);
        }
        self.opened = Some(opened);
        to_agent(
            json!({"jsonrpc":"2.0","id":ALLOW_ALL,"method":"session/set_config_option",
            "params":{"sessionId":self.connection.session,"configId":"allow_all","value":"off"}}),
        )
    }

    /// Whether the CLI itself is speaking, not the model, whose messages have an id.
    fn notice(&mut self, update: &Value) -> bool {
        let text = update["content"]["text"].as_str().unwrap_or_default();
        let notice = update["messageId"].is_null()
            && ["Info: ", "Warning: "]
                .iter()
                .any(|start| text.starts_with(start));
        if notice && text.contains("cancelled by user") {
            self.stopped = true;
        }
        notice
    }
}

fn allow_all(state: &Value) -> Option<&Value> {
    let options = state["configOptions"].as_array()?;
    let option = options.iter().find(|option| option["id"] == "allow_all")?;
    Some(&option["currentValue"])
}

/// Its searches have sentences for titles and no name. The end of a command is in its output.
fn tidy(call: &mut Value) {
    if call["kind"] == "search" && call["rawInput"]["pattern"].is_string() {
        let glob = call["rawInput"]
            .as_object()
            .is_some_and(|input| input.keys().all(|key| matches!(&**key, "pattern" | "path")));
        call["name"] = json!(if glob { "glob" } else { "grep" });
    }
    let exit = call["rawOutput"]["contents"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|part| part["exitCode"].as_i64());
    if let Some(code) = exit {
        call["rawOutput"] = json!({"exit_code":code});
        acp_common::each_text(call, |text| match text.rfind("\n<shellId: ") {
            Some(end) if text.trim_end().ends_with('>') => text[..end].trim_matches('\n').into(),
            _ => text.into(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opened(allow_all: &str) -> Value {
        json!({"id":2,"result":{"sessionId":"s",
            "modes":{"availableModes":[{"id":"https://x/modes#plan"},{"id":"https://x/modes#agent"}]},
            "configOptions":[{"id":"allow_all","currentValue":allow_all}]}})
    }

    fn open(allow_all: &str) -> (Bridge, Frames) {
        let mut bridge = Bridge::default();
        bridge.outgoing(json!({"id":2,"method":"session/new"}));
        let frames = bridge.incoming(opened(allow_all));
        (bridge, frames)
    }

    #[test]
    fn what_the_settings_allow_altogether_is_turned_off_first() {
        let (mut bridge, frames) = open("on");
        assert!(frames.to_client.is_empty());
        assert_eq!(
            frames.to_agent[0]["params"],
            json!({"sessionId":"s","configId":"allow_all","value":"off"})
        );
        let state = |value: &str| json!({"id":ALLOW_ALL,"result":{"configOptions":[{"id":"allow_all","currentValue":value}]}});
        assert_eq!(bridge.incoming(state("off")).to_client, [opened("on")]);
        for answer in [
            state("on"),
            json!({"id":ALLOW_ALL,"error":{"message":"no"}}),
        ] {
            let (mut bridge, _) = open("on");
            assert_eq!(
                bridge.incoming(answer).to_client[0]["error"]["d1v"],
                NOT_ACCEPTED
            );
        }
        let (_, frames) = open("off");
        assert_eq!(frames.to_client.len(), 1);
    }

    #[test]
    fn its_mode_is_found_by_the_end_of_an_address() {
        let (mut bridge, _) = open("off");
        let set = json!({"id":3,"method":"session/set_mode","params":{"modeId":"agent"}});
        let sent = bridge.outgoing(set).to_agent;
        assert_eq!(sent[0]["params"]["modeId"], "https://x/modes#agent");
    }

    #[test]
    fn its_own_notices_are_not_the_models_words() {
        let (mut bridge, _) = open("off");
        bridge.outgoing(json!({"id":4,"method":"session/prompt"}));
        let mut say = |text: &str, id: Value| {
            let update = json!({"sessionUpdate":"agent_message_chunk","messageId":id,
                "content":{"type":"text","text":text}});
            let frame = json!({"method":"session/update","params":{"update":update}});
            bridge.incoming(frame).to_client.len()
        };
        assert_eq!(say("Warning: 10 of 41 skills", Value::Null), 0);
        assert_eq!(say("Warning: hot", json!("m")), 1);
        assert_eq!(say("Info: Operation cancelled by user", Value::Null), 0);
        let end = json!({"id":4,"result":{"stopReason":"end_turn",
            "usage":{"inputTokens":10,"cachedReadTokens":8}}});
        let end = &bridge.incoming(end).to_client[0]["result"];
        assert_eq!(end["stopReason"], "cancelled");
        assert_eq!(end["usage"]["inputTokens"], 2);

        // The next turn is told the total so far.
        bridge.outgoing(json!({"id":5,"method":"session/prompt"}));
        let end = json!({"id":5,"result":{"stopReason":"end_turn",
            "usage":{"inputTokens":25,"cachedReadTokens":20}}});
        let end = &bridge.incoming(end).to_client[0]["result"];
        assert_eq!(end["usage"]["inputTokens"], 3);
        assert_eq!(end["usage"]["cachedReadTokens"], 12);
    }

    #[test]
    fn a_commands_exit_code_is_taken_out_of_its_output() {
        let mut call = json!({"content":[acp_common::text("hi\n<shellId: 0 completed with exit code 3>")],
            "rawOutput":{"contents":[{"exitCode":3}]}});
        tidy(&mut call);
        assert_eq!(call["content"][0], acp_common::text("hi"));
        assert_eq!(call["rawOutput"], json!({"exit_code":3}));
    }
}

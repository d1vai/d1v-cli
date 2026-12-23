//! CodeBuddy over the Agent Client Protocol.
//!
//! What the user or the project has allowed in its settings would run without a word to D1V, so
//! it is started with rules of ours that ask first. They hold for this process only.
use crate::{
    acp_common::{Connection, each_text, text, to_client},
    whole::{Dialect, Frames, Launch},
};
use d1v_proto::PermissionPreset;
use serde_json::{Value, json};
use tokio::process::Command;

/// Tools that change files, run commands or speak to others.
const CHANGES: [&str; 14] = [
    "Bash",
    "PowerShell",
    "REPL",
    "Monitor",
    "Write",
    "Edit",
    "MultiEdit",
    "NotebookEdit",
    "SkillManage",
    "Mods",
    "Workflow",
    "ComputerUse",
    "CronCreate",
    "EnterWorktree",
];
/// All it has in a session that is read-only.
const READS: &str = "Read,Glob,Grep,LSP,WebFetch,WebSearch,ViewImage,Skill,TaskCreate,TaskGet,\
                     TaskUpdate,TaskList";
/// Questions it can ask in its reply, and modes that D1V sets.
const OURS: &str = "AskUserQuestion,AskUserForStructuredInput,EnterPlanMode,ExitPlanMode";

pub fn serve(command: &mut Command, launch: &Launch) -> Box<dyn Dialect> {
    command
        .arg("--acp")
        .arg(format!("--disallowedTools={OURS}"))
        .env_remove("CODEBUDDY_IS_SANDBOX");
    if launch.preset != PermissionPreset::FullAccess {
        let rules = json!({"permissions":{"ask":CHANGES,"defaultMode":"default"}});
        command.arg("--settings").arg(rules.to_string());
    }
    if launch.preset == PermissionPreset::ReadOnly {
        command.arg(format!("--tools={READS}"));
    }
    Box::new(Bridge {
        asks: launch.preset != PermissionPreset::FullAccess,
        ..Bridge::default()
    })
}

/// The session mode for a permission preset. Its `acceptEdits` lets some commands through as
/// well, so D1V accepts the edits itself.
pub fn mode(preset: PermissionPreset) -> Option<&'static str> {
    Some(match preset {
        PermissionPreset::FullAccess => "bypassPermissions",
        _ => "default",
    })
}

#[derive(Default)]
struct Bridge {
    connection: Connection,
    /// Changes wait for an answer, so a call that is only known has not started.
    asks: bool,
    /// Input, cached and output tokens of the turn: it only reports them step by step.
    used: [u64; 3],
}

impl Dialect for Bridge {
    fn outgoing(&mut self, frame: Value) -> Frames {
        if frame["method"] == "session/prompt" {
            self.used = [0; 3];
        }
        let mut out = Frames::default();
        match self.connection.decided(&frame) {
            Some((call, true)) => out.to_client.push(self.connection.started(&call)),
            // It says nothing more about a call that was refused.
            Some((call, false)) => {
                let refused = json!({"sessionUpdate":"tool_call_update","toolCallId":call,
                    "status":"failed","content":[text("This was not allowed.")]});
                out.to_client.push(self.connection.update(refused));
            }
            None => {}
        }
        out.to_agent.push(self.connection.outgoing(frame));
        out
    }

    fn incoming(&mut self, mut frame: Value) -> Frames {
        match frame["method"].as_str() {
            None => {
                let running = self.connection.in_turn();
                self.connection.answered(&frame);
                let mut out = Frames::default();
                if running && !self.connection.in_turn() {
                    // Once something was refused it calls every later turn cancelled as well.
                    let stopped = &mut frame["result"]["stopReason"];
                    if stopped == "cancelled" && !self.connection.refused {
                        *stopped = json!("end_turn");
                    }
                    for mut held in self.connection.release_all() {
                        // A tool it does not have in this session.
                        held["status"] = json!("failed");
                        self.tidy(&mut held);
                        out.to_client.push(self.connection.update(held));
                    }
                    let [input, cached, output] = self.used;
                    if frame["result"].is_object() && frame["result"]["usage"].is_null() {
                        frame["result"]["usage"] = json!({"outputTokens":output,
                            "inputTokens":input.saturating_sub(cached),
                            "cachedReadTokens":cached});
                    }
                }
                out.to_client.push(frame);
                out
            }
            Some("session/update") if !self.connection.in_turn() => Frames::default(),
            Some("session/update") => {
                let said = frame["params"]["update"].take();
                match said["sessionUpdate"].as_str() {
                    Some("tool_call" | "tool_call_update") => {
                        // While its input is being written it is of no kind yet.
                        let known = said["kind"].as_str().is_some_and(|kind| kind != "other")
                            || said["_meta"]["codebuddy.ai/toolArgumentsComplete"] == true
                            || matches!(said["status"].as_str(), Some("completed" | "failed"))
                            || said["sessionUpdate"] == "tool_call_update"
                                && !self.connection.holds(&said);
                        let Some(mut call) = self.connection.hold(said, known) else {
                            return Frames::default();
                        };
                        self.tidy(&mut call);
                        return to_client(self.connection.update(call));
                    }
                    Some("usage_update") => {
                        // The same step is reported again in another form, which has other names.
                        let used = &said["_meta"]["usage"];
                        let cached = &used["inputTokensDetails"]["cached_tokens"];
                        let counts = [&used["inputTokens"], cached, &used["outputTokens"]];
                        for (sum, count) in self.used.iter_mut().zip(counts) {
                            *sum += count.as_u64().unwrap_or(0);
                        }
                    }
                    _ => {}
                }
                frame["params"]["update"] = said;
                to_client(frame)
            }
            Some("session/request_permission") => {
                let mut out = Frames::default();
                let mut call = frame["params"]["toolCall"].take();
                if let Some(mut held) = self.connection.release(&call) {
                    self.tidy(&mut held);
                    held["sessionUpdate"] = json!("tool_call");
                    out.to_client.push(self.connection.update(held));
                }
                self.tidy(&mut call);
                frame["params"]["toolCall"] = call;
                self.connection.asks(&frame);
                out.to_client.push(frame);
                out
            }
            Some(_) => to_client(frame),
        }
    }
}

impl Bridge {
    /// Makes a call look like those of other agents.
    fn tidy(&mut self, call: &mut Value) {
        let meta = call["_meta"].take();
        if let Some(name) = meta["codebuddy.ai/toolName"].as_str() {
            call["name"] = json!(name);
        }
        let ended = matches!(call["status"].as_str(), Some("completed" | "failed"));
        if !ended && let Some(content) = call["content"].as_array_mut() {
            // The input as it is written, or its description, which would pass for output.
            content.retain(|part| part["type"] == "diff");
        }
        if call["status"] == "pending" && !self.asks {
            call["status"] = json!("in_progress");
        }
        self.connection.complete(call);
        let shell = call["name"] == "Bash";
        each_text(call, |text| {
            let plain = if shell { streams(text) } else { None };
            let text = plain.as_deref().unwrap_or(text);
            if text.contains("\"data:image/") {
                return "(picture)".into();
            }
            without_reminders(text)
                .replace("<tool_use_error>", "")
                .replace("</tool_use_error>", "")
        });
        if let Some(code) = meta["codebuddy.ai/rawResponse"]["exitCode"].as_i64() {
            call["rawOutput"] = json!({"exit_code":code});
        }
    }
}

/// Tool output without the notes CodeBuddy leaves in it for the model.
fn without_reminders(text: &str) -> String {
    const END: &str = "</system-reminder>";
    let mut kept = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("<system-reminder") {
        let Some(length) = rest[start..].find(END) else {
            break;
        };
        kept.push_str(&rest[..start]);
        rest = &rest[start + length + END.len()..];
    }
    kept.push_str(rest);
    if kept.len() == text.len() {
        return kept;
    }
    kept.trim_end().into()
}

/// What a command wrote, without the headings CodeBuddy puts around it.
fn streams(text: &str) -> Option<String> {
    let (out, rest) = text.strip_prefix("Stdout: ")?.split_once("\nStderr: ")?;
    let tail = ["\nExit Code: ", "\nSignal: ", "\nWall Time"];
    let end = tail.iter().filter_map(|mark| rest.find(mark)).min()?;
    let kept = [out, &rest[..end]].map(str::trim_end);
    let kept = kept
        .into_iter()
        .filter(|part| !matches!(*part, "" | "(empty)"));
    Some(kept.collect::<Vec<_>>().join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_commands_output_loses_its_headings() {
        let said = "Stdout: a\nb\n\nStderr: (empty)\nExit Code: 0\nSignal: (none)";
        assert_eq!(streams(said).as_deref(), Some("a\nb"));
        let both = "Stdout: (empty)\nStderr: no\nSignal: (none)\nWall Time: 1s";
        assert_eq!(streams(both).as_deref(), Some("no"));
        // Not that shape: left as it is.
        assert_eq!(streams("Stdout: just text"), None);
    }

    fn running() -> Bridge {
        let mut bridge = Bridge {
            asks: true,
            ..Bridge::default()
        };
        bridge.outgoing(json!({"id":5,"method":"session/prompt","params":{"sessionId":"s"}}));
        bridge
    }

    fn told(bridge: &mut Bridge, update: Value) -> Vec<Value> {
        let frame = json!({"method":"session/update","params":{"sessionId":"s","update":update}});
        let frames = bridge.incoming(frame).to_client;
        frames
            .into_iter()
            .map(|mut frame| frame["params"]["update"].take())
            .collect()
    }

    #[test]
    fn a_call_is_told_once_its_input_is_known() {
        let mut bridge = running();
        let first = json!({"sessionUpdate":"tool_call","toolCallId":"c","kind":"other",
            "status":"in_progress","rawInput":{},"_meta":{"codebuddy.ai/toolName":"Bash"}});
        assert!(told(&mut bridge, first).is_empty());
        let part = json!({"sessionUpdate":"tool_call_update","toolCallId":"c",
            "rawInput":{"command":"l"},"content":[text("{\"command\":\"l")]});
        assert!(told(&mut bridge, part).is_empty());
        let whole = json!({"sessionUpdate":"tool_call","toolCallId":"c","kind":"execute",
            "status":"pending","rawInput":{"command":"ls"},"content":[text("Lists")],
            "_meta":{"codebuddy.ai/toolName":"Bash","codebuddy.ai/toolArgumentsComplete":true}});
        let call = told(&mut bridge, whole).remove(0);
        assert_eq!(call["rawInput"]["command"], "ls");
        assert_eq!(call["name"], "Bash");
        assert_eq!(call["status"], "pending");
        assert_eq!(call["content"], json!([]));
        let done = json!({"sessionUpdate":"tool_call_update","toolCallId":"c","status":"completed",
            "rawOutput":{"type":"text","text":"a<system-reminder x>no</system-reminder>\n"},
            "_meta":{"codebuddy.ai/rawResponse":{"exitCode":2}}});
        let done = told(&mut bridge, done).remove(0);
        assert_eq!(done["content"], json!([text("a")]));
        assert_eq!(done["rawOutput"]["exit_code"], 2);
    }

    #[test]
    fn a_refused_call_is_closed_and_only_that_turn_is_cancelled() {
        let mut bridge = running();
        let ask = json!({"id":0,"method":"session/request_permission",
            "params":{"sessionId":"s","toolCall":{"toolCallId":"c"}}});
        bridge.incoming(ask);
        let no = json!({"id":0,"result":{"outcome":{"outcome":"selected","optionId":"reject"}}});
        let closed = bridge.outgoing(no).to_client;
        assert_eq!(closed[0]["params"]["update"]["status"], "failed");
        let end = |id: u8| json!({"id":id,"result":{"stopReason":"cancelled"}});
        let ended = bridge.incoming(end(5)).to_client;
        assert_eq!(ended[0]["result"]["stopReason"], "cancelled");
        bridge.outgoing(json!({"id":6,"method":"session/prompt","params":{"sessionId":"s"}}));
        let ended = bridge.incoming(end(6)).to_client;
        assert_eq!(ended[0]["result"]["stopReason"], "end_turn");
    }

    #[test]
    fn the_steps_of_a_turn_are_counted_once() {
        let mut bridge = running();
        for usage in [
            json!({"inputTokens":10,"outputTokens":2,"inputTokensDetails":{"cached_tokens":4}}),
            json!({"prompt_tokens":10,"completion_tokens":2}),
            json!({"inputTokens":20,"outputTokens":3,"inputTokensDetails":{"cached_tokens":10}}),
        ] {
            told(
                &mut bridge,
                json!({"sessionUpdate":"usage_update","_meta":{"usage":usage}}),
            );
        }
        let ended = bridge
            .incoming(json!({"id":5,"result":{"stopReason":"end_turn"}}))
            .to_client;
        assert_eq!(
            ended[0]["result"]["usage"],
            json!({"inputTokens":16,"cachedReadTokens":14,"outputTokens":5})
        );
    }
}

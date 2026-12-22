//! What GitHub Copilot, CodeBuddy and OpenCode need alike before [`crate::acp_agents`] can
//! follow them. All three serve the Agent Client Protocol, each in its own way.
use crate::whole::Frames;
use serde_json::{Value, json};
use std::collections::HashMap;

/// One connection.
#[derive(Default)]
pub struct Connection {
    /// The request whose turn is running.
    prompt: Option<Value>,
    /// The request that opens a conversation.
    opening: Option<Value>,
    /// It can only continue a conversation by telling all of it again.
    only_loads: bool,
    /// Calls that were named before their input was known.
    held: HashMap<String, Value>,
    /// What each call changes. The last word on a call may leave it out again.
    diffs: HashMap<String, Vec<Value>>,
    /// The calls it has asked about, by the request's id.
    asked: HashMap<String, Value>,
    pub session: Value,
    /// Something was refused in the turn that is running.
    pub refused: bool,
}

impl Connection {
    /// Notes what a frame for the agent starts.
    pub fn outgoing(&mut self, mut frame: Value) -> Value {
        if frame["params"]["sessionId"].is_string() {
            self.session = frame["params"]["sessionId"].clone();
        }
        match frame["method"].as_str() {
            Some("session/prompt") => {
                self.prompt = Some(frame["id"].clone());
                self.refused = false;
            }
            Some("session/new") => self.opening = Some(frame["id"].clone()),
            Some("session/resume") => {
                self.opening = Some(frame["id"].clone());
                if self.only_loads {
                    frame["method"] = json!("session/load");
                }
            }
            _ => {}
        }
        frame
    }

    /// Notes what a response ends. Returns whether it is the state of an opened conversation.
    pub fn answered(&mut self, frame: &Value) -> bool {
        let about = &frame["result"]["agentCapabilities"];
        if about.is_object() {
            self.only_loads =
                about["loadSession"] == true && about["sessionCapabilities"]["resume"].is_null();
        }
        if self.prompt.as_ref() == Some(&frame["id"]) {
            self.prompt = None;
        }
        let opened = self.opening.as_ref() == Some(&frame["id"]);
        if opened {
            self.opening = None;
            if frame["result"]["sessionId"].is_string() {
                self.session = frame["result"]["sessionId"].clone();
            }
        }
        opened && frame["result"].is_object()
    }

    /// Outside a turn an agent only tells an old conversation again, or speaks for itself.
    pub fn in_turn(&self) -> bool {
        self.prompt.is_some()
    }

    /// Keeps what is said about a call back until its input is known: the first mention is what
    /// gets recorded.
    pub fn hold(&mut self, mut update: Value, known: bool) -> Option<Value> {
        let id = update["toolCallId"].as_str().unwrap_or_default().to_owned();
        if let Some(mut held) = self.held.remove(&id) {
            merge(&mut held, update);
            update = held;
        }
        if !known {
            self.held.insert(id, update);
            return None;
        }
        Some(update)
    }

    /// What was held back about a call that is asked about now.
    pub fn release(&mut self, call: &Value) -> Option<Value> {
        let mut held = self.held.remove(call["toolCallId"].as_str()?)?;
        merge(&mut held, call.clone());
        Some(held)
    }

    pub fn holds(&self, call: &Value) -> bool {
        let id = call["toolCallId"].as_str().unwrap_or_default();
        self.held.contains_key(id)
    }

    /// Notes which call a request for permission is about.
    pub fn asks(&mut self, frame: &Value) {
        let call = &frame["params"]["toolCall"]["toolCallId"];
        self.asked.insert(frame["id"].to_string(), call.clone());
    }

    /// The call that an answer for the agent is about, and whether it may go on.
    pub fn decided(&mut self, answer: &Value) -> Option<(Value, bool)> {
        if answer.get("method").is_some() {
            return None;
        }
        let call = self.asked.remove(&answer["id"].to_string())?;
        let option = answer["result"]["outcome"]["optionId"].as_str();
        let allowed = option.is_some_and(|id| id.starts_with("allow") || id == "once");
        self.refused |= !allowed;
        Some((call, allowed))
    }

    /// An update on a call as a frame of the session.
    pub fn update(&self, update: Value) -> Value {
        json!({"jsonrpc":"2.0","method":"session/update",
               "params":{"sessionId":self.session,"update":update}})
    }

    /// Says that a call has started, which the agents only say once it has ended.
    pub fn started(&self, call: &Value) -> Value {
        self.update(json!({"sessionUpdate":"tool_call_update","toolCallId":call,
                           "status":"in_progress"}))
    }

    /// Everything still held back, once a turn has ended.
    pub fn release_all(&mut self) -> Vec<Value> {
        self.held.drain().map(|(_, held)| held).collect()
    }

    /// Gives a call's input the names D1V reads, and its last word the diff and text it lacks.
    pub fn complete(&mut self, call: &mut Value) {
        if let Some(input) = call["rawInput"].as_object_mut() {
            for (theirs, ours) in [
                ("file_text", "content"),
                ("old_str", "old_string"),
                ("oldString", "old_string"),
                ("new_str", "new_string"),
                ("newString", "new_string"),
            ] {
                if let Some(value) = input.remove(theirs) {
                    input.insert(ours.into(), value);
                }
            }
        }
        let id = call["toolCallId"].as_str().unwrap_or_default().to_owned();
        let content = call["content"].as_array().cloned().unwrap_or_default();
        let diffs: Vec<Value> = content
            .iter()
            .filter(|part| part["type"] == "diff")
            .cloned()
            .collect();
        let changes = !diffs.is_empty();
        if changes {
            self.diffs.insert(id.clone(), diffs);
        }
        let ended = matches!(call["status"].as_str(), Some("completed" | "failed"));
        if !ended {
            return;
        }
        let mut content = content;
        if !changes {
            content.extend(self.diffs.remove(&id).unwrap_or_default());
        }
        let said = content
            .iter()
            .any(|part| part["content"]["text"].is_string());
        let output = &call["rawOutput"];
        let output = ["text", "content", "message", "error"]
            .iter()
            .find_map(|key| output[key].as_str());
        if !said && let Some(output) = output {
            content.push(text(output));
        }
        call["content"] = json!(content);
    }
}

pub fn text(text: &str) -> Value {
    json!({"type":"content","content":{"type":"text","text":text}})
}

/// Changes every text a call reported.
pub fn each_text(call: &mut Value, change: impl Fn(&str) -> String) {
    for part in call["content"].as_array_mut().into_iter().flatten() {
        if let Some(text) = part["content"]["text"].as_str() {
            part["content"]["text"] = json!(change(text));
        }
    }
}

pub fn merge(known: &mut Value, update: Value) {
    if let Value::Object(update) = update {
        for (key, value) in update {
            if !value.is_null() {
                known[key] = value;
            }
        }
    }
}

/// A refusal in words of ours, which [`crate::acp_agents`] shows as they are.
pub fn refusal(id: &Value, words: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32603,"message":words,"d1v":words}})
}

pub fn to_client(frame: Value) -> Frames {
    Frames {
        to_client: vec![frame],
        ..Frames::default()
    }
}

pub fn to_agent(frame: Value) -> Frames {
    Frames {
        to_agent: vec![frame],
        ..Frames::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_old_conversation_is_loaded_when_it_cannot_be_resumed() {
        let resume = json!({"id":2,"method":"session/resume"});
        let mut connection = Connection::default();
        assert_eq!(
            connection.outgoing(resume.clone())["method"],
            "session/resume"
        );
        connection.answered(&json!({"id":1,"result":{"agentCapabilities":{"loadSession":true}}}));
        assert_eq!(
            connection.outgoing(resume.clone())["method"],
            "session/load"
        );
        assert!(!connection.in_turn());
        assert!(connection.answered(&json!({"id":2,"result":{}})));
        connection.outgoing(json!({"id":3,"method":"session/prompt"}));
        assert!(connection.in_turn());
        assert!(!connection.answered(&json!({"id":3,"result":{}})));
        assert!(!connection.in_turn());
        connection.answered(&json!({"id":1,"result":{"agentCapabilities":{
            "loadSession":true,"sessionCapabilities":{"resume":{}}}}}));
        assert_eq!(connection.outgoing(resume)["method"], "session/resume");
    }

    #[test]
    fn the_last_word_on_a_call_has_its_diff_and_text() {
        let mut connection = Connection::default();
        let mut first = json!({"toolCallId":"c","status":"pending",
            "rawInput":{"path":"a","old_str":"x","new_str":"y"},
            "content":[{"type":"diff","path":"a","oldText":"x","newText":"y"}]});
        connection.complete(&mut first);
        assert_eq!(
            first["rawInput"],
            json!({"path":"a","old_string":"x","new_string":"y"})
        );
        let mut last = json!({"toolCallId":"c","status":"completed","rawOutput":{"content":"ok"}});
        connection.complete(&mut last);
        assert_eq!(last["content"][0]["type"], "diff");
        assert_eq!(last["content"][1], text("ok"));
    }
}

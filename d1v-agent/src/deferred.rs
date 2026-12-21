//! Rarely used tools are not offered with every request. Their definitions cost about
//! 3.7 KB, paid on every step of every turn, while most turns never need them. The
//! model sees their names in the system prompt and asks for the definitions with
//! `more_tools`; from then on, the rest of the session offers them like any other tool.
//! They stay registered all along, so a call that skips the lookup still runs.

use std::collections::HashSet;

use async_trait::async_trait;
use d1v_core::{ChatMessage, Tool, ToolContext, ToolOutput, ToolRegistry};
use d1v_proto::ToolDescriptor;
use serde_json::{Value, json};

pub const MORE_TOOLS: &str = "more_tools";

/// Tools whose definitions are sent only after `more_tools` asked for them.
pub const DEFERRED: [&str; 5] = [
    "sessions_list",
    "session_send",
    "session_read",
    "task_output",
    "task_stop",
];

pub fn is_deferred(name: &str) -> bool {
    DEFERRED.contains(&name)
}

/// The names the model has looked up, or called, earlier in the session.
pub fn unlocked(messages: &[ChatMessage]) -> HashSet<String> {
    let mut names = HashSet::new();
    for message in messages {
        let ChatMessage::Assistant { tool_calls, .. } = message else {
            continue;
        };
        for call in tool_calls {
            if is_deferred(&call.name) {
                names.insert(call.name.clone());
            } else if call.name == MORE_TOOLS
                && let Ok(arguments) = serde_json::from_str::<Value>(&call.arguments)
            {
                for name in arguments["names"].as_array().into_iter().flatten() {
                    if let Some(name) = name.as_str() {
                        names.insert(name.to_string());
                    }
                }
            }
        }
    }
    names
}

/// What a request offers: everything but the deferred tools nobody has asked for.
pub fn offered(tools: &[ToolDescriptor], unlocked: &HashSet<String>) -> Vec<ToolDescriptor> {
    tools
        .iter()
        .filter(|tool| !is_deferred(&tool.name) || unlocked.contains(&tool.name))
        .cloned()
        .collect()
}

/// Gives `registry` a `more_tools` for the deferred tools it holds, if any.
pub fn with_more_tools(mut registry: ToolRegistry) -> ToolRegistry {
    let held: Vec<ToolDescriptor> = registry
        .descriptors()
        .into_iter()
        .filter(|tool| is_deferred(&tool.name))
        .collect();
    if held.is_empty() {
        registry = registry.filtered(|tool| tool.name != MORE_TOOLS);
    } else {
        registry.register(std::sync::Arc::new(MoreTools { held }));
    }
    registry
}

struct MoreTools {
    held: Vec<ToolDescriptor>,
}

#[async_trait]
impl Tool for MoreTools {
    fn descriptor(&self) -> ToolDescriptor {
        let names: Vec<&str> = self.held.iter().map(|tool| tool.name.as_str()).collect();
        ToolDescriptor {
            name: MORE_TOOLS.into(),
            description: format!(
                "Get the definitions of tools that are not listed yet: {}. Call it first, then use them.",
                names.join(", ")
            ),
            parameters: json!({
                "type": "object",
                "properties": {"names": {"type": "array", "items": {"type": "string"}}},
                "required": ["names"],
                "additionalProperties": false
            }),
            read_only: true,
        }
    }

    async fn call(&self, _ctx: &ToolContext, arguments: Value) -> ToolOutput {
        self.lookup(&arguments)
    }
}

impl MoreTools {
    fn lookup(&self, arguments: &Value) -> ToolOutput {
        let Some(names) = arguments["names"].as_array() else {
            return ToolOutput::error("`names` must be a list of tool names");
        };
        let mut out = Vec::new();
        for name in names.iter().filter_map(Value::as_str) {
            match self.held.iter().find(|tool| tool.name == name) {
                Some(tool) => out.push(format!(
                    "{}: {}\nparameters: {}",
                    tool.name, tool.description, tool.parameters
                )),
                None => out.push(format!("{name}: not a deferred tool")),
            }
        }
        if out.is_empty() {
            return ToolOutput::error("`names` is empty");
        }
        ToolOutput::ok(format!(
            "{}\n\nThese tools can be called now.",
            out.join("\n\n")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use d1v_core::ToolCallRequest;

    fn assistant(name: &str, arguments: &str) -> ChatMessage {
        ChatMessage::Assistant {
            text: String::new(),
            reasoning: None,
            reasoning_meta: Default::default(),
            tool_calls: vec![ToolCallRequest {
                id: "c".into(),
                name: name.into(),
                arguments: arguments.into(),
            }],
        }
    }

    fn descriptor(name: &str) -> ToolDescriptor {
        ToolDescriptor {
            name: name.into(),
            description: format!("{name} does a thing"),
            parameters: json!({"type": "object"}),
            read_only: false,
        }
    }

    #[test]
    fn deferred_tools_are_offered_once_looked_up_or_called() {
        let tools: Vec<_> = ["read", "session_send", "task_stop", MORE_TOOLS]
            .into_iter()
            .map(descriptor)
            .collect();
        let names = |unlocked: &HashSet<String>| -> Vec<String> {
            offered(&tools, unlocked)
                .into_iter()
                .map(|t| t.name)
                .collect()
        };
        assert_eq!(names(&HashSet::new()), ["read", MORE_TOOLS]);

        let looked_up = unlocked(&[assistant(
            MORE_TOOLS,
            r#"{"names":["session_send","nope"]}"#,
        )]);
        assert_eq!(names(&looked_up), ["read", "session_send", MORE_TOOLS]);

        let called = unlocked(&[assistant("task_stop", "{}")]);
        assert_eq!(names(&called), ["read", "task_stop", MORE_TOOLS]);

        // Malformed arguments unlock nothing and do not fail.
        assert!(unlocked(&[assistant(MORE_TOOLS, "{bad")]).is_empty());
    }

    #[test]
    fn more_tools_returns_the_definitions_it_holds() {
        let tool = MoreTools {
            held: vec![descriptor("session_send")],
        };
        assert!(tool.descriptor().description.contains("session_send"));
        let out = tool.lookup(&json!({"names": ["session_send", "read"]}));
        assert!(matches!(out.status, d1v_proto::ToolStatus::Ok));
        assert!(out.output.contains("session_send does a thing"));
        assert!(out.output.contains("read: not a deferred tool"));
        let error =
            |arguments: Value| !matches!(tool.lookup(&arguments).status, d1v_proto::ToolStatus::Ok);
        assert!(error(json!({"names": []})));
        assert!(error(json!({})));
    }
}

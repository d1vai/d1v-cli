//! The `wrap_up` tool. The turn loop turns its call into `TurnFinished.wrap_up` instead
//! of running it; the tool body only exists so a stray call outside the main loop still
//! gets a result.

use async_trait::async_trait;
use d1v_core::{Tool, ToolContext, ToolOutput};
use d1v_proto::{ToolDescriptor, WrapUp};
use serde_json::{Value, json};

pub const WRAP_UP_TOOL: &str = "wrap_up";

pub struct WrapUpTool;

#[async_trait]
impl Tool for WrapUpTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: WRAP_UP_TOOL.into(),
            description: "End a turn that changed files or ran commands with a short recap for the user. Call it last, after your final message.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "recap": {"type": "string", "description": "Two or three sentences on where things stand."},
                    "ask": {"type": "string", "description": "At most one question for the user, if a decision is needed."},
                    "actions": {"type": "array", "items": {"type": "string"}, "description": "Short suggested next steps the user can pick."}
                },
                "required": ["recap"],
                "additionalProperties": false
            }),
            read_only: true,
        }
    }

    async fn call(&self, _ctx: &ToolContext, arguments: Value) -> ToolOutput {
        match parse(&arguments) {
            Ok(_) => ToolOutput::ok("Recorded."),
            Err(error) => ToolOutput::error(error),
        }
    }
}

/// Validates and converts the call's arguments.
pub fn parse(arguments: &Value) -> Result<WrapUp, String> {
    let recap = arguments
        .get("recap")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|recap| !recap.is_empty())
        .ok_or("invalid arguments: `recap` must be a non-empty string")?;
    let ask = arguments
        .get("ask")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|ask| !ask.is_empty())
        .map(str::to_string);
    let actions = match arguments.get("actions") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str().map(str::trim))
            .filter(|item| !item.is_empty())
            .map(str::to_string)
            .collect(),
        Some(Value::String(text)) => serde_json::from_str::<Vec<String>>(text)
            .map_err(|_| "invalid arguments: `actions` must be an array of strings")?,
        Some(_) => return Err("invalid arguments: `actions` must be an array of strings".into()),
    };
    Ok(WrapUp {
        recap: recap.to_string(),
        ask,
        actions,
    })
}

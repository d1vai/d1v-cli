//! The `connect_browser` tool, offered while no browser is connected. It runs nothing:
//! its result makes the app show a card that connects one.

use async_trait::async_trait;
use d1v_core::{Tool, ToolContext, ToolOutput};
use d1v_proto::ToolDescriptor;
use serde_json::{Value, json};

pub const CONNECT_BROWSER_TOOL: &str = "connect_browser";

const SHOWN: &str = "The user now sees a \"Connect browser\" card. Nothing is connected yet: wait for them, or go on without the browser. Once it is connected, the chrome_ tools appear.";

/// What the app draws the card from, on the call's result.
pub fn card() -> Value {
    json!({"connect_browser": true})
}

pub struct ConnectBrowserTool;

#[async_trait]
impl Tool for ConnectBrowserTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: CONNECT_BROWSER_TOOL.into(),
            description: "Call when the task needs the user's own browser: none is connected. Shows them a card to connect it.".into(),
            parameters: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            read_only: true,
        }
    }

    async fn call(&self, ctx: &ToolContext, _arguments: Value) -> ToolOutput {
        if ctx.services.external.browser_connected() {
            return ToolOutput::ok("A browser is already connected: use the chrome_ tools.");
        }
        let mut output = ToolOutput::ok(SHOWN);
        output.detail = Some(card());
        output
    }
}

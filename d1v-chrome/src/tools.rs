//! The tools the bridge offers the daemon on behalf of the extension.
//!
//! `read_only` decides whether the daemon's approval flow applies: anything that
//! clicks, types, runs script, opens, closes or navigates a tab is not read-only.

use std::time::Duration;

use d1v_proto::ToolDescriptor;
use serde_json::{Value, json};

/// Provider name used with `providers.register`.
pub const PROVIDER: &str = "chrome";

const TAB_ID: &str = "Id of a tab shared with the agent (see chrome_tabs_list). Defaults to the tab the agent used last.";

fn tool(name: &str, description: &str, parameters: Value, read_only: bool) -> ToolDescriptor {
    ToolDescriptor {
        name: name.to_string(),
        description: description.to_string(),
        parameters,
        read_only,
    }
}

/// Every tool, in the order they are registered.
pub fn descriptors() -> Vec<ToolDescriptor> {
    vec![
        tool(
            "chrome_tabs_list",
            "List the tabs in the user's Chrome that are shared with the agent: tabs the agent opened and tabs the user dragged into the \"D1V\" tab group. Other tabs are never visible to the agent.",
            json!({"type": "object", "properties": {}, "additionalProperties": false}),
            true,
        ),
        tool(
            "chrome_tab_open",
            "Open a new tab in the user's Chrome (inside the \"D1V\" tab group) and wait for it to load. Only http and https URLs.",
            json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "http(s) URL to open." },
                    "background": { "type": "boolean", "description": "Open without switching to the tab. Default false." }
                },
                "required": ["url"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "chrome_tab_close",
            "Close a tab shared with the agent.",
            json!({
                "type": "object",
                "properties": { "tab_id": { "type": "integer", "description": "Tab to close." } },
                "required": ["tab_id"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "chrome_tab_activate",
            "Bring a shared tab to the front of its window.",
            json!({
                "type": "object",
                "properties": { "tab_id": { "type": "integer", "description": "Tab to activate." } },
                "required": ["tab_id"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "chrome_navigate",
            "Navigate a shared tab: give `url` to load a page, or `action` to go back, forward or reload. Waits for the page to load.",
            json!({
                "type": "object",
                "properties": {
                    "tab_id": { "type": "integer", "description": TAB_ID },
                    "url": { "type": "string", "description": "http(s) URL to load." },
                    "action": { "type": "string", "enum": ["back", "forward", "reload"] }
                },
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "chrome_read_page",
            "Read the page as an accessibility-tree-like outline. Interactive elements carry refs such as [ref=e12] for chrome_click and chrome_type; refs stay valid while the element is on the page. A page longer than the cap keeps what is on and near the screen in full and summarises the rest (controls and headings, then headings only); scroll or use chrome_find for the rest.",
            json!({
                "type": "object",
                "properties": {
                    "tab_id": { "type": "integer", "description": TAB_ID },
                    "interactive_only": { "type": "boolean", "description": "Only list links, buttons, fields and other controls." },
                    "max_chars": { "type": "integer", "minimum": 1000, "maximum": 100000, "description": "Cap on the outline length. Default 20000." }
                },
                "additionalProperties": false
            }),
            true,
        ),
        tool(
            "chrome_get_text",
            "Get the visible text of the page (innerText), capped.",
            json!({
                "type": "object",
                "properties": {
                    "tab_id": { "type": "integer", "description": TAB_ID },
                    "max_chars": { "type": "integer", "minimum": 1000, "maximum": 200000, "description": "Default 50000." }
                },
                "additionalProperties": false
            }),
            true,
        ),
        tool(
            "chrome_find",
            "Find elements whose text, label or placeholder contains the query. Returns refs usable with chrome_click and chrome_type.",
            json!({
                "type": "object",
                "properties": {
                    "tab_id": { "type": "integer", "description": TAB_ID },
                    "query": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Default 20." }
                },
                "required": ["query"],
                "additionalProperties": false
            }),
            true,
        ),
        tool(
            "chrome_guide",
            "For a walkthrough, highlight one shared-tab ref or a rect [x,y,width,height] in a fresh chrome_screenshot and show a short caption. Wait for the user's trusted click (status=clicked) or, with expect_text, new visible page text after that click (status=verified). Esc stops. Never substitute chrome_click or script, even on timeout or unsupported extensions.",
            json!({
                "type": "object",
                "properties": {
                    "tab_id": { "type": "integer", "description": "Shared tab id from chrome_tabs_list." },
                    "ref": { "type": "string", "description": "Current ref from chrome_find or chrome_read_page in that tab." },
                    "rect": { "type": "array", "items": { "type": "number" }, "minItems": 4, "maxItems": 4, "description": "For canvas/unlabeled controls only: rectangle in the most recent screenshot image pixels. Supply rect or ref, never both." },
                    "caption": { "type": "string", "minLength": 1, "maxLength": 160 },
                    "expect_text": { "type": "string", "minLength": 1, "maxLength": 200 },
                    "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 60000, "description": "Default 45000." }
                },
                "required": ["tab_id", "caption"],
                "additionalProperties": false
            }),
            true,
        ),
        tool(
            "chrome_click",
            "Click an element by ref, or a point by viewport coordinates (CSS pixels).",
            json!({
                "type": "object",
                "properties": {
                    "tab_id": { "type": "integer", "description": TAB_ID },
                    "ref": { "type": "string", "description": "Element ref from chrome_read_page or chrome_find." },
                    "x": { "type": "number" },
                    "y": { "type": "number" },
                    "button": { "type": "string", "enum": ["left", "right", "middle"] },
                    "double": { "type": "boolean" }
                },
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "chrome_type",
            "Type text into a field (by ref, or the focused element). Replaces the field's content unless `clear` is false. For a native single-select, pass its ref and the exact visible option label or value as text. This dispatches synthetic input/change events that some sites ignore; read the page to verify. Never types into password fields.",
            json!({
                "type": "object",
                "properties": {
                    "tab_id": { "type": "integer", "description": TAB_ID },
                    "ref": { "type": "string" },
                    "text": { "type": "string" },
                    "clear": { "type": "boolean", "description": "Default true." },
                    "submit": { "type": "boolean", "description": "Press Enter afterwards." }
                },
                "required": ["text"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "chrome_press_key",
            "Press a key or chord in the focused element, e.g. \"Enter\", \"Escape\", \"Tab\", \"ArrowDown\", \"ctrl+a\", \"Meta+Shift+K\".",
            json!({
                "type": "object",
                "properties": {
                    "tab_id": { "type": "integer", "description": TAB_ID },
                    "key": { "type": "string" }
                },
                "required": ["key"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "chrome_scroll",
            "Scroll the page by a distance, to the top or bottom, or until an element (ref) is in view. Changes only the viewport.",
            json!({
                "type": "object",
                "properties": {
                    "tab_id": { "type": "integer", "description": TAB_ID },
                    "ref": { "type": "string" },
                    "dx": { "type": "number" },
                    "dy": { "type": "number", "description": "Pixels; positive scrolls down." },
                    "to": { "type": "string", "enum": ["top", "bottom"] }
                },
                "additionalProperties": false
            }),
            true,
        ),
        tool(
            "chrome_screenshot",
            "Take a screenshot of the visible part of a shared tab, at CSS-pixel size (at most 1568 px on the long side), as JPEG unless the user chose another format. The text result gives the size and how image coordinates map to chrome_click x,y.",
            json!({
                "type": "object",
                "properties": {
                    "tab_id": { "type": "integer", "description": TAB_ID },
                    "format": { "type": "string", "enum": ["jpeg", "webp", "png"], "description": "Override the user's setting; png only when exact pixels matter." },
                    "quality": { "type": "integer", "minimum": 10, "maximum": 100, "description": "JPEG/WebP quality. Default from the user's setting (80)." }
                },
                "additionalProperties": false
            }),
            true,
        ),
        tool(
            "chrome_console_messages",
            "Console messages and uncaught errors of a shared tab, captured since D1V attached to it.",
            json!({
                "type": "object",
                "properties": {
                    "tab_id": { "type": "integer", "description": TAB_ID },
                    "level": { "type": "string", "enum": ["error", "warning", "info", "log", "debug"], "description": "Only this level and above." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500, "description": "Most recent N. Default 100." },
                    "clear": { "type": "boolean", "description": "Forget the returned messages." }
                },
                "additionalProperties": false
            }),
            true,
        ),
        tool(
            "chrome_network_requests",
            "Network requests of a shared tab, captured since D1V attached to it: method, status, type, URL.",
            json!({
                "type": "object",
                "properties": {
                    "tab_id": { "type": "integer", "description": TAB_ID },
                    "url_contains": { "type": "string" },
                    "failed_only": { "type": "boolean" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 300, "description": "Most recent N. Default 100." },
                    "clear": { "type": "boolean" }
                },
                "additionalProperties": false
            }),
            true,
        ),
        tool(
            "chrome_evaluate",
            "Run a JavaScript expression in the page and return its JSON value. Can change the page and act as the signed-in user.",
            json!({
                "type": "object",
                "properties": {
                    "tab_id": { "type": "integer", "description": TAB_ID },
                    "expression": { "type": "string" }
                },
                "required": ["expression"],
                "additionalProperties": false
            }),
            false,
        ),
        tool(
            "chrome_wait_for",
            "Wait until a CSS selector matches or a text appears (or the page finishes loading when neither is given).",
            json!({
                "type": "object",
                "properties": {
                    "tab_id": { "type": "integer", "description": TAB_ID },
                    "selector": { "type": "string" },
                    "text": { "type": "string" },
                    "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 60000, "description": "Default 10000." }
                },
                "additionalProperties": false
            }),
            true,
        ),
        tool(
            "chrome_batch",
            "Batch known steps on a shared tab to save model round trips. For comparisons, calculations, or multiple constraints, provide checks with brief facts from the page: compare candidates, quantities, mutually exclusive choices, calculations and units. Include only final choices in actions. Use exact unique control names from chrome_read_page, and [name, option] for native single-selects: actions [[\"Blue\"], [\"Quantity\", \"2\"], [\"Preview\"]] clicks Blue, fills Quantity and clicks Preview. A bare name also clicks. Names resolve at each step. Use tool objects with refs for duplicates. Stop for decisions or user input. Call chrome_guide separately. Stops at first failure unless stop_on_error is false.",
            json!({
                "type": "object",
                "properties": {
                    "tab_id": { "type": "integer", "description": "Default shared tab for actions. An action may override it." },
                    "actions": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 20,
                        "items": { "anyOf": [
                            { "type": "string", "minLength": 1 },
                            { "type": "array", "minItems": 1, "maxItems": 2, "items": { "type": ["string", "number"] } },
                            {
                                "type": "object",
                                "properties": {
                                    "tool": { "type": "string", "enum": [
                                        "chrome_navigate", "chrome_read_page", "chrome_get_text", "chrome_find",
                                        "chrome_click", "chrome_type", "chrome_press_key", "chrome_scroll",
                                        "chrome_wait_for", "chrome_evaluate", "chrome_console_messages",
                                        "chrome_network_requests"
                                    ] },
                                "arguments": { "type": "object", "description": "The arguments that tool takes on its own." }
                            },
                            "required": ["tool"],
                            "additionalProperties": false
                        }
                        ] }
                    },
                    "checks": { "type": "array", "maxItems": 20, "items": { "type": "string", "maxLength": 240 }, "description": "For tasks with comparisons, calculations or multiple constraints, briefly state the page facts and computed values used to choose the final actions. Omit for simple actions." },
                    "stop_on_error": { "type": "boolean", "description": "Default true." }
                },
                "required": ["actions"],
                "additionalProperties": false
            }),
            false,
        ),
    ]
}

pub fn is_known(name: &str) -> bool {
    descriptors().iter().any(|tool| tool.name == name)
}

/// How long the bridge waits for the extension to answer one call: the bridge-wide
/// limit, stretched for `chrome_wait_for` so its own timeout fires first.
pub fn call_timeout(tool: &str, arguments: &Value, limit: Duration) -> Duration {
    if tool == "chrome_wait_for" {
        let wait = arguments
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(10_000)
            .min(60_000);
        return (Duration::from_millis(wait) + Duration::from_secs(10))
            .min(limit.max(Duration::from_secs(1)));
    }
    limit
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_unique_prefixed_and_schemas_are_objects() {
        let tools = descriptors();
        let mut names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), tools.len());
        assert_eq!(tools.len(), 19);
        for tool in &tools {
            assert!(tool.name.starts_with("chrome_"), "{}", tool.name);
            assert_eq!(tool.parameters["type"], "object", "{}", tool.name);
        }
    }

    #[test]
    fn batch_checks_are_optional_and_keep_existing_actions() {
        let batch = descriptors()
            .into_iter()
            .find(|tool| tool.name == "chrome_batch")
            .unwrap();
        assert_eq!(batch.parameters["properties"]["checks"]["type"], "array");
        assert_eq!(batch.parameters["required"], json!(["actions"]));
        assert_eq!(batch.parameters["properties"]["actions"]["type"], "array");
    }

    #[test]
    fn acting_tools_are_not_read_only() {
        let read_only = |name: &str| {
            descriptors()
                .into_iter()
                .find(|tool| tool.name == name)
                .unwrap()
                .read_only
        };
        for name in [
            "chrome_tab_open",
            "chrome_tab_close",
            "chrome_tab_activate",
            "chrome_navigate",
            "chrome_click",
            "chrome_type",
            "chrome_press_key",
            "chrome_evaluate",
            "chrome_batch",
        ] {
            assert!(!read_only(name), "{name} must ask");
        }
        for name in [
            "chrome_tabs_list",
            "chrome_read_page",
            "chrome_get_text",
            "chrome_find",
            "chrome_guide",
            "chrome_screenshot",
            "chrome_console_messages",
            "chrome_network_requests",
            "chrome_wait_for",
            "chrome_scroll",
        ] {
            assert!(read_only(name), "{name} only reads");
        }
    }
}

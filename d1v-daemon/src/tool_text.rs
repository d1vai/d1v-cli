//! Tool requests written as text. Local agents are asked for replies, not given D1V's tools, so
//! a model asks for one in its reply: `{"d1v_tool": name, "arguments": {…}}`. Models also fall
//! back to the forms they were trained on, and those are read as well.
use d1v_core::ToolCallRequest;
use d1v_proto::ToolDescriptor;
use serde_json::{Map, Value, json};

type Call = (String, Map<String, Value>);
type Requests<'a> = (&'a str, Vec<Call>);

/// What a request looks like in the conversation and in the instructions.
pub fn written(name: &str, arguments: &Value) -> String {
    // Written by hand: a `Value` would sort the name after the arguments.
    format!(r#"{{"d1v_tool":{},"arguments":{arguments}}}"#, json!(name))
}

/// What a reply ends with when nothing is left to do.
pub const DONE: &str = r#"{"d1v_done":true}"#;

/// Takes [`DONE`] off the end of a reply, `None` when it is not there.
pub fn done(text: &str) -> Option<&str> {
    let end = text.trim_end_matches(|c: char| c.is_whitespace() || c == '`');
    let start = end.rfind('{')?;
    let mark: Value = serde_json::from_str(&end[start..]).ok()?;
    if mark.get("d1v_done").is_none() || mark.get("d1v_tool").is_some() {
        return None;
    }
    let said = text[..start].trim_end();
    let fence = said.rfind('\n').map_or(0, |at| at + 1);
    let opened = said.matches("```").count() % 2 == 1 && said[fence..].starts_with("```");
    let said = if opened { &said[..fence] } else { said };
    Some(said.trim_end())
}

/// The requests a reply ends with, and what it says before them. One that is cut short, or
/// that text follows, is not one.
pub fn requests(text: &str, tools: &[ToolDescriptor]) -> Option<(String, Vec<ToolCallRequest>)> {
    finish(json_requests(text, tools, false).or_else(|| tagged_requests(text, tools))?)
}

/// The first requests of a reply that goes on after them, usually with results it made up.
pub fn first_requests(
    text: &str,
    tools: &[ToolDescriptor],
) -> Option<(String, Vec<ToolCallRequest>)> {
    finish(json_requests(text, tools, true)?)
}

/// Whether a reply goes on after its first `count` requests with more of the conversation: the
/// next requests, or results that nothing produced.
pub fn makes_up(text: &str, count: usize) -> bool {
    text.matches("\"d1v_tool\"").count() > count
        || text.contains("{\"result\"")
        || text.contains("\"result\":")
}

/// Whether a reply without readable requests seems to hold one all the same.
pub fn seems_to_request(text: &str, tools: &[ToolDescriptor]) -> bool {
    let marks = [
        "\"d1v_tool\"",
        "<tool_call",
        "<function_call",
        "<invoke ",
        "<function=",
    ];
    marks.iter().any(|mark| text.contains(mark))
        || text.contains("\"arguments\"")
            && tools
                .iter()
                .any(|tool| text.contains(&format!("\"{}\"", tool.name)))
}

fn finish((before, calls): Requests<'_>) -> Option<(String, Vec<ToolCallRequest>)> {
    if calls.is_empty() {
        return None;
    }
    let calls = calls
        .into_iter()
        .map(|(name, arguments)| ToolCallRequest {
            id: d1v_core::new_id("call"),
            name,
            arguments: Value::Object(arguments).to_string(),
        })
        .collect();
    Some((before.trim().to_string(), calls))
}

/// The calls a JSON value stands for. An unknown name goes through when it was asked for the
/// way D1V says: the answer to it tells the model what there is.
fn calls(value: &Value, tools: &[ToolDescriptor], out: &mut Vec<Call>) -> Option<()> {
    if let Some(list) = value.as_array() {
        return list.iter().try_for_each(|value| calls(value, tools, out));
    }
    let object = value.as_object()?;
    if let Some(list) = object.get("tool_calls").filter(|list| list.is_array()) {
        return calls(list, tools, out);
    }
    // `{"d1v_tool": {"name": …, "arguments": …}}`, and OpenAI's `function`.
    for key in ["d1v_tool", "function"] {
        if let Some(inner) = object.get(key).filter(|inner| inner.is_object()) {
            return calls(inner, tools, out);
        }
    }
    let ours = object.get("d1v_tool").and_then(Value::as_str);
    let name = ours.or_else(|| {
        ["name", "tool", "tool_name", "function"]
            .iter()
            .find_map(|key| object.get(*key)?.as_str())
            .filter(|name| tools.iter().any(|tool| tool.name == *name))
    })?;
    let arguments = ["arguments", "input", "parameters", "args"]
        .iter()
        .find_map(|key| match object.get(*key)? {
            Value::Object(arguments) => Some(arguments.clone()),
            // OpenAI's form has them as text.
            Value::String(text) => serde_json::from_str(text).ok(),
            _ => None,
        });
    let arguments = match arguments {
        Some(arguments) => arguments,
        // `{"d1v_tool": "read", "path": "a.txt"}`
        None if ours.is_some() && !object.contains_key("arguments") => object
            .iter()
            .filter(|(key, _)| *key != "d1v_tool")
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
        None => return None,
    };
    out.push((name.to_string(), arguments));
    Some(())
}

/// Requests in JSON, fenced or not, on a line of their own or right after the text. With
/// `lenient` they may be followed by anything.
fn json_requests<'a>(
    text: &'a str,
    tools: &[ToolDescriptor],
    lenient: bool,
) -> Option<Requests<'a>> {
    let is_fence = |line: &&str| line.trim_start().starts_with("```");
    let (start, found) = text.match_indices(['{', '[']).find_map(|(start, _)| {
        if !text[start + 1..].trim_start().starts_with(['"', '{']) || text[..start].ends_with('`') {
            return None;
        }
        // A JSON string has no line breaks, so no line of a request looks like a fence.
        let rest: String = text[start..]
            .lines()
            .filter(|line| !is_fence(line))
            .flat_map(|line| [line, "\n"])
            .collect();
        let mut found = vec![];
        for value in serde_json::Deserializer::from_str(&rest).into_iter::<Value>() {
            let read = value
                .ok()
                .and_then(|value| calls(&value, tools, &mut found));
            if read.is_none() {
                if lenient && !found.is_empty() {
                    break;
                }
                return None;
            }
        }
        Some((start, found))
    })?;
    let before = text[..start].trim_end();
    // The code block opened for the request goes with it.
    let before = match before.rsplit_once("```") {
        Some((said, language))
            if before.matches("```").count() % 2 == 1
                && language.chars().all(|c| c.is_ascii_alphanumeric()) =>
        {
            said
        }
        _ => before,
    };
    Some((before, found))
}

/// The arguments of a request in tags: text is written as it is, everything else as JSON.
fn argument(tools: &[ToolDescriptor], name: &str, key: &str, value: &str) -> Value {
    let is_text = tools
        .iter()
        .find(|tool| tool.name == name)
        .is_some_and(|tool| tool.parameters["properties"][key]["type"] == "string");
    (!is_text)
        .then(|| serde_json::from_str(value.trim()).ok())
        .flatten()
        .unwrap_or_else(|| json!(value))
}

fn tagged_requests<'a>(text: &'a str, tools: &[ToolDescriptor]) -> Option<Requests<'a>> {
    tool_call_tags(text, tools).or_else(|| invoke_tags(text, tools))
}

/// `<tool_call>name<arg_key>k</arg_key><arg_value>v</arg_value></tool_call>`, where every tag
/// may carry the same `:suffix` and the opening `<arg_value>` may be missing, or
/// `<tool_call>{"name": …, "arguments": …}</tool_call>`.
fn tool_call_tags<'a>(text: &'a str, tools: &[ToolDescriptor]) -> Option<Requests<'a>> {
    let start = text.find("<tool_call")?;
    let (open, _) = text[start..].split_once('>')?;
    let suffix = open
        .strip_prefix("<tool_calls")
        .or_else(|| open.strip_prefix("<tool_call"))?;
    let mark = suffix.strip_prefix(':').unwrap_or(suffix);
    if !mark.chars().all(|c| c.is_ascii_alphanumeric()) || suffix.is_empty() != mark.is_empty() {
        return None;
    }
    let tag = |name: &str| format!("<{name}{suffix}>");
    let mut rest = text[start..].trim();
    if let Some(inner) = rest.strip_prefix(tag("tool_calls").as_str()) {
        rest = inner.strip_suffix(tag("/tool_calls").as_str())?.trim();
    }
    let mut found = vec![];
    while !rest.is_empty() {
        let (call, after) = rest
            .strip_prefix(tag("tool_call").as_str())?
            .split_once(tag("/tool_call").as_str())?;
        rest = after.trim_start();
        if call.trim_start().starts_with('{') {
            calls(&serde_json::from_str(call.trim()).ok()?, tools, &mut found)?;
            continue;
        }
        let key = tag("arg_key");
        let mut parts = call.split(key.as_str());
        let name = parts.next()?.trim();
        let mut arguments = Map::new();
        for part in parts {
            let (key, value) = part.split_once(tag("/arg_key").as_str())?;
            let value = value.trim_end().strip_suffix(tag("/arg_value").as_str())?;
            let value = value
                .trim_start()
                .strip_prefix(tag("arg_value").as_str())
                .unwrap_or(value);
            let key = key.trim();
            arguments.insert(key.to_string(), argument(tools, name, key, value));
        }
        found.push((name.to_string(), arguments));
    }
    Some((&text[..start], found))
}

/// `<invoke name="read"><parameter name="path">a.txt</parameter></invoke>`, one or more, alone
/// or inside `<function_calls>`.
fn invoke_tags<'a>(text: &'a str, tools: &[ToolDescriptor]) -> Option<Requests<'a>> {
    let start = text
        .find("<function_calls>")
        .or_else(|| text.find("<invoke name=\""))?;
    let mut rest = text[start..].trim();
    if let Some(inner) = rest.strip_prefix("<function_calls>") {
        rest = inner.strip_suffix("</function_calls>")?.trim();
    }
    let mut found = vec![];
    while !rest.is_empty() {
        let (name, inner) = rest.strip_prefix("<invoke name=\"")?.split_once("\">")?;
        let (mut inner, after) = inner.split_once("</invoke>")?;
        rest = after.trim_start();
        let mut arguments = Map::new();
        inner = inner.trim();
        while !inner.is_empty() {
            let (key, value) = inner
                .strip_prefix("<parameter name=\"")?
                .split_once("\">")?;
            let (value, more) = value.split_once("</parameter>")?;
            arguments.insert(key.to_string(), argument(tools, name, key, value));
            inner = more.trim_start();
        }
        found.push((name.to_string(), arguments));
    }
    Some((&text[..start], found))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools() -> Vec<ToolDescriptor> {
        let tool = |name: &str, parameters: Value| ToolDescriptor {
            name: name.into(),
            description: String::new(),
            parameters,
            read_only: false,
        };
        vec![
            tool(
                "shell",
                json!({"properties": {"command": {"type": "string"}, "timeout": {"type": "integer"}}}),
            ),
            tool(
                "more_tools",
                json!({"properties": {"names": {"type": "array"}}}),
            ),
        ]
    }

    fn plain(found: Option<(String, Vec<ToolCallRequest>)>) -> Option<(String, Value)> {
        found.map(|(before, calls)| {
            let calls: Vec<_> = calls
                .iter()
                .map(|c| json!([c.name, serde_json::from_str::<Value>(&c.arguments).unwrap()]))
                .collect();
            (before, json!(calls))
        })
    }

    fn read(text: &str) -> Option<(String, Value)> {
        plain(requests(text, &tools()))
    }

    const REQUEST: &str = r#"{"d1v_tool": "shell", "arguments": {"command": "ls"}}"#;

    fn ls() -> Value {
        json!([["shell", {"command": "ls"}]])
    }

    #[test]
    fn a_request_is_read_as_it_is_written() {
        let text = written("shell", &json!({"command": "ls"}));
        assert!(text.starts_with(r#"{"d1v_tool":"shell""#), "{text}");
        assert_eq!(read(&text), Some((String::new(), ls())));
        assert_eq!(read(REQUEST), Some((String::new(), ls())));
        // The agent answers this one with the tools there are.
        assert_eq!(
            read(r#"{"d1v_tool": "unknown", "arguments": {}}"#)
                .unwrap()
                .1,
            json!([["unknown", {}]])
        );
    }

    /// Every one of these came from a real model behind a local agent.
    #[test]
    fn other_ways_to_write_one_are_read() {
        for text in [
            // Claude Code (haiku, sonnet), Codex, Copilot
            r#"{"name":"shell","arguments":{"command":"ls"}}"#,
            // Codex (gpt-6-luna)
            r#"{"d1v_tool":{"name":"shell","arguments":{"command":"ls"}}}"#,
            "```json\n{\"d1v_tool\": \"shell\", \"arguments\": {\"command\": \"ls\"}}\n```",
            r#"{"d1v_tool": "shell", "command": "ls"}"#,
            r#"{"tool": "shell", "input": {"command": "ls"}}"#,
            r#"[{"name": "shell", "arguments": {"command": "ls"}}]"#,
            r#"{"tool_calls": [{"id": "1", "type": "function", "function": {"name": "shell", "arguments": "{\"command\": \"ls\"}"}}]}"#,
            r#"<tool_call>{"name": "shell", "arguments": {"command": "ls"}}</tool_call>"#,
            "<function_calls>\n<invoke name=\"shell\">\n<parameter name=\"command\">ls</parameter>\n</invoke>\n</function_calls>",
        ] {
            assert_eq!(read(text), Some((String::new(), ls())), "{text}");
            for before in ["我先确认模拟器的情况。", "Let me check.\n\n"] {
                assert_eq!(
                    read(&format!("{before}{text}")),
                    Some((before.trim().into(), ls())),
                    "{before}{text}"
                );
            }
        }
        let tagged = r#"<tool_calls:6124c78e><tool_call:6124c78e>more_tools<arg_key:6124c78e>names</arg_key:6124c78e>["task_output", "task_stop"]</arg_value:6124c78e></tool_call:6124c78e></tool_calls:6124c78e>"#;
        assert_eq!(
            read(tagged),
            Some((
                String::new(),
                json!([["more_tools", {"names": ["task_output", "task_stop"]}]])
            ))
        );
    }

    #[test]
    fn several_requests_and_the_text_before_them() {
        assert_eq!(
            read(&format!("```json\n{REQUEST}\n```\n```json\n{REQUEST}\n```"))
                .unwrap()
                .1,
            json!([["shell", {"command": "ls"}], ["shell", {"command": "ls"}]])
        );
        assert_eq!(
            read(
                "Now:\n<tool_call>shell<arg_key>command</arg_key><arg_value>42</arg_value><arg_key>timeout</arg_key><arg_value>7</arg_value></tool_call>"
            ),
            Some((
                "Now:".into(),
                json!([["shell", {"command": "42", "timeout": 7}]])
            ))
        );
        // An earlier code block belongs to the answer.
        assert_eq!(
            read(&format!("```js\n{{ a: 1 }}\n```\n{REQUEST}")),
            Some(("```js\n{ a: 1 }\n```".into(), ls()))
        );
    }

    #[test]
    fn answers_and_unfinished_requests_are_not_requests() {
        for text in [
            "The answer is 42.",
            r#"{"sum": 150, "names": ["adam"]}"#,
            r#"[{"name": "refresh", "path": "/api"}]"#,
            r#"{"name": "somebody else's", "arguments": {}}"#,
        ] {
            assert_eq!(read(text), None, "{text}");
            assert!(!seems_to_request(text, &tools()), "{text}");
        }
        for text in [
            &format!("Send this:\n{REQUEST}\nand it lists the files."),
            r#"{"d1v_tool": "shell", "arguments": {"command": "rm -rf bu"#,
            r#"{"name": "shell", "arguments": {"command": "rm -rf bu"#,
            "<tool_call>shell<arg_key>command</arg_key><arg_value>rm -rf bu",
            "<tool_call>shell<arg_key>command</arg_key><arg_value>rm -rf bu</tool_call>",
            "<tool_call:a1>shell<arg_key:b2>command</arg_key:b2></tool_call:b2>",
            "<invoke name=\"shell\"><parameter name=\"command\">rm -rf bu",
            "`<tool_call>` is a tag",
            &format!("A request looks like `{REQUEST}`."),
        ] {
            assert_eq!(read(text), None, "{text}");
            assert!(seems_to_request(text, &tools()), "{text}");
        }
    }

    #[test]
    fn the_done_mark_is_taken_off() {
        for (text, said) in [
            ("All set.\n{\"d1v_done\":true}", "All set."),
            ("All set. {\"d1v_done\": true}\n", "All set."),
            ("All set.\n```json\n{\"d1v_done\":true}\n```", "All set."),
            ("```sh\nls\n```\n{\"d1v_done\":true}", "```sh\nls\n```"),
            (DONE, ""),
        ] {
            assert_eq!(done(text), Some(said), "{text}");
        }
        for text in ["All set.", "{\"sum\": 1}", REQUEST, ""] {
            assert_eq!(done(text), None, "{text}");
        }
    }

    #[test]
    fn the_first_request_of_a_reply_that_goes_on() {
        let first = |text: &str| plain(first_requests(text, &tools()));
        // OpenCode (big-pickle): requests with made-up results between them.
        assert_eq!(
            first(&format!("先读取。\n{REQUEST}正在计算。\n{REQUEST}\n150")),
            Some(("先读取。".into(), ls()))
        );
        assert!(makes_up(&format!("{REQUEST}\n{REQUEST}"), 1));
        // Copilot (claude-haiku-4.5) wrote the result as well, and that all was done.
        let made_up = format!("{REQUEST}\n{{\"of\":\"shell\",\"result\":\"a.txt\"}}\nDone!");
        assert!(makes_up(&made_up, 1));
        assert_eq!(first(&made_up), Some((String::new(), ls())));
        assert!(!makes_up(
            &format!("Send this:\n{REQUEST}\nto list files."),
            1
        ));
        assert_eq!(first(r#"{"d1v_tool": "shell", "arguments": {"com"#), None);
        assert_eq!(first(&format!("It looks like `{REQUEST}`.")), None);
    }
}

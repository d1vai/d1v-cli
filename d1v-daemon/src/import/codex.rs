//! Codex rollouts: `~/.codex/sessions/YYYY/MM/DD/rollout-<time>-<id>.jsonl`, older ones
//! compressed as `.jsonl.zst`, archived ones in `~/.codex/archived_sessions`. Thread
//! names are in `~/.codex/session_index.jsonl` (the last line for an id wins).
//!
//! The first record, `session_meta`, also holds account ids: they are never read.

use std::{
    collections::HashMap,
    fs::File,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
};

use serde_json::Value;

use super::{
    Collector, Conversation, Found, Item, Message, Role, claude_code::contains, lines, parse_time,
};

/// Bytes read from the start of a compressed rollout to find its folder and first
/// prompt while listing.
const SCAN_BYTES: u64 = 2 * 1024 * 1024;

/// User text Codex adds around a prompt (context, instructions, images).
const INJECTED: &[&str] = &[
    "<environment_context",
    "<user_instructions",
    "<codex_internal_context",
    "<permissions",
    "<image",
    "</image",
    "<turn_aborted",
    "<user_shell_command",
    "# AGENTS.md instructions",
];

pub fn root(home: &Path) -> PathBuf {
    home.join(".codex")
}

/// Every rollout, by thread id (the UUID at the end of the file name).
pub fn find(home: &Path) -> Vec<Found> {
    let mut found = Vec::new();
    let codex = root(home);
    walk(&codex.join("sessions"), 0, &mut found);
    walk(&codex.join("archived_sessions"), 3, &mut found);
    found
}

fn walk(dir: &Path, depth: usize, found: &mut Vec<Found>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if depth < 3 {
            if path.is_dir() {
                walk(&path, depth + 1, found);
            }
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(stem) = name
            .strip_suffix(".jsonl")
            .or_else(|| name.strip_suffix(".jsonl.zst"))
        else {
            continue;
        };
        if !stem.starts_with("rollout-") || stem.len() < 36 {
            continue;
        }
        found.push(Found {
            source_id: stem[stem.len() - 36..].to_string(),
            path,
            updated: None,
        });
    }
}

/// Thread names by id.
pub fn names(home: &Path) -> HashMap<String, String> {
    let mut names = HashMap::new();
    let Ok(file) = File::open(root(home).join("session_index.jsonl")) else {
        return names;
    };
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let Ok(record) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let (Some(id), Some(name)) = (
            record.get("id").and_then(Value::as_str),
            record.get("thread_name").and_then(Value::as_str),
        ) && !name.trim().is_empty()
        {
            names.insert(id.to_string(), name.trim().to_string());
        }
    }
    names
}

fn compressed(path: &Path) -> bool {
    path.extension().and_then(|ext| ext.to_str()) == Some("zst")
}

/// What one line holds.
pub fn parse(line: &[u8]) -> Option<Item> {
    let head = &line[..line.len().min(200)];
    if contains(head, b"\"session_meta\"") {
        let record: Value = serde_json::from_slice(line).ok()?;
        let payload = record.get("payload")?;
        // Threads a subagent ran are not conversations of their own.
        if payload
            .get("source")
            .and_then(Value::as_object)
            .is_some_and(|source| source.contains_key("subagent"))
        {
            return Some(Item::Hidden);
        }
        let cwd = payload.get("cwd")?.as_str()?.to_string();
        let branch = payload
            .pointer("/git/branch")
            .and_then(Value::as_str)
            .map(str::to_string);
        return Some(Item::Place { cwd, branch });
    }
    if !contains(head, b"\"response_item\"") || !contains(line, b"\"type\":\"message\"") {
        return None;
    }
    let record: Value = serde_json::from_slice(line).ok()?;
    let payload = record.get("payload")?;
    if payload.get("type")?.as_str()? != "message" {
        return None;
    }
    let (role, kind) = match payload.get("role")?.as_str()? {
        "user" => (Role::User, "input_text"),
        "assistant" => (Role::Assistant, "output_text"),
        _ => return None,
    };
    let text = payload
        .get("content")?
        .as_array()?
        .iter()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some(kind))
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .filter(|text| role == Role::Assistant || !INJECTED.iter().any(|tag| text.starts_with(tag)))
        .collect::<Vec<_>>()
        .join("\n\n");
    if text.is_empty() {
        return None;
    }
    let at = record
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(parse_time)
        .unwrap_or(0);
    Some(Item::Message(Message { role, text, at }))
}

fn decoder(path: &Path) -> std::io::Result<Box<dyn BufRead>> {
    let file = File::open(path)?;
    if !compressed(path) {
        return Ok(Box::new(BufReader::new(file)));
    }
    let decoder = ruzstd::decoding::StreamingDecoder::new(BufReader::new(file))
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    Ok(Box::new(BufReader::with_capacity(256 * 1024, decoder)))
}

/// The last `limit` messages after `after`, with the folder; `name` is the thread
/// name from the index, if any.
pub fn read(
    path: &Path,
    limit: usize,
    after: Option<i64>,
    name: Option<&str>,
) -> std::io::Result<Conversation> {
    let mut collector = Collector::new(limit, after);
    if compressed(path) {
        for line in decoder(path)?.split(b'\n') {
            let line = line?;
            if line.len() > lines::MAX_LINE {
                continue;
            }
            if let Some(item) = parse(&line) {
                collector.forward(item);
            }
        }
        let mut conversation = collector.finish_forward();
        if let Some(name) = name {
            conversation.title = Some(name.to_string());
        }
        return Ok(conversation);
    }
    for line in lines::Backward::open(path)? {
        if let Some(item) = parse(&line)
            && !collector.backward(item)
        {
            break;
        }
    }
    let mut conversation = collector.finish_backward();
    // The folder is in the first record.
    let start = head(path, 1)?;
    conversation.title = name.map(str::to_string).or(start.title_or_first_message());
    conversation.cwd = start.cwd;
    conversation.branch = start.branch;
    conversation.hidden |= start.hidden;
    Ok(conversation)
}

/// The folder and the first `limit` messages, read from the start.
pub fn head(path: &Path, limit: usize) -> std::io::Result<Conversation> {
    let mut conversation = Conversation::default();
    let mut read_bytes = 0u64;
    for line in decoder(path)?.split(b'\n') {
        let line = line?;
        read_bytes += line.len() as u64 + 1;
        match parse(&line) {
            Some(Item::Place { cwd, branch }) if conversation.cwd.is_none() => {
                conversation.cwd = Some(cwd);
                conversation.branch = branch;
            }
            Some(Item::Hidden) => {
                conversation.hidden = true;
                break;
            }
            Some(Item::Message(message)) if message.role == Role::User => {
                conversation.messages.push(message);
            }
            _ => {}
        }
        if conversation.messages.len() >= limit || read_bytes > SCAN_BYTES {
            break;
        }
    }
    Ok(conversation)
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};

    use serde_json::json;

    use super::*;

    fn read_all(mut reader: impl Read) -> Vec<u8> {
        let mut out = Vec::new();
        reader.read_to_end(&mut out).unwrap();
        out
    }

    fn meta() -> String {
        format!(
            "{}\n",
            json!({"timestamp":"2026-12-18T07:00:00.000Z","type":"session_meta","payload":{
                "id":"019b0000-0000-7000-8000-000000000001","cwd":"/work/site",
                "creator_account_id":"never-copied","git":{"branch":"dev"}}})
        )
    }

    fn message(role: &str, kind: &str, text: &str, at: &str) -> String {
        format!(
            "{}\n",
            json!({"timestamp":at,"type":"response_item","payload":{"type":"message","role":role,
                "content":[{"type":kind,"text":text}]}})
        )
    }

    fn rollout() -> String {
        [
            meta(),
            message("developer", "input_text", "You are Codex", "2026-12-18T07:00:01.000Z"),
            message("user", "input_text", "<environment_context><cwd>/work/site</cwd></environment_context>", "2026-12-18T07:00:02.000Z"),
            message("user", "input_text", "Add a footer", "2026-12-18T07:00:03.000Z"),
            format!("{}\n", json!({"timestamp":"2026-12-18T07:00:04.000Z","type":"response_item","payload":{"type":"function_call","name":"exec","arguments":"{}"}})),
            format!("{}\n", json!({"timestamp":"2026-12-18T07:00:04.500Z","type":"event_msg","payload":{"type":"item_completed","item":{"type":"message","text":"dup"}}})),
            message("assistant", "output_text", "Added it.", "2026-12-18T07:00:05.000Z"),
        ]
        .concat()
    }

    fn check(conversation: &Conversation) {
        assert_eq!(conversation.cwd.as_deref(), Some("/work/site"));
        assert_eq!(conversation.branch.as_deref(), Some("dev"));
        let texts: Vec<(Role, &str)> = conversation
            .messages
            .iter()
            .map(|message| (message.role, message.text.as_str()))
            .collect();
        assert_eq!(
            texts,
            vec![(Role::User, "Add a footer"), (Role::Assistant, "Added it.")]
        );
    }

    #[test]
    fn reads_plain_rollouts_from_the_end() {
        let mut file = tempfile::Builder::new()
            .suffix(".jsonl")
            .tempfile()
            .unwrap();
        file.write_all(rollout().as_bytes()).unwrap();
        let conversation = read(file.path(), 20, None, None).unwrap();
        check(&conversation);
        assert_eq!(conversation.title.as_deref(), Some("Add a footer"));
        let named = read(file.path(), 20, None, Some("Footer")).unwrap();
        assert_eq!(named.title.as_deref(), Some("Footer"));
    }

    #[test]
    fn reads_compressed_rollouts_from_the_start() {
        let compressed = ruzstd::encoding::compress_to_vec(
            rollout().as_bytes(),
            ruzstd::encoding::CompressionLevel::Fastest,
        );
        assert_eq!(
            read_all(ruzstd::decoding::StreamingDecoder::new(&compressed[..]).unwrap()),
            rollout().as_bytes()
        );
        let mut file = tempfile::Builder::new()
            .suffix(".jsonl.zst")
            .tempfile()
            .unwrap();
        file.write_all(&compressed).unwrap();
        let conversation = read(file.path(), 20, None, Some("Footer")).unwrap();
        check(&conversation);
        assert_eq!(conversation.title.as_deref(), Some("Footer"));
        let after = parse_time("2026-12-18T07:00:04.000Z");
        let newer = read(file.path(), 20, after, None).unwrap();
        assert_eq!(newer.messages.len(), 1);
    }

    #[test]
    fn subagent_threads_are_hidden() {
        let line =
            json!({"type":"session_meta","payload":{"cwd":"/w","source":{"subagent":{"x":1}}}});
        assert_eq!(parse(line.to_string().as_bytes()), Some(Item::Hidden));
    }
}

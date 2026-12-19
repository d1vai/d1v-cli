//! GitHub Copilot CLI sessions: `~/.copilot/session-state/<id>/events.jsonl`, one event
//! per line (`user.message`, `assistant.message`, …), with `workspace.yaml` beside it
//! naming the folder and a summary.

use std::{
    fs::File,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
};

use serde_json::Value;

use super::{Collector, Conversation, Found, Item, Message, Role, parse_time, text_of};

pub fn root(home: &Path) -> PathBuf {
    home.join(".copilot").join("session-state")
}

pub fn find(home: &Path) -> Vec<Found> {
    let mut found = Vec::new();
    let Ok(folders) = std::fs::read_dir(root(home)) else {
        return found;
    };
    for folder in folders.flatten() {
        let events = folder.path().join("events.jsonl");
        if let (true, Some(id)) = (events.is_file(), folder.file_name().to_str()) {
            found.push(Found {
                source_id: id.to_string(),
                path: events,
                updated: None,
            });
        }
    }
    found
}

/// `key: value` of a flat YAML file.
fn yaml_value(text: &str, key: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let value = line.strip_prefix(key)?.strip_prefix(':')?.trim();
        let value = value.trim_matches(|c| c == '"' || c == '\'');
        (!value.is_empty()).then(|| value.to_string())
    })
}

pub fn read(path: &Path, limit: usize, after: Option<i64>) -> std::io::Result<Conversation> {
    let mut collector = Collector::new(limit, after);
    if let Some(workspace) = path
        .parent()
        .and_then(|folder| std::fs::read_to_string(folder.join("workspace.yaml")).ok())
    {
        if let Some(cwd) = yaml_value(&workspace, "cwd") {
            collector.forward(Item::Place {
                cwd,
                branch: yaml_value(&workspace, "branch"),
            });
        }
        if let Some(summary) = yaml_value(&workspace, "summary") {
            collector.forward(Item::Title {
                text: summary,
                strong: false,
            });
        }
    }
    for line in BufReader::new(File::open(path)?).split(b'\n') {
        let Ok(record) = serde_json::from_slice::<Value>(&line?) else {
            continue;
        };
        let role = match record["type"].as_str() {
            Some("user.message") => Role::User,
            Some("assistant.message") => Role::Assistant,
            Some("session.start") => {
                if let Some(cwd) = record["data"]["context"]["cwd"].as_str() {
                    collector.forward(Item::Place {
                        cwd: cwd.to_string(),
                        branch: None,
                    });
                }
                continue;
            }
            _ => continue,
        };
        let text = text_of(&record["data"]["content"]);
        if text.trim().is_empty() {
            continue;
        }
        let at = record["timestamp"]
            .as_str()
            .and_then(parse_time)
            .unwrap_or(0);
        collector.forward(Item::Message(Message { role, text, at }));
    }
    Ok(collector.finish_forward())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_messages_and_the_workspace_file() {
        let dir = std::env::temp_dir().join(format!("d1v-copilot-{}", std::process::id()));
        let session = dir.join(".copilot").join("session-state").join("sid-1");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::write(
            session.join("workspace.yaml"),
            "id: sid-1\ncwd: /work/app\nsummary: Add a test\n",
        )
        .unwrap();
        std::fs::write(
            session.join("events.jsonl"),
            [
                r#"{"type":"session.start","data":{"context":{"cwd":"/work/app"}}}"#,
                r#"{"type":"user.message","timestamp":"2026-07-01T10:00:00.000Z","data":{"content":"add a test"}}"#,
                r#"{"type":"tool.execution_start","data":{}}"#,
                r#"{"type":"assistant.message","timestamp":"2026-07-01T10:00:09.000Z","data":{"content":"Done."}}"#,
            ]
            .join("\n"),
        )
        .unwrap();
        let found = find(&dir);
        assert_eq!(found.len(), 1);
        let conversation = read(&found[0].path, 20, None).unwrap();
        assert_eq!(conversation.title.as_deref(), Some("Add a test"));
        assert_eq!(conversation.cwd.as_deref(), Some("/work/app"));
        assert_eq!(conversation.messages.len(), 2);
        std::fs::remove_dir_all(&dir).ok();
    }
}

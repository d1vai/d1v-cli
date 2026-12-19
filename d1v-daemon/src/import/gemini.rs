//! Gemini CLI chats: `~/.gemini/tmp/<project>/chats/session-*.json` (one JSON document
//! with a `messages` array) or `.jsonl` (one record per line). The folder of the project
//! is in `~/.gemini/tmp/<project>/.project_root`.

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{Collector, Conversation, Found, Item, Message, Role, parse_time, text_of};

pub fn root(home: &Path) -> PathBuf {
    home.join(".gemini").join("tmp")
}

pub fn find(home: &Path) -> Vec<Found> {
    let mut found = Vec::new();
    let Ok(projects) = std::fs::read_dir(root(home)) else {
        return found;
    };
    for project in projects.flatten() {
        let Ok(files) = std::fs::read_dir(project.path().join("chats")) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            let json = matches!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("json" | "jsonl")
            );
            let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if json && stem.starts_with("session-") {
                found.push(Found {
                    source_id: stem.to_string(),
                    path,
                    updated: None,
                });
            }
        }
    }
    found
}

fn project_root(path: &Path) -> Option<String> {
    let project = path.parent()?.parent()?;
    let text = std::fs::read_to_string(project.join(".project_root")).ok()?;
    let root = text.trim();
    (!root.is_empty()).then(|| root.to_string())
}

fn message(record: &Value) -> Option<Item> {
    let role = match record["type"].as_str()? {
        "user" => Role::User,
        "gemini" | "model" | "assistant" => Role::Assistant,
        _ => return None,
    };
    let text = text_of(&record["content"]);
    if text.trim().is_empty() {
        return None;
    }
    let at = record["timestamp"]
        .as_str()
        .and_then(parse_time)
        .unwrap_or(0);
    Some(Item::Message(Message { role, text, at }))
}

pub fn read(path: &Path, limit: usize, after: Option<i64>) -> std::io::Result<Conversation> {
    let text = std::fs::read_to_string(path)?;
    let mut collector = Collector::new(limit, after);
    if let Some(cwd) = project_root(path) {
        collector.forward(Item::Place { cwd, branch: None });
    }
    let records: Vec<Value> = if path.extension().and_then(|ext| ext.to_str()) == Some("jsonl") {
        text.lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    } else {
        let document: Value = serde_json::from_str(&text)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        if let Some(summary) = document["summary"]
            .as_str()
            .filter(|text| !text.trim().is_empty())
        {
            collector.forward(Item::Title {
                text: summary.trim().to_string(),
                strong: false,
            });
        }
        document["messages"].as_array().cloned().unwrap_or_default()
    };
    for record in &records {
        if let Some(item) = message(record) {
            collector.forward(item);
        }
    }
    Ok(collector.finish_forward())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_user_and_model_messages_of_a_chat() {
        let dir = std::env::temp_dir().join(format!("d1v-gemini-{}", std::process::id()));
        let chats = dir.join("tmp").join("app").join("chats");
        std::fs::create_dir_all(&chats).unwrap();
        std::fs::write(
            dir.join("tmp").join("app").join(".project_root"),
            "/work/app\n",
        )
        .unwrap();
        let path = chats.join("session-2026-07-01-abc.json");
        std::fs::write(
            &path,
            r#"{"sessionId":"abc","summary":"Plan the release","messages":[
              {"type":"user","timestamp":"2026-07-01T10:00:00.000Z","content":[{"text":"ship it?"}]},
              {"type":"info","content":"Update available"},
              {"type":"gemini","timestamp":"2026-07-01T10:00:05.000Z","content":"Not yet.","thoughts":[]}]}"#,
        )
        .unwrap();
        let found = find(&dir);
        assert_eq!(found.len(), 0, "the home folder is the parent of .gemini");
        let conversation = read(&path, 20, None).unwrap();
        assert_eq!(conversation.cwd.as_deref(), Some("/work/app"));
        assert_eq!(conversation.title.as_deref(), Some("Plan the release"));
        assert_eq!(conversation.messages.len(), 2);
        assert_eq!(conversation.messages[1].text, "Not yet.");
        std::fs::remove_dir_all(&dir).ok();
    }
}

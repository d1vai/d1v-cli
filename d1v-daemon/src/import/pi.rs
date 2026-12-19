//! Pi and Oh My Pi sessions: `<root>/<encoded folder>/<time>_<id>.jsonl`, one JSON
//! record per line (`session`, `session_info`, `message`, …). Oh My Pi keeps the same
//! files under `~/.omp/agent/sessions`.

use std::{
    fs::File,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
};

use serde_json::Value;

use super::{Collector, Conversation, Found, Item, Message, Role, parse_time, text_of};

pub fn root_pi(home: &Path) -> PathBuf {
    home.join(".pi").join("agent").join("sessions")
}

pub fn root_omp(home: &Path) -> PathBuf {
    home.join(".omp").join("agent").join("sessions")
}

/// Every session file under `root`, by the id in its name.
pub fn find(root: &Path) -> Vec<Found> {
    let mut found = Vec::new();
    let Ok(folders) = std::fs::read_dir(root) else {
        return found;
    };
    for folder in folders.flatten() {
        let Ok(files) = std::fs::read_dir(folder.path()) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            let id = stem.rsplit('_').next().unwrap_or(stem);
            found.push(Found {
                source_id: id.to_string(),
                path,
                updated: None,
            });
        }
    }
    found
}

pub fn read(path: &Path, limit: usize, after: Option<i64>) -> std::io::Result<Conversation> {
    let mut collector = Collector::new(limit, after);
    for line in BufReader::new(File::open(path)?).split(b'\n') {
        let line = line?;
        for item in parse(&line) {
            collector.forward(item);
        }
    }
    Ok(collector.finish_forward())
}

fn parse(line: &[u8]) -> Vec<Item> {
    let Ok(value) = serde_json::from_slice::<Value>(line) else {
        return Vec::new();
    };
    match value["type"].as_str() {
        Some("session") => value["cwd"]
            .as_str()
            .map(|cwd| {
                vec![Item::Place {
                    cwd: cwd.to_string(),
                    branch: None,
                }]
            })
            .unwrap_or_default(),
        Some("session_info") => value["name"]
            .as_str()
            .filter(|name| !name.trim().is_empty())
            .map(|name| {
                vec![Item::Title {
                    text: name.trim().to_string(),
                    strong: true,
                }]
            })
            .unwrap_or_default(),
        Some("message") => {
            let message = &value["message"];
            let role = match message["role"].as_str() {
                Some("user") => Role::User,
                Some("assistant") => Role::Assistant,
                _ => return Vec::new(),
            };
            let text = text_of(&message["content"]);
            if text.trim().is_empty() {
                return Vec::new();
            }
            let at = value["timestamp"]
                .as_str()
                .and_then(parse_time)
                .or_else(|| message["timestamp"].as_i64())
                .unwrap_or(0);
            vec![Item::Message(Message { role, text, at })]
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_typed_text_and_the_replies_only() {
        let lines = [
            r#"{"type":"session","version":"3","id":"abc","timestamp":"2026-06-27T17:42:40.463Z","cwd":"/work/app"}"#,
            r#"{"type":"model_change","provider":"groq"}"#,
            r#"{"type":"message","timestamp":"2026-06-27T17:45:50.657Z","message":{"role":"user","content":[{"type":"text","text":"where are the sprites?"}]}}"#,
            r#"{"type":"message","timestamp":"2026-06-27T17:45:51.281Z","message":{"role":"assistant","content":[{"type":"thinking","thinking":"hm"},{"type":"toolCall","name":"ls"}]}}"#,
            r#"{"type":"message","timestamp":"2026-06-27T17:45:52.000Z","message":{"role":"toolResult","content":[{"type":"text","text":"a b"}]}}"#,
            r#"{"type":"message","timestamp":"2026-06-27T17:45:53.000Z","message":{"role":"assistant","content":[{"type":"text","text":"In assets/."}]}}"#,
        ];
        let dir = std::env::temp_dir().join(format!("d1v-pi-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("2026-06-27T17-42-40-463Z_abc.jsonl");
        std::fs::write(&path, lines.join("\n")).unwrap();
        let conversation = read(&path, 20, None).unwrap();
        assert_eq!(conversation.cwd.as_deref(), Some("/work/app"));
        let texts: Vec<_> = conversation
            .messages
            .iter()
            .map(|message| (message.role, message.text.as_str()))
            .collect();
        assert_eq!(
            texts,
            vec![
                (Role::User, "where are the sprites?"),
                (Role::Assistant, "In assets/.")
            ]
        );
        assert_eq!(find(&dir.parent().unwrap().join("none")).len(), 0);
        std::fs::remove_dir_all(&dir).ok();
    }
}

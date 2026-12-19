//! Agents that keep their conversations in an SQLite database with `session`, `message`
//! and `part` tables: OpenCode (`~/.local/share/opencode/opencode.db`) and ZCode
//! (`~/.zcode/cli/db/db.sqlite`). A message row holds `{"role", "time"}`, its parts hold
//! the text (`{"type":"text","text"}`), reasoning and tool calls.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags, params};

use super::{Collector, Conversation, Found, Item, Message, Role};

pub fn open_code_db(home: &Path) -> PathBuf {
    let shared = home
        .join(".local")
        .join("share")
        .join("opencode")
        .join("opencode.db");
    if shared.is_file() {
        return shared;
    }
    home.join("Library")
        .join("Application Support")
        .join("opencode")
        .join("opencode.db")
}

pub fn zcode_db(home: &Path) -> PathBuf {
    home.join(".zcode").join("cli").join("db").join("db.sqlite")
}

fn open(db: &Path) -> Option<Connection> {
    if !db.is_file() {
        return None;
    }
    let conn = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    conn.busy_timeout(std::time::Duration::from_millis(500))
        .ok()?;
    Some(conn)
}

/// The conversations of the database: top-level sessions that were not archived.
pub fn find(db: &Path) -> Vec<Found> {
    let Some(conn) = open(db) else {
        return Vec::new();
    };
    let Ok(mut statement) = conn.prepare(
        "SELECT id, time_updated FROM session WHERE parent_id IS NULL AND time_archived IS NULL",
    ) else {
        return Vec::new();
    };
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    });
    let Ok(rows) = rows else {
        return Vec::new();
    };
    rows.flatten()
        .map(|(id, updated)| Found {
            source_id: id,
            path: db.to_path_buf(),
            updated: Some(updated),
        })
        .collect()
}

/// A title the agent made up before the first message is not a name.
fn is_placeholder(title: &str) -> bool {
    let lower = title.trim().to_lowercase();
    lower.is_empty()
        || lower.starts_with("new session")
        || lower.starts_with("child session")
        || lower.starts_with("untitled")
}

pub fn read(
    db: &Path,
    id: &str,
    limit: usize,
    after: Option<i64>,
) -> std::io::Result<Conversation> {
    let conn = open(db).ok_or_else(|| std::io::Error::other("the database cannot be opened"))?;
    let other = |error: rusqlite::Error| std::io::Error::other(error.to_string());
    let (title, directory): (String, String) = conn
        .query_row(
            "SELECT title, directory FROM session WHERE id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(other)?;
    let mut collector = Collector::new(limit, after);
    if !is_placeholder(&title) {
        collector.forward(Item::Title {
            text: title.trim().to_string(),
            strong: true,
        });
    }
    collector.forward(Item::Place {
        cwd: directory,
        branch: None,
    });
    if limit > 0 {
        // The newest messages that carry text (a reply is one message per step; most steps
        // only call tools), then their text, oldest first.
        let mut statement = conn
            .prepare(
                "SELECT m.id, m.time_created, json_extract(m.data, '$.role')
                 FROM message m
                 WHERE m.session_id = ?1 AND m.time_created > ?2
                   AND json_extract(m.data, '$.role') IN ('user', 'assistant')
                   AND EXISTS (SELECT 1 FROM part p WHERE p.message_id = m.id
                               AND json_extract(p.data, '$.type') = 'text')
                 ORDER BY m.time_created DESC, m.id DESC LIMIT ?3",
            )
            .map_err(other)?;
        let mut rows: Vec<(String, i64, String)> = statement
            .query_map(
                params![id, after.unwrap_or(0), (limit as i64 + 2) * 3],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .map_err(other)?
            .flatten()
            .collect();
        rows.reverse();
        let mut parts = conn
            .prepare(
                "SELECT json_extract(data, '$.text') FROM part
                 WHERE message_id = ?1 AND json_extract(data, '$.type') = 'text'
                   AND COALESCE(json_extract(data, '$.synthetic'), 0) = 0
                   AND COALESCE(json_extract(data, '$.ignored'), 0) = 0
                 ORDER BY id",
            )
            .map_err(other)?;
        for (message_id, at, role) in rows {
            let texts: Vec<String> = parts
                .query_map(params![message_id], |row| row.get::<_, Option<String>>(0))
                .map_err(other)?
                .flatten()
                .flatten()
                .collect();
            let text = texts.join("\n\n");
            if text.trim().is_empty() {
                continue;
            }
            let role = if role == "user" {
                Role::User
            } else {
                Role::Assistant
            };
            collector.forward(Item::Message(Message { role, text, at }));
        }
    }
    Ok(collector.finish_forward())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn database() -> (PathBuf, Connection) {
        let dir = std::env::temp_dir().join(format!("d1v-sqlite-import-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("db.sqlite");
        std::fs::remove_file(&path).ok();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE session (id text primary key, parent_id text, directory text, title text,
                                   time_updated integer, time_archived integer);
             CREATE TABLE message (id text primary key, session_id text, time_created integer, data text);
             CREATE TABLE part (id text primary key, message_id text, data text);
             INSERT INTO session VALUES ('s1', NULL, '/work/app', 'Fix the build', 50, NULL);
             INSERT INTO session VALUES ('s2', 's1', '/work/app', 'Child session', 51, NULL);
             INSERT INTO session VALUES ('s3', NULL, '/work/app', 'New session - 2026', 52, NULL);
             INSERT INTO session VALUES ('s4', NULL, '/work/app', 'Old', 40, 41);
             INSERT INTO message VALUES ('m1', 's1', 10, '{\"role\":\"user\"}');
             INSERT INTO message VALUES ('m2', 's1', 11, '{\"role\":\"assistant\"}');
             INSERT INTO message VALUES ('m3', 's1', 12, '{\"role\":\"assistant\"}');
             INSERT INTO part VALUES ('p1', 'm1', '{\"type\":\"text\",\"text\":\"why does it fail?\"}');
             INSERT INTO part VALUES ('p2', 'm2', '{\"type\":\"reasoning\",\"text\":\"hmm\"}');
             INSERT INTO part VALUES ('p3', 'm2', '{\"type\":\"tool\",\"tool\":\"bash\"}');
             INSERT INTO part VALUES ('p4', 'm3', '{\"type\":\"text\",\"text\":\"A missing import.\"}');
             INSERT INTO part VALUES ('p5', 'm3', '{\"type\":\"text\",\"text\":\"injected\",\"synthetic\":true}');",
        )
        .unwrap();
        (path, conn)
    }

    #[test]
    fn lists_top_level_sessions_and_reads_their_text() {
        let (path, _conn) = database();
        let mut ids: Vec<_> = find(&path)
            .into_iter()
            .map(|found| found.source_id)
            .collect();
        ids.sort();
        assert_eq!(ids, vec!["s1", "s3"]);
        let conversation = read(&path, "s1", 20, None).unwrap();
        assert_eq!(conversation.title.as_deref(), Some("Fix the build"));
        assert_eq!(conversation.cwd.as_deref(), Some("/work/app"));
        let texts: Vec<_> = conversation
            .messages
            .iter()
            .map(|message| (message.role, message.text.as_str(), message.at))
            .collect();
        assert_eq!(
            texts,
            vec![
                (Role::User, "why does it fail?", 10),
                (Role::Assistant, "A missing import.", 12)
            ]
        );
        // Only what is newer than the cursor, and a session still named by default has no title.
        let newer = read(&path, "s1", 20, Some(11)).unwrap();
        assert_eq!(newer.messages.len(), 1);
        assert_eq!(read(&path, "s3", 0, None).unwrap().title, None);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }
}

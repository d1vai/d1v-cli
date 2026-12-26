//! Importing conversations from other coding agents on this computer
//! (`sessions.import_scan`, `sessions.import`).
//!
//! Only what the user and the assistant wrote is imported, the last [`LIMIT`] messages
//! of a conversation: tool calls, their results, reasoning and injected context are
//! left out. Each user message and the assistant's reply become one finished turn, so
//! the session's history is built like any other and the conversation can continue.
//!
//! An import remembers how far it went (the time of the last message, in the source's
//! clock). Importing the same conversation again appends only what was written since,
//! to the same session.
//!
//! - Claude Code: `~/.claude/projects/<folder>/<session>.jsonl`; read from the end.
//! - Codex: `~/.codex/sessions/**/rollout-*.jsonl` read from the end, and older
//!   `rollout-*.jsonl.zst` decompressed from the start; titles from
//!   `~/.codex/session_index.jsonl`.
//! - OpenCode and ZCode: SQLite databases (`sqlite_tools`).
//! - Pi and Oh My Pi: `~/.pi/agent/sessions`, `~/.omp/agent/sessions` (`pi`).
//! - Gemini CLI: `~/.gemini/tmp/<project>/chats` (`gemini`).
//! - Copilot CLI: `~/.copilot/session-state` (`copilot`).

pub mod claude_code;
pub mod codex;
mod copilot;
mod gemini;
mod lines;
mod pi;
mod sqlite_tools;

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use d1v_core::{ImportRecord, new_id};
use d1v_proto::{
    EventBody, ImportCandidate, ImportSource, MessageSource, Millis, TurnOutcome, Usage,
};

/// Messages imported from one conversation, counting a reply split over several steps
/// once.
pub const LIMIT: usize = 20;

/// Longest text of one imported message, in characters.
const MAX_TEXT_CHARS: usize = 20_000;

/// Longest title taken from a first message, in characters.
const TITLE_CHARS: usize = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub role: Role,
    pub text: String,
    /// Source time, ms since the epoch; 0 when it had none.
    pub at: Millis,
}

/// What a line of a source file holds, as far as an import cares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    Message(Message),
    /// A title the source gave the conversation; `strong` for one the user chose.
    Title {
        text: String,
        strong: bool,
    },
    /// The folder (and branch) the conversation worked in.
    Place {
        cwd: String,
        branch: Option<String>,
    },
    /// The file is not a conversation of its own (a subagent's), so it is not listed.
    Hidden,
}

/// A conversation as read from its file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Conversation {
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub branch: Option<String>,
    /// Oldest first; at most the limit asked for, all after the cursor.
    pub messages: Vec<Message>,
    pub hidden: bool,
}

impl Conversation {
    /// The source's title, else the first user message read.
    pub fn title_or_first_message(&self) -> Option<String> {
        self.title.clone().or_else(|| {
            self.messages
                .iter()
                .find(|message| message.role == Role::User)
                .map(|message| title_from(&message.text))
        })
    }
}

/// Collects items into a conversation, newest-first or oldest-first.
#[derive(Debug, Default)]
pub(crate) struct Collector {
    conversation: Conversation,
    title_is_strong: bool,
    limit: usize,
    after: Option<Millis>,
    /// Newest first while reading backwards; oldest first while reading forwards.
    messages: std::collections::VecDeque<Message>,
}

impl Collector {
    pub(crate) fn new(limit: usize, after: Option<Millis>) -> Self {
        Self {
            limit,
            after,
            ..Self::default()
        }
    }

    fn take_meta(&mut self, item: &Item, latest_wins: bool) {
        match item {
            Item::Title { text, strong } => {
                let replace = match &self.conversation.title {
                    None => true,
                    Some(_) if *strong && !self.title_is_strong => true,
                    Some(_) => latest_wins && *strong == self.title_is_strong,
                };
                if replace {
                    self.conversation.title = Some(text.clone());
                    self.title_is_strong = *strong;
                }
            }
            Item::Place { cwd, branch } => {
                if self.conversation.cwd.is_none() || latest_wins {
                    self.conversation.cwd = Some(cwd.clone());
                    if branch.is_some() || latest_wins {
                        self.conversation.branch = branch.clone();
                    }
                }
            }
            Item::Hidden => self.conversation.hidden = true,
            Item::Message(_) => {}
        }
    }

    /// An item read going backwards from the end. Returns false once enough messages
    /// were read: the caller stops reading messages (titles may still be wanted).
    pub(crate) fn backward(&mut self, item: Item) -> bool {
        let Item::Message(message) = item else {
            self.take_meta(&item, false);
            return true;
        };
        if self.full() {
            return false;
        }
        if self.after.is_some_and(|after| message.at <= after) {
            // Everything before is already imported.
            self.limit = self.messages.len();
            return false;
        }
        match self.messages.back_mut() {
            Some(later) if later.role == message.role && message.role == Role::Assistant => {
                later.text = format!("{}\n\n{}", message.text, later.text);
                later.at = later.at.max(message.at);
            }
            _ => self.messages.push_back(message),
        }
        true
    }

    /// An item read going forwards from the start.
    pub(crate) fn forward(&mut self, item: Item) {
        let Item::Message(message) = item else {
            self.take_meta(&item, true);
            return;
        };
        if self.after.is_some_and(|after| message.at <= after) {
            return;
        }
        match self.messages.back_mut() {
            Some(earlier) if earlier.role == message.role && message.role == Role::Assistant => {
                earlier.text = format!("{}\n\n{}", earlier.text, message.text);
                earlier.at = earlier.at.max(message.at);
            }
            _ => self.messages.push_back(message),
        }
        // One more than the limit: the oldest kept may be the end of a longer reply.
        while self.messages.len() > self.limit + 1 {
            self.messages.pop_front();
        }
    }

    /// True once more than `limit` messages were read backwards (the extra one makes
    /// sure the oldest kept reply is complete).
    pub(crate) fn full(&self) -> bool {
        self.messages.len() > self.limit
    }

    pub(crate) fn has_title(&self) -> bool {
        self.title_is_strong
    }

    pub(crate) fn finish_backward(mut self) -> Conversation {
        let mut messages: Vec<Message> = self.messages.drain(..).collect();
        messages.truncate(self.limit);
        messages.reverse();
        self.conversation.messages = messages;
        self.conversation
    }

    pub(crate) fn finish_forward(mut self) -> Conversation {
        let mut messages: Vec<Message> = self.messages.drain(..).collect();
        if messages.len() > self.limit {
            messages.drain(..messages.len() - self.limit);
        }
        self.conversation.messages = messages;
        self.conversation
    }
}

/// The events of an import: a note, then one finished turn per exchange. Returns them
/// with the source time of the last message they include and the number of messages.
/// Assistant text before the first user message, and a user message still waiting for
/// its reply, are left for later.
pub fn events(messages: &[Message], note: String) -> (Vec<(Vec<String>, EventBody)>, Millis, u32) {
    let main = vec!["main".to_string()];
    let mut pairs: Vec<(String, String, Millis)> = Vec::new();
    let mut question: Option<String> = None;
    for message in messages {
        match (message.role, question.as_mut()) {
            (Role::User, Some(asked)) => {
                asked.push_str("\n\n");
                asked.push_str(&message.text);
            }
            (Role::User, None) => question = Some(message.text.clone()),
            (Role::Assistant, Some(_)) => {
                let asked = question.take().unwrap_or_default();
                pairs.push((asked, message.text.clone(), message.at));
            }
            (Role::Assistant, None) => {
                // A reply whose question was imported before (or not at all): its text
                // continues an earlier turn, so it joins the last pair read now.
                if let Some(last) = pairs.last_mut() {
                    last.1.push_str("\n\n");
                    last.1.push_str(&message.text);
                    last.2 = message.at;
                }
            }
        }
    }
    let mut out = Vec::with_capacity(pairs.len() * 4 + 1);
    if pairs.is_empty() {
        return (out, 0, 0);
    }
    out.push((
        main.clone(),
        EventBody::Message {
            source: MessageSource::System,
            text: note,
            attachments: Vec::new(),
            mentions: Vec::new(),
        },
    ));
    let mut cursor = 0;
    for (asked, answer, at) in &pairs {
        let turn_id = new_id("turn");
        out.push((
            main.clone(),
            EventBody::Message {
                source: MessageSource::User,
                text: clip(asked),
                attachments: Vec::new(),
                mentions: Vec::new(),
            },
        ));
        out.push((
            main.clone(),
            EventBody::TurnStarted {
                turn_id: turn_id.clone(),
                plan: false,
            },
        ));
        out.push((
            main.clone(),
            EventBody::AssistantText {
                turn_id: turn_id.clone(),
                text: clip(answer),
            },
        ));
        out.push((
            main.clone(),
            EventBody::TurnFinished {
                turn_id,
                outcome: TurnOutcome::Completed,
                wrap_up: None,
                usage: Usage::default(),
            },
        ));
        cursor = *at;
    }
    (out, cursor, pairs.len() as u32 * 2)
}

/// Exchanges [`events`] would write for these messages, counted as messages.
pub fn importable(messages: &[Message]) -> u32 {
    events(messages, String::new()).2
}

fn clip(text: &str) -> String {
    match text.char_indices().nth(MAX_TEXT_CHARS) {
        Some((end, _)) => format!("{}\n\n[… cut short on import]", &text[..end]),
        None => text.to_string(),
    }
}

/// A title from the first line of a message.
pub fn title_from(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    match line.char_indices().nth(TITLE_CHARS) {
        Some((end, _)) => format!("{}…", line[..end].trim_end()),
        None => line.to_string(),
    }
}

/// Removes `<tag>…</tag>` blocks.
pub(crate) fn strip_blocks(text: &str, tag: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(&open) {
        out.push_str(&rest[..start]);
        match rest[start..].find(&close) {
            Some(end) => rest = &rest[start + end + close.len()..],
            None => {
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// Milliseconds since the epoch of an RFC 3339 time (`2026-12-18T07:20:13.516Z`).
pub fn parse_time(text: &str) -> Option<Millis> {
    let bytes = text.as_bytes();
    if bytes.len() < 19 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[13] != b':' {
        return None;
    }
    let number = |range: std::ops::Range<usize>| -> Option<i64> { text.get(range)?.parse().ok() };
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let (hour, minute, second) = (number(11..13)?, number(14..16)?, number(17..19)?);
    let mut index = 19;
    let mut millis = 0i64;
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        let start = index;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        let digits = &text[start..index];
        let padded: String = digits.chars().chain("000".chars()).take(3).collect();
        millis = padded.parse().ok()?;
    }
    let offset_minutes = match bytes.get(index) {
        Some(b'Z') | Some(b'z') | None => 0,
        Some(sign @ (b'+' | b'-')) => {
            let hours = number(index + 1..index + 3)?;
            let minutes = number(index + 4..index + 6).unwrap_or(0);
            let total = hours * 60 + minutes;
            if *sign == b'+' { total } else { -total }
        }
        _ => return None,
    };
    let days = days_from_civil(year, month, day);
    let seconds = days * 86_400 + hour * 3600 + minute * 60 + second - offset_minutes * 60;
    Some(seconds * 1000 + millis)
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Modification time of a file, ms since the epoch; 0 when unknown.
pub fn mtime(path: &Path) -> Millis {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |since| since.as_millis() as Millis)
}

/// A conversation file found on disk.
#[derive(Debug, Clone)]
pub struct Found {
    pub source_id: String,
    /// The file, or the database holding several conversations.
    pub path: PathBuf,
    /// When the conversation last changed, when the source says (else the file's time).
    pub updated: Option<Millis>,
}

impl Found {
    pub fn updated_at(&self) -> Millis {
        self.updated.unwrap_or_else(|| mtime(&self.path))
    }
}

/// The text of a message `content`: a string, or the text parts of an array.
pub(crate) fn text_of(content: &serde_json::Value) -> String {
    match content {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Array(parts) => parts
            .iter()
            .filter_map(|part| match part {
                serde_json::Value::String(text) => Some(text.as_str()),
                serde_json::Value::Object(_) => match part["type"].as_str() {
                    None | Some("text") => part["text"].as_str(),
                    _ => None,
                },
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    }
}

/// Conversation files of `source` by id.
pub fn find(source: ImportSource, home: &Path) -> Vec<Found> {
    match source {
        ImportSource::ClaudeCode => claude_code::find(home),
        ImportSource::Codex => codex::find(home),
        ImportSource::OpenCode => sqlite_tools::find(&sqlite_tools::open_code_db(home)),
        ImportSource::ZCode => sqlite_tools::find(&sqlite_tools::zcode_db(home)),
        ImportSource::Pi => pi::find(&pi::root_pi(home)),
        ImportSource::OhMyPi => pi::find(&pi::root_omp(home)),
        ImportSource::GeminiCli => gemini::find(home),
        ImportSource::CopilotCli => copilot::find(home),
    }
}

/// Reads a conversation: the last `limit` messages after `after`.
pub fn read(
    source: ImportSource,
    found: &Found,
    limit: usize,
    after: Option<Millis>,
    name: Option<&str>,
) -> std::io::Result<Conversation> {
    let path = found.path.as_path();
    match source {
        ImportSource::ClaudeCode => claude_code::read(path, limit, after),
        ImportSource::Codex => codex::read(path, limit, after, name),
        ImportSource::OpenCode | ImportSource::ZCode => {
            sqlite_tools::read(path, &found.source_id, limit, after)
        }
        ImportSource::Pi | ImportSource::OhMyPi => pi::read(path, limit, after),
        ImportSource::GeminiCli => gemini::read(path, limit, after),
        ImportSource::CopilotCli => copilot::read(path, limit, after),
    }
}

/// Thread names the source keeps apart from its files.
pub fn names(source: ImportSource, home: &Path) -> HashMap<String, String> {
    match source {
        ImportSource::Codex => codex::names(home),
        _ => HashMap::new(),
    }
}

/// Every conversation of `source`, most recently updated first. `records` are earlier
/// imports by source id: for those whose file changed since, `new_messages` counts
/// what an import would add.
pub fn scan(
    source: ImportSource,
    home: &Path,
    records: &HashMap<String, ImportRecord>,
) -> Vec<ImportCandidate> {
    let found = find(source, home);
    let names = names(source, home);
    let workers = std::thread::available_parallelism()
        .map_or(4, |count| count.get())
        .clamp(1, 8);
    let chunk = found.len().div_ceil(workers).max(1);
    let mut candidates: Vec<ImportCandidate> = std::thread::scope(|scope| {
        let handles: Vec<_> = found
            .chunks(chunk)
            .map(|part| {
                let names = &names;
                scope.spawn(move || {
                    part.iter()
                        .filter_map(|file| {
                            candidate(source, file, names, records.get(&file.source_id))
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().unwrap_or_default())
            .collect()
    });
    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.updated_at));
    candidates
}

fn candidate(
    source: ImportSource,
    file: &Found,
    names: &HashMap<String, String>,
    record: Option<&ImportRecord>,
) -> Option<ImportCandidate> {
    let updated_at = file.updated_at();
    let name = names.get(&file.source_id).map(String::as_str);
    let summary = match source {
        ImportSource::ClaudeCode => claude_code::read(&file.path, 0, None).ok()?,
        ImportSource::Codex => {
            let mut head = codex::head(&file.path, 1).ok()?;
            if head.messages.is_empty() && name.is_none() {
                return None;
            }
            head.title = name.map(str::to_string).or(head.title_or_first_message());
            head
        }
        // The other sources hold small conversations: the first messages give the title
        // when the source names none.
        _ => {
            let mut head = read(source, file, 1, None, None).ok()?;
            if head.messages.is_empty() && head.title.is_none() {
                return None;
            }
            head.title = head.title.take().or(head.title_or_first_message());
            head
        }
    };
    if summary.hidden {
        return None;
    }
    let cwd = summary.cwd.clone()?;
    let title = summary
        .title
        .clone()
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| {
            format!(
                "{} {}",
                source.label(),
                &file.source_id[..8.min(file.source_id.len())]
            )
        });
    let new_messages = record.map(|record| {
        if updated_at <= record.source_mtime {
            return 0;
        }
        read(source, file, LIMIT, Some(record.cursor), name)
            .map_or(0, |conversation| importable(&conversation.messages))
    });
    Some(ImportCandidate {
        source_id: file.source_id.clone(),
        title,
        cwd,
        updated_at,
        session_id: record.map(|record| record.session_id.clone()),
        new_messages,
    })
}

/// The note that starts what an import writes.
pub fn note(source: ImportSource, title: &str, messages: u32, update: bool) -> String {
    let what = if update {
        format!(
            "The {messages} messages below were written in {} after this conversation was last imported",
            source.label()
        )
    } else {
        format!(
            "The conversation below was imported from {}: its last {messages} messages, from \"{}\"",
            source.label(),
            title.replace('"', "'")
        )
    };
    format!(
        "{what}. Only what the user and the assistant wrote was imported; the tool calls, their results and the assistant's reasoning were not, so check the files before relying on details. Continue from here."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(role: Role, text: &str, at: Millis) -> Message {
        Message {
            role,
            text: text.into(),
            at,
        }
    }

    #[test]
    fn events_make_one_finished_turn_per_exchange() {
        let messages = vec![
            message(Role::Assistant, "tail of an earlier reply", 1),
            message(Role::User, "a", 2),
            message(Role::User, "b", 3),
            message(Role::Assistant, "c", 4),
            message(Role::User, "d", 5),
            message(Role::Assistant, "e", 6),
            message(Role::User, "waiting", 7),
        ];
        let (events, cursor, count) = events(&messages, "note".into());
        assert_eq!(cursor, 6);
        assert_eq!(count, 4);
        let kinds: Vec<String> = events
            .iter()
            .map(|(_, body)| match body {
                EventBody::Message { source, text, .. } => format!("{source:?}:{text}"),
                EventBody::TurnStarted { .. } => "start".into(),
                EventBody::AssistantText { text, .. } => format!("text:{text}"),
                EventBody::TurnFinished { outcome, .. } => format!("end:{outcome:?}"),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            kinds,
            vec![
                "System:note",
                "User:a\n\nb",
                "start",
                "text:c",
                "end:Completed",
                "User:d",
                "start",
                "text:e",
                "end:Completed",
            ]
        );
        // The history the model sees keeps both exchanges.
        let log: Vec<d1v_proto::Event> = events
            .into_iter()
            .enumerate()
            .map(|(index, (path, body))| d1v_proto::Event {
                session_id: "s".into(),
                seq: index as u64 + 1,
                at: 0,
                agent_path: path,
                body,
            })
            .collect();
        assert_eq!(d1v_agent::fork::seed(&log).len(), log.len());
    }

    #[test]
    fn times_parse_with_fractions_and_offsets() {
        assert_eq!(parse_time("1970-01-01T00:00:01Z"), Some(1000));
        assert_eq!(
            parse_time("2026-12-18T07:20:13.516Z"),
            Some(1_797_578_413_516)
        );
        assert_eq!(
            parse_time("2026-12-18T07:20:13.5166+00:00"),
            Some(1_797_578_413_516)
        );
        assert_eq!(
            parse_time("2026-12-18T16:20:13.516+09:00"),
            Some(1_797_578_413_516)
        );
        assert_eq!(parse_time("yesterday"), None);
    }

    /// `D1V_IMPORT_HOME=$HOME cargo test -p d1v-daemon --lib real_home -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn real_home() {
        let Some(home) = std::env::var_os("D1V_IMPORT_HOME") else {
            return;
        };
        let home = PathBuf::from(home);
        for source in ImportSource::ALL {
            let started = std::time::Instant::now();
            let candidates = scan(source, &home, &HashMap::new());
            println!(
                "{}: {} conversations listed in {:?}",
                source.label(),
                candidates.len(),
                started.elapsed()
            );
            for candidate in candidates.iter().take(3) {
                println!(
                    "  {} | {} | {}",
                    candidate.title, candidate.cwd, candidate.updated_at
                );
            }
            let files = find(source, &home);
            let mut largest: Vec<&Found> = files.iter().collect();
            largest.sort_by_key(|file| {
                std::cmp::Reverse(std::fs::metadata(&file.path).map_or(0, |m| m.len()))
            });
            let names = names(source, &home);
            for file in largest.iter().take(2) {
                let started = std::time::Instant::now();
                let conversation = read(
                    source,
                    file,
                    LIMIT,
                    None,
                    names.get(&file.source_id).map(String::as_str),
                )
                .unwrap();
                println!(
                    "  read {} ({} MB): {} messages, {} importable, {:?}; title {:?}",
                    file.path.display(),
                    std::fs::metadata(&file.path).unwrap().len() / 1_000_000,
                    conversation.messages.len(),
                    importable(&conversation.messages),
                    started.elapsed(),
                    conversation.title
                );
            }
        }
    }
}

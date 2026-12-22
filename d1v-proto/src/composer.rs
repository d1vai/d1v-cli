//! Composer features: attachments and mentions on a message, `files.search`, custom
//! slash commands, forks, side questions, linked subtasks and manual compaction. See
//! `docs/local-daemon/composer-protocol.md`. Every field here is additive.

use serde::{Deserialize, Serialize};

use crate::{SessionId, SessionState};

/// What an attachment is, which decides how the model receives it.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentKind {
    /// Copied into the daemon's home and sent as a native image part.
    Image,
    /// Copied into the daemon's home and sent as a native document part.
    Pdf,
    /// Neither copied nor inlined: the model gets its path and size and reads it itself.
    File,
}

/// A file attached to a message. In `sessions.send` it names the file on this Mac; in a
/// `message` event `path` is where the daemon stored it (images and PDFs) or the
/// original path (`file`), and `size` is set.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Attachment {
    pub path: String,
    /// Display name; the file name of `path` when absent.
    #[serde(default)]
    pub name: String,
    /// MIME type. Required for nothing: the daemon checks image and PDF bytes itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    pub kind: AttachmentKind,
    /// Bytes, filled in by the daemon. Absent for a directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

/// Something the user mentioned with `@` in the message text. The text itself is not
/// changed; the daemon adds a `<mentions>` block for the model. The resolved fields are
/// filled in by the daemon at send time and come back in the `message` event.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Mention {
    File {
        /// As sent: relative to the session's folder, or absolute.
        path: String,
        /// Absolute path, set by the daemon.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resolved_path: Option<String>,
        /// Whether it existed when the message was sent, set by the daemon.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exists: Option<bool>,
    },
    Session {
        session_id: SessionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// Its state when the message was sent, set by the daemon; absent when no such
        /// session exists.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<SessionState>,
    },
}

/// `files.search`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FilesSearchParams {
    pub cwd: String,
    #[serde(default)]
    pub query: String,
    /// Default 50, at most 200.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FileItemKind {
    File,
    Dir,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileItem {
    /// Relative to `cwd`, `/`-separated; a directory ends with `/`.
    pub path: String,
    pub kind: FileItemKind,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FilesSearchResult {
    pub items: Vec<FileItem>,
    /// More entries matched than were returned.
    pub truncated: bool,
}

/// `commands.list`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CommandsListParams {
    pub cwd: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CommandSource {
    Project,
    User,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CommandInfo {
    /// `review`, or `folder:name` for a file in a subfolder.
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argument_hint: Option<String>,
    pub source: CommandSource,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CommandsListResult {
    pub commands: Vec<CommandInfo>,
}

/// `commands.expand`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CommandsExpandParams {
    pub cwd: String,
    pub name: String,
    #[serde(default)]
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CommandsExpandResult {
    pub text: String,
}

/// `sessions.fork`. Result: the new session's `SessionInfo`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionsForkParams {
    pub session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Fork from this point: only the source's events up to this sequence number are
    /// copied ("Fork from here" on an earlier answer). Without it, the whole history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub through_seq: Option<u64>,
}

/// `sessions.rewind`. Result: the appended `rewound` [`crate::Event`]; with a `restore`
/// that includes files, a [`crate::SessionsRewindResult`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionsRewindParams {
    pub session_id: SessionId,
    /// The conversation goes back to the state right after this event; to undo a user
    /// message and everything after it, the message's `seq - 1`.
    pub through_seq: u64,
    /// What goes back. Absent: the conversation only, as before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore: Option<crate::RewindScope>,
}

/// `sessions.side`. Result: the side session's `SessionInfo`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionsSideParams {
    pub session_id: SessionId,
    pub text: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn attachments_and_mentions_on_the_wire() {
        let sent: Attachment = serde_json::from_value(
            json!({"path": "/tmp/a.png", "name": "a.png", "mime": "image/png", "kind": "image"}),
        )
        .unwrap();
        assert_eq!(sent.kind, AttachmentKind::Image);
        assert_eq!(sent.size, None);
        let bare: Attachment =
            serde_json::from_value(json!({"path": "/tmp/d.csv", "kind": "file"})).unwrap();
        assert_eq!(bare.name, "");
        assert_eq!(bare.mime, None);

        let mention: Mention =
            serde_json::from_value(json!({"kind": "file", "path": "src/a.rs"})).unwrap();
        assert_eq!(
            serde_json::to_value(&mention).unwrap(),
            json!({"kind": "file", "path": "src/a.rs"})
        );
        let session = Mention::Session {
            session_id: "ses_1".into(),
            title: Some("Helper".into()),
            state: Some(SessionState::Idle),
        };
        assert_eq!(
            serde_json::to_value(&session).unwrap(),
            json!({"kind": "session", "session_id": "ses_1", "title": "Helper", "state": "idle"})
        );
    }

    #[test]
    fn rewind_params_on_the_wire() {
        let params: SessionsRewindParams =
            serde_json::from_value(json!({"session_id": "ses_1", "through_seq": 7})).unwrap();
        assert_eq!(params.through_seq, 7);
        assert_eq!(params.restore, None);
        assert_eq!(
            serde_json::to_value(&params).unwrap(),
            json!({"session_id": "ses_1", "through_seq": 7})
        );
        assert!(
            serde_json::from_value::<SessionsRewindParams>(json!({"session_id": "ses_1"})).is_err()
        );
    }
}

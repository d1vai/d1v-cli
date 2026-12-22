//! Restoring files with a rewind: `sessions.rewind {restore}` and
//! `sessions.rewind_preview`.

use serde::{Deserialize, Serialize};

use crate::{Event, SessionId};

/// What `sessions.rewind` takes back.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RewindScope {
    #[default]
    Conversation,
    /// The files only; the conversation stays.
    Files,
    Both,
}

impl RewindScope {
    pub fn conversation(self) -> bool {
        matches!(self, Self::Conversation | Self::Both)
    }

    pub fn files(self) -> bool {
        matches!(self, Self::Files | Self::Both)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FileRestoreAction {
    /// The file exists and gets its earlier content back.
    Restore,
    /// The session created the file after the point: it goes to the Trash.
    Delete,
    /// The session deleted the file after the point: it is written again.
    Recreate,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileRestore {
    pub path: String,
    pub action: FileRestoreAction,
}

/// Why a file the session changed after the point is left as it is.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FileSkipReason {
    /// Its content is not what the session last wrote: something else changed it since.
    ChangedSince,
    /// Something else changed it between two of the session's changes, and going back
    /// would lose that.
    ChangedBetween,
    /// One turn changed it both before and after the point, and the journal keeps only
    /// the state at the turn's start and end.
    SplitTurn,
    /// The recorded earlier content is gone or damaged.
    ContentMissing,
    /// Outside the session's working directory.
    OutsideRoot,
    /// The path now is, or leads through, a symbolic link.
    Symlink,
    /// The path is now a folder or a special file.
    NotAFile,
    /// Another session holds the write lease on it.
    InUse,
    /// Reading or writing it failed; see `message`.
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileSkip {
    pub path: String,
    pub reason: FileSkipReason,
    /// The system's error text, for `failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// What restoring files does (preview) or did (result). Files already in their earlier
/// state are in neither list. The counts cover what ran after the point and can have
/// changed files without the journal knowing: those changes are never taken back.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileRestoreReport {
    pub files: Vec<FileRestore>,
    pub skipped: Vec<FileSkip>,
    /// Foreground shell commands.
    pub shell_commands: u32,
    /// Background commands started after the point, or started before it and still
    /// running then.
    pub background_tasks: u32,
    /// Calls of tools that are not built in (the app's, MCP servers').
    pub other_tools: u32,
}

impl FileRestoreReport {
    /// Something ran whose changes to files, if any, are not recorded.
    pub fn has_unrecorded(&self) -> bool {
        self.shell_commands > 0 || self.background_tasks > 0 || self.other_tools > 0
    }
}

/// `sessions.rewind_preview`. Refused in the same cases as `sessions.rewind`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionsRewindPreviewParams {
    pub session_id: SessionId,
    pub through_seq: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionsRewindPreviewResult {
    pub through_seq: u64,
    /// Whether the conversation has anything to rewind after the point.
    pub conversation: bool,
    pub files: FileRestoreReport,
}

/// Result of `sessions.rewind` with a `restore` that includes files.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionsRewindResult {
    /// The `rewound` event for `both`, the `files_restored` event for `files`.
    #[serde(flatten)]
    pub event: Event,
    pub files: FileRestoreReport,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EventBody, SessionsRewindParams};
    use serde_json::json;

    #[test]
    fn scopes_and_reports_on_the_wire() {
        for (text, scope) in [
            ("conversation", RewindScope::Conversation),
            ("files", RewindScope::Files),
            ("both", RewindScope::Both),
        ] {
            let params: SessionsRewindParams = serde_json::from_value(
                json!({"session_id": "s", "through_seq": 1, "restore": text}),
            )
            .unwrap();
            assert_eq!(params.restore, Some(scope));
        }
        let report = FileRestoreReport {
            files: vec![FileRestore {
                path: "/p/a".into(),
                action: FileRestoreAction::Recreate,
            }],
            skipped: vec![FileSkip {
                path: "/p/b".into(),
                reason: FileSkipReason::ChangedSince,
                message: None,
            }],
            shell_commands: 2,
            ..FileRestoreReport::default()
        };
        let wire = json!({
            "files": [{"path": "/p/a", "action": "recreate"}],
            "skipped": [{"path": "/p/b", "reason": "changed_since"}],
            "shell_commands": 2, "background_tasks": 0, "other_tools": 0,
        });
        assert_eq!(serde_json::to_value(&report).unwrap(), wire);
        let result = SessionsRewindResult {
            event: Event {
                session_id: "s".into(),
                seq: 9,
                at: 1,
                agent_path: vec!["main".into()],
                body: EventBody::FilesRestored {
                    restore_id: "restore_1".into(),
                    through_seq: 3,
                    conversation: false,
                    report: report.clone(),
                },
            },
            files: report,
        };
        let value = serde_json::to_value(&result).unwrap();
        assert_eq!(value["type"], "files_restored");
        assert_eq!(value["report"], wire);
        assert_eq!(value["files"], wire);
        let back: SessionsRewindResult = serde_json::from_value(value).unwrap();
        assert_eq!(back, result);
    }
}

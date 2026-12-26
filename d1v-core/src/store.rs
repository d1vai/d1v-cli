//! Durable state. Calls are synchronous and short; implementations serialize access
//! themselves, so every trait here is `Send + Sync` and takes `&self`.

use d1v_proto::{
    Attachment, Delivery, Effort, Engine, Event, EventBody, FileRestoreReport, Grant, Mention,
    MessageSource, Millis, PermissionPreset, SessionId, SessionInfo, SessionState, TaskId,
    TaskInfo, TaskKind, TaskState, TitleSource, TurnId,
};

use serde::{Deserialize, Serialize};

use crate::{CoreError, Result};

pub trait Store:
    SessionStore + EventLog + Inbox + TaskStore + GrantStore + Journal + Leases + Send + Sync
{
}

impl<T> Store for T where
    T: SessionStore + EventLog + Inbox + TaskStore + GrantStore + Journal + Leases + Send + Sync
{
}

#[derive(Debug, Clone, Default)]
pub struct NewSession {
    /// A pre-assigned id (from [`crate::new_id`] with prefix `ses`), for callers that
    /// must prepare something named after the session first. `None` assigns one.
    pub id: Option<SessionId>,
    pub title: String,
    pub title_source: TitleSource,
    pub emoji: Option<String>,
    pub cwd: String,
    pub project_root: Option<String>,
    pub branch: Option<String>,
    pub parent_id: Option<SessionId>,
    pub preset: PermissionPreset,
    pub engine: Engine,
    pub provider: Option<String>,
    pub model: String,
    pub effort: Option<Effort>,
    /// `cwd` is a git worktree the daemon created for this session.
    pub worktree: bool,
    /// Commit the worktree's branch started from; kept in the store only.
    pub worktree_base: Option<String>,
    pub forked_from: Option<SessionId>,
    pub side_of: Option<SessionId>,
    pub report_to: Option<SessionId>,
    pub seeded_through: Option<u64>,
    /// See [`SessionInfo::bare`].
    pub bare: bool,
}

#[derive(Debug, Clone, Default)]
pub struct SessionPatch {
    pub title: Option<String>,
    pub title_source: Option<TitleSource>,
    pub emoji: Option<String>,
    /// Marks `emoji` as chosen by the user, so an automatic patch keeps it.
    pub emoji_by_user: bool,
    /// A patch the daemon made on its own (a generated title). Applied atomically with
    /// these rules: when the stored `title_source` is `User`, its title, title source
    /// and emoji are dropped; when the stored emoji was set by the user, its emoji is
    /// dropped. Other fields apply as usual.
    pub automatic: bool,
    /// `Some(None)` clears the value.
    pub project_root: Option<Option<String>>,
    /// `Some(None)` clears the value.
    pub branch: Option<Option<String>>,
    pub cwd: Option<String>,
    pub state: Option<SessionState>,
    pub preset: Option<PermissionPreset>,
    /// `Some(None)` switches back to the project's PAI key.
    pub provider: Option<Option<String>>,
    pub model: Option<String>,
    /// `Some(None)` goes back to the provider default.
    pub effort: Option<Option<Effort>>,
    pub plan: Option<bool>,
}

pub trait SessionStore {
    /// Assigns the id, the colour and the timestamps.
    fn create_session(&self, new: NewSession) -> Result<SessionInfo>;
    fn session(&self, id: &str) -> Result<SessionInfo>;
    fn sessions(&self, include_archived: bool) -> Result<Vec<SessionInfo>>;
    fn update_session(&self, id: &str, patch: SessionPatch) -> Result<SessionInfo>;
    /// Sessions directly started by `id`.
    fn child_sessions(&self, id: &str) -> Result<Vec<SessionInfo>>;
    /// The commit a session's worktree branch started from, when the daemon created one.
    fn worktree_base(&self, _id: &str) -> Result<Option<String>> {
        Ok(None)
    }
    /// Conversations imported from `source` (`sessions.import`).
    fn imports(&self, _source: &str) -> Result<Vec<ImportRecord>> {
        Ok(Vec::new())
    }
    /// Inserts or replaces the record of (`source`, `source_id`).
    fn save_import(&self, _record: &ImportRecord) -> Result<()> {
        Err(crate::CoreError::Other(
            "imports are not stored here".into(),
        ))
    }
}

/// A conversation of another agent imported into a session, and how far.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportRecord {
    pub source: String,
    pub source_id: String,
    pub session_id: SessionId,
    /// Time of the last message imported, in the source's clock: a later import takes
    /// only messages after it.
    pub cursor: Millis,
    /// Modification time of the source file when last imported.
    pub source_mtime: Millis,
    pub imported_at: Millis,
}

pub trait EventLog {
    /// Appends with the next sequence number of the session, atomically.
    fn append_event(
        &self,
        session_id: &str,
        agent_path: &[String],
        body: EventBody,
    ) -> Result<Event>;
    /// Events with `seq > after_seq`, oldest first. `limit` 0 means no limit.
    fn events(&self, session_id: &str, after_seq: u64, limit: u32) -> Result<Vec<Event>>;
    /// Up to `limit` events with `seq < before_seq`, the latest of them, oldest first.
    /// `before_seq` 0 means from the end of the log.
    fn events_before(&self, session_id: &str, before_seq: u64, limit: u32) -> Result<Vec<Event>> {
        let all = self.events(session_id, 0, 0)?;
        let end = all
            .iter()
            .position(|event| before_seq != 0 && event.seq >= before_seq)
            .unwrap_or(all.len());
        let start = end.saturating_sub(limit as usize);
        Ok(all[start..end].to_vec())
    }
    /// Appends several events with consecutive sequence numbers. Implementations that
    /// can should do it in one transaction.
    fn append_event_batch(
        &self,
        session_id: &str,
        items: Vec<(Vec<String>, EventBody)>,
    ) -> Result<Vec<Event>> {
        items
            .into_iter()
            .map(|(path, body)| self.append_event(session_id, &path, body))
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct InboxItem {
    pub route: Option<(Option<String>, String)>,
    pub id: String,
    pub session_id: SessionId,
    pub source: MessageSource,
    pub text: String,
    pub delivery: Delivery,
    pub created_at: Millis,
    pub attachments: Vec<Attachment>,
    pub mentions: Vec<Mention>,
}

/// What a message carries besides its text.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MessageExtras {
    pub target: Option<d1v_proto::DefaultModel>,
    pub attachments: Vec<Attachment>,
    pub mentions: Vec<Mention>,
}

impl MessageExtras {
    pub fn is_empty(&self) -> bool {
        self.target.is_none() && self.attachments.is_empty() && self.mentions.is_empty()
    }
}

pub trait Inbox {
    fn push_inbox(
        &self,
        session_id: &str,
        source: MessageSource,
        text: &str,
        delivery: Delivery,
    ) -> Result<InboxItem> {
        self.push_inbox_with(session_id, source, text, delivery, MessageExtras::default())
    }
    /// [`Inbox::push_inbox`] with attachments and mentions.
    fn push_inbox_with(
        &self,
        session_id: &str,
        source: MessageSource,
        text: &str,
        delivery: Delivery,
        extras: MessageExtras,
    ) -> Result<InboxItem>;
    /// Removes and returns pending items, oldest first. With `steer_only`, queued
    /// items stay for the next turn.
    fn take_inbox(&self, session_id: &str, steer_only: bool) -> Result<Vec<InboxItem>>;
    fn take_steer_for(
        &self,
        session_id: &str,
        _route: &(Option<String>, String),
    ) -> Result<Vec<InboxItem>> {
        self.take_inbox(session_id, true)
    }
    /// Sessions that have pending items.
    fn sessions_with_inbox(&self) -> Result<Vec<SessionId>>;
    /// The session's pending items, oldest first, without taking them.
    fn pending_inbox(&self, _session_id: &str) -> Result<Vec<InboxItem>> {
        Ok(Vec::new())
    }
    /// Removes one pending item and returns it. `NotFound` when it is not (or no longer)
    /// pending: a turn took it first.
    fn cancel_inbox(&self, _session_id: &str, id: &str) -> Result<InboxItem> {
        Err(crate::CoreError::NotFound(format!("pending message {id}")))
    }
    /// Sets a pending item's delivery to `Steer`, so a running turn takes it before its
    /// next step. `NotFound` as in [`Inbox::cancel_inbox`].
    fn promote_inbox(&self, _session_id: &str, id: &str) -> Result<InboxItem> {
        Err(crate::CoreError::NotFound(format!("pending message {id}")))
    }
}

impl From<InboxItem> for d1v_proto::InboxEntry {
    fn from(item: InboxItem) -> Self {
        Self {
            id: item.id,
            text: item.text,
            delivery: item.delivery,
            source: item.source,
            created_at: item.created_at,
            attachments: item.attachments,
            mentions: item.mentions,
        }
    }
}

/// A task as stored: what clients see plus what the supervisor needs to find the
/// process again after a daemon restart.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskRecord {
    pub info: TaskInfo,
    pub pgid: Option<i32>,
    /// Start time of `pid` as the OS reports it; a reused pid has a different one.
    pub start_token: Option<String>,
    pub output_path: Option<String>,
    pub env: Vec<(String, String)>,
}

#[derive(Debug, Clone, Default)]
pub struct TaskFilter {
    pub session_id: Option<SessionId>,
    pub turn_id: Option<TurnId>,
    pub kind: Option<TaskKind>,
    pub state: Option<TaskState>,
    pub include_finished: bool,
}

pub trait TaskStore {
    fn put_task(&self, record: &TaskRecord) -> Result<()>;
    fn task(&self, id: &str) -> Result<TaskRecord>;
    fn tasks(&self, filter: &TaskFilter) -> Result<Vec<TaskRecord>>;
    /// Deletes finished tasks that ended before `before`. Returns their ids.
    fn prune_tasks(&self, before: Millis) -> Result<Vec<TaskId>>;
}

pub trait GrantStore {
    fn add_grant(&self, grant: &Grant) -> Result<()>;
    fn grants(&self) -> Result<Vec<Grant>>;
    fn revoke_grant(&self, id: &str) -> Result<()>;
}

/// In place of the hash of a content that was not seen. It is no hash, so no blob has it.
pub const UNKNOWN_CONTENT: &str = "unknown";

/// One file as it was before a turn first changed it.
#[derive(Debug, Clone, PartialEq)]
pub struct JournalEntry {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub path: String,
    /// `None` when the file did not exist. [`UNKNOWN_CONTENT`] when nobody knows.
    pub before_hash: Option<String>,
    /// Hash of what the tool wrote; `None` when the tool deleted the file.
    pub after_hash: Option<String>,
    pub at: Millis,
    /// Unix permission bits before the change, when they are known.
    pub before_mode: Option<u32>,
    /// Something other than this turn's recorded changes changed the file between two of
    /// them, so going back to `before_hash` would lose that.
    pub foreign: bool,
}

/// One file of a [`RestoreIntent`]. `None` hashes mean "no file".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RestoreItem {
    pub path: String,
    /// What the file must hold for the restore to touch it.
    pub from_hash: Option<String>,
    pub from_mode: Option<u32>,
    pub to_hash: Option<String>,
    /// Permission bits for a file that has to be created again.
    pub to_mode: Option<u32>,
}

/// A restore of files that is about to happen, stored before the first file is touched
/// and removed once its events are in the log, so a daemon that dies in between can
/// finish it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RestoreIntent {
    /// Also the turn id of the restore's journal entries.
    pub id: String,
    pub session_id: SessionId,
    pub through_seq: u64,
    /// The conversation is rewound to `through_seq` as well.
    pub conversation: bool,
    /// The log's last sequence number when the restore began.
    pub log_end: u64,
    pub items: Vec<RestoreItem>,
    /// What planning already decided: the skipped files and the counts.
    pub report: FileRestoreReport,
}

pub trait Journal {
    /// Records the first change of `path` in a turn. Later changes of the same path in
    /// the same turn only update `after_hash`.
    fn record_change(
        &self,
        session_id: &str,
        turn_id: &str,
        path: &str,
        before: Option<&[u8]>,
        after: Option<&[u8]>,
    ) -> Result<()>;
    fn journal(&self, session_id: &str, turn_id: Option<&str>) -> Result<Vec<JournalEntry>>;
    fn blob(&self, hash: &str) -> Result<Vec<u8>>;
    /// Stores bytes by content hash and returns the hash.
    fn put_blob(&self, bytes: &[u8]) -> Result<String>;
    /// [`Journal::record_change`] with the file's permission bits before the change.
    fn record_change_with_mode(
        &self,
        session_id: &str,
        turn_id: &str,
        path: &str,
        before: Option<&[u8]>,
        after: Option<&[u8]>,
        _before_mode: Option<u32>,
    ) -> Result<()> {
        self.record_change(session_id, turn_id, path, before, after)
    }
    /// [`Journal::record_change`] when it is not known what the file held before: a
    /// restore leaves the file alone.
    fn record_unknown(
        &self,
        _session_id: &str,
        _turn_id: &str,
        _path: &str,
        _after: Option<&[u8]>,
    ) -> Result<()> {
        Err(no_restores())
    }
    /// Journals one file of a restore under the restore's id, before the file is
    /// touched. The blobs exist already. Called again for the same file it replaces
    /// what the file holds afterwards, for a file that could not be restored.
    fn record_restore(
        &self,
        _session_id: &str,
        _restore_id: &str,
        _item: &RestoreItem,
        _after_hash: Option<&str>,
    ) -> Result<()> {
        Err(no_restores())
    }
    fn begin_restore(&self, _intent: &RestoreIntent) -> Result<()> {
        Err(no_restores())
    }
    fn end_restore(&self, _restore_id: &str) -> Result<()> {
        Err(no_restores())
    }
    /// Restores begun and not ended, oldest first.
    fn open_restores(&self) -> Result<Vec<RestoreIntent>> {
        Ok(Vec::new())
    }
}

fn no_restores() -> CoreError {
    CoreError::Unavailable("this store cannot restore files".into())
}

pub trait Leases {
    /// Takes or renews the write lease on `path`. Fails with the holder's session id
    /// when another live session has it.
    fn acquire_lease(&self, path: &str, session_id: &str) -> std::result::Result<(), SessionId>;
    fn release_leases(&self, session_id: &str) -> Result<()>;
}

//! Taking files back to an earlier point of a session, from its file journal
//! (`sessions.rewind` with `restore`). User-initiated only: nothing here is a tool.
//!
//! The journal has one row per turn and path: the content before the turn first changed
//! the file and after it last did. The state at a point is the `before` of the first row
//! after it. Restores journal what they do like a turn does, so rows keep describing one
//! unbroken history of each file, whatever was rewound in the conversation meanwhile.
//!
//! A file is only touched when nothing would be lost silently: it must hold exactly what
//! the session last wrote, every change since the point must follow on from the one
//! before, and the path must still lead to a regular file inside the working directory.
//! Everything else is skipped with a reason.
//!
//! [`plan`] only reads. [`apply`] does one file: check again, journal, then write.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
};

use d1v_core::{JournalEntry, RestoreItem, Result, Store};
use d1v_proto::{
    Event, EventBody, FileRestore, FileRestoreAction, FileRestoreReport, FileSkip, FileSkipReason,
    SessionInfo, TaskInfo, TaskKind, ToolStatus,
};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{fsx, permissions::within};

/// How the journal spells a path: see [`check_location`].
pub use fsx::{display, mode_of, resolve};

/// Tools that cannot change files without a trace: they only look, or journal what they
/// change, or act on sessions and tasks. Anything else that is not the shell counts as
/// "other": an unknown name is reported rather than passed over.
const ACCOUNTED: &[&str] = &[
    "read",
    "write",
    "edit",
    "apply_patch",
    "glob",
    "grep",
    "task_output",
    "task_stop",
    "todo",
    "question",
    "subagent",
    "more_tools",
    "wrap_up",
    "sessions_list",
    "session_send",
    "session_read",
];

/// What a restore would do.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub items: Vec<RestoreItem>,
    /// `files` lists the items' actions.
    pub report: FileRestoreReport,
}

/// A call of an edit tool and the paths it changed, `None` when its result does not say.
type Edit<'a> = (&'a Call<'a>, Option<Vec<&'a str>>);

/// One call of the log, from its `ToolCall` to its result.
struct Call<'a> {
    turn: &'a str,
    name: &'a str,
    arguments: &'a Value,
    start: u64,
    /// `u64::MAX` while there is no result.
    end: u64,
    started: bool,
    status: Option<ToolStatus>,
    output: &'a str,
    detail: Option<&'a Value>,
}

impl Call<'_> {
    /// The files a call of a whole-turn agent changed, as its journal has them.
    fn watched(&self) -> Option<Vec<&str>> {
        let paths = self.detail?.get("changed")?.as_array()?;
        paths.iter().map(Value::as_str).collect()
    }

    /// A finished edit that nobody journaled, by the path it names: one of a whole-turn agent
    /// from before the daemon watched them. D1V's own tools name whole paths.
    fn unjournaled(&self) -> Option<&str> {
        let edits = matches!(self.name, "edit" | "write") && self.status == Some(ToolStatus::Ok);
        let path = self.detail?.get("path")?.as_str()?;
        (edits && self.watched().is_none() && !Path::new(path).is_absolute()).then_some(path)
    }

    /// The files the call changed: `Some(paths)`, `None` when that is not known.
    fn changed(&self) -> Option<Vec<&str>> {
        match (self.name, self.status) {
            (_, Some(ToolStatus::Denied)) => Some(Vec::new()),
            // A whole-turn agent's: the daemon watched what it did, also when it failed.
            _ if self.watched().is_some() => self.watched(),
            ("edit" | "write", Some(ToolStatus::Error)) => Some(Vec::new()),
            // A patch that failed half way names what it had done in its text only.
            ("apply_patch", Some(ToolStatus::Error)) => {
                (!self.output.contains("Completed before failure")).then(Vec::new)
            }
            (_, Some(ToolStatus::Ok)) => {
                let detail = self.detail?;
                match detail.get("paths").and_then(Value::as_array) {
                    Some(paths) => paths.iter().map(Value::as_str).collect(),
                    None => Some(vec![detail.get("path")?.as_str()?]),
                }
            }
            _ => None,
        }
    }
}

fn calls(events: &[Event]) -> Vec<Call<'_>> {
    let mut marked: HashSet<&str> = HashSet::new();
    let mut out: Vec<Call<'_>> = Vec::new();
    // Some providers reuse call ids; the latest call with the id is the one meant.
    let mut open: HashMap<(&str, &str), usize> = HashMap::new();
    for event in events {
        match &event.body {
            EventBody::ToolCall {
                turn_id,
                call_id,
                name,
                arguments,
            } => {
                open.insert((turn_id, call_id), out.len());
                out.push(Call {
                    turn: turn_id,
                    name,
                    arguments,
                    start: event.seq,
                    end: u64::MAX,
                    started: false,
                    status: None,
                    output: "",
                    detail: None,
                });
            }
            EventBody::ToolStarted { turn_id, call_id } => {
                marked.insert(turn_id);
                if let Some(&index) = open.get(&(turn_id.as_str(), call_id.as_str())) {
                    out[index].started = true;
                }
            }
            EventBody::ToolResult {
                turn_id,
                call_id,
                status,
                output,
                detail,
            } => {
                if let Some(index) = open.remove(&(turn_id.as_str(), call_id.as_str())) {
                    let call = &mut out[index];
                    call.end = event.seq;
                    call.status = Some(*status);
                    call.output = output;
                    call.detail = detail.as_ref();
                }
            }
            _ => {}
        }
    }
    // Turns logged before the marker existed have none: their calls count as started.
    for call in &mut out {
        call.started |= !marked.contains(call.turn);
    }
    out
}

/// Where a journal row lies relative to the point.
#[derive(Clone, Copy, PartialEq)]
enum Side {
    Before,
    After,
    /// Changes on both sides, or not known.
    Split,
}

/// Works out what taking files back to right after event `through_seq` would do.
/// `events` is the session's whole log and `tasks` all its tasks. Changes nothing.
pub fn plan(
    store: &dyn Store,
    session: &SessionInfo,
    events: &[Event],
    tasks: &[TaskInfo],
    through_seq: u64,
) -> Result<Plan> {
    let calls = calls(events);
    let restores: HashMap<&str, u64> = events
        .iter()
        .filter_map(|event| match &event.body {
            EventBody::FilesRestored { restore_id, .. } => Some((restore_id.as_str(), event.seq)),
            _ => None,
        })
        .collect();
    let mut editing: HashMap<&str, Vec<Edit<'_>>> = HashMap::new();
    for call in &calls {
        if matches!(call.name, "edit" | "write" | "apply_patch") || call.watched().is_some() {
            editing
                .entry(call.turn)
                .or_default()
                .push((call, call.changed()));
        }
    }
    let side = |row: &JournalEntry| -> Side {
        if let Some(&seq) = restores.get(row.turn_id.as_str()) {
            return if seq <= through_seq {
                Side::Before
            } else {
                Side::After
            };
        }
        let (mut before, mut after) = (false, false);
        for (call, changed) in editing.get(row.turn_id.as_str()).into_iter().flatten() {
            if changed
                .as_ref()
                .is_some_and(|paths| !paths.contains(&row.path.as_str()))
            {
                continue;
            }
            before |= call.start <= through_seq;
            after |= call.end > through_seq;
        }
        match (before, after) {
            (true, false) => Side::Before,
            (false, true) => Side::After,
            _ => Side::Split,
        }
    };

    let rows = store.journal(&session.id, None)?;
    let mut by_path: BTreeMap<&str, Vec<(&JournalEntry, Side)>> = BTreeMap::new();
    for row in &rows {
        let side = side(row);
        if side != Side::Before {
            by_path.entry(&row.path).or_default().push((row, side));
        }
    }

    let root = root_of(session);
    let mut out = Plan {
        items: Vec::new(),
        report: FileRestoreReport::default(),
    };
    for (path, rows) in by_path {
        match plan_file(store, &root, path, &rows) {
            Ok(None) => {}
            Ok(Some(item)) => {
                out.report.files.push(FileRestore {
                    path: path.to_string(),
                    action: action(&item),
                });
                out.items.push(item);
            }
            Err(skip) => out.report.skipped.push(skip.of(path)),
        }
    }
    let lost: BTreeSet<String> = calls
        .iter()
        .filter(|call| call.end > through_seq)
        .filter_map(Call::unjournaled)
        .map(|path| fsx::display(&fsx::resolve(Path::new(path), &root)))
        .filter(|path| rows.iter().all(|row| row.path != *path))
        .collect();
    for path in lost {
        let skip = Skip::from(FileSkipReason::ContentMissing).of(&path);
        out.report.skipped.push(skip);
    }
    count_unrecorded(&mut out.report, events, &calls, tasks, through_seq);
    Ok(out)
}

fn plan_file(
    store: &dyn Store,
    root: &Path,
    path: &str,
    rows: &[(&JournalEntry, Side)],
) -> std::result::Result<Option<RestoreItem>, Skip> {
    check_location(Path::new(path), root)?;
    if rows.iter().any(|(_, side)| *side == Side::Split) {
        return Err(FileSkipReason::SplitTurn.into());
    }
    let (Some((first, _)), Some((last, _))) = (rows.first(), rows.last()) else {
        return Ok(None);
    };
    let now = read(Path::new(path))?;
    if now.hash == first.before_hash {
        return Ok(None);
    }
    if now.hash != last.after_hash {
        return Err(FileSkipReason::ChangedSince.into());
    }
    if rows.iter().any(|(row, _)| row.foreign)
        || rows
            .windows(2)
            .any(|pair| pair[0].0.after_hash != pair[1].0.before_hash)
    {
        return Err(FileSkipReason::ChangedBetween.into());
    }
    if let Some(hash) = &first.before_hash {
        content(store, hash)?;
    }
    Ok(Some(RestoreItem {
        path: path.to_string(),
        from_hash: now.hash,
        from_mode: now.mode,
        to_hash: first.before_hash.clone(),
        to_mode: first.before_mode,
    }))
}

fn count_unrecorded(
    report: &mut FileRestoreReport,
    events: &[Event],
    calls: &[Call<'_>],
    tasks: &[TaskInfo],
    through_seq: u64,
) {
    let mut counted: HashSet<&str> = HashSet::new();
    for call in calls {
        if call.end <= through_seq
            || !call.started
            || call.status == Some(ToolStatus::Denied)
            || ACCOUNTED.contains(&call.name)
            || call.name != "shell" && call.watched().is_some()
        {
            continue;
        }
        if call.name != "shell" {
            report.other_tools += 1;
            continue;
        }
        let flag = |value: Option<&Value>, name: &str| match value.and_then(|v| v.get(name)) {
            Some(Value::Bool(value)) => *value,
            Some(Value::String(text)) => text == "true",
            _ => false,
        };
        if let Some(id) = call.detail.and_then(|d| d.get("task_id")?.as_str()) {
            counted.insert(id);
        }
        if flag(call.detail, "background")
            || flag(call.detail, "moved_to_background")
            || flag(Some(call.arguments), "run_in_background")
            || flag(Some(call.arguments), "background")
        {
            report.background_tasks += 1;
        } else {
            report.shell_commands += 1;
        }
    }
    // Started before the point, still going after it.
    let point = events
        .iter()
        .rev()
        .find(|event| event.seq <= through_seq)
        .map_or(0, |event| event.at);
    report.background_tasks += tasks
        .iter()
        .filter(|task| !matches!(task.kind, TaskKind::Subagent | TaskKind::Session))
        .filter(|task| !counted.contains(task.id.as_str()))
        .filter(|task| task.created_at < point && task.ended_at.is_none_or(|end| end > point))
        .count() as u32;
}

/// What became of one item.
#[derive(Debug, Clone, PartialEq)]
pub enum Applied {
    Done(FileRestore),
    /// The file already is in its earlier state.
    Nothing,
    Skipped(FileSkip),
}

/// Takes one file back: checks it again, journals the change under `restore_id`, then
/// writes it atomically (or moves it to `trash`). `resume` finishes a restore the daemon
/// died in: a file already in its earlier state counts as done.
pub fn apply(
    store: &dyn Store,
    session: &SessionInfo,
    restore_id: &str,
    item: &RestoreItem,
    trash: &Path,
    resume: bool,
) -> Applied {
    let done = || {
        Applied::Done(FileRestore {
            path: item.path.clone(),
            action: action(item),
        })
    };
    match apply_file(store, session, restore_id, item, trash) {
        Ok(true) => done(),
        Ok(false) if resume => done(),
        Ok(false) => Applied::Nothing,
        Err(skip) => {
            // The journal must not say the restore wrote what it did not. After a crash
            // the row may be from before it.
            if (resume || skip.journaled)
                && let Err(error) =
                    store.record_restore(&session.id, restore_id, item, item.from_hash.as_deref())
            {
                return Applied::Skipped(Skip::failed(error).of(&item.path));
            }
            Applied::Skipped(skip.of(&item.path))
        }
    }
}

/// `Ok(true)` when the file was changed, `Ok(false)` when it needed no change.
fn apply_file(
    store: &dyn Store,
    session: &SessionInfo,
    restore_id: &str,
    item: &RestoreItem,
    trash: &Path,
) -> std::result::Result<bool, Skip> {
    let path = Path::new(&item.path);
    let root = root_of(session);
    check_location(path, &root)?;
    let bytes = match &item.to_hash {
        Some(hash) => Some(content(store, hash)?),
        None => None,
    };
    let now = read(path)?;
    if now.hash == item.to_hash {
        return Ok(false);
    }
    if now.hash != item.from_hash {
        return Err(FileSkipReason::ChangedSince.into());
    }
    store
        .acquire_lease(&item.path, &session.id)
        .map_err(|_| Skip::from(FileSkipReason::InUse))?;
    // The content that goes away is kept, so the restore can be undone.
    if let Some(bytes) = &now.bytes {
        store.put_blob(bytes).map_err(Skip::failed)?;
    }
    store
        .record_restore(&session.id, restore_id, item, item.to_hash.as_deref())
        .map_err(Skip::failed)?;
    let journaled = |mut skip: Skip| {
        skip.journaled = true;
        skip
    };
    // Last look before the change; after this only a race of microseconds is left.
    check_location(path, &root).map_err(journaled)?;
    let again = read(path).map_err(journaled)?;
    if again.hash != item.from_hash {
        return Err(journaled(FileSkipReason::ChangedSince.into()));
    }
    let result = match bytes {
        Some(bytes) => {
            fsx::atomic_write_with_mode(path, &bytes, item.from_hash.is_none(), item.to_mode)
        }
        None => fsx::move_to_trash(path, trash).map(|_| ()),
    };
    match result {
        Ok(()) => Ok(true),
        // Reported as failed, but it is there (an error after the rename).
        Err(_) if read(path).is_ok_and(|now| now.hash == item.to_hash) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            Err(journaled(FileSkipReason::ChangedSince.into()))
        }
        Err(error) => Err(journaled(Skip::failed(error))),
    }
}

fn action(item: &RestoreItem) -> FileRestoreAction {
    match (&item.from_hash, &item.to_hash) {
        (_, None) => FileRestoreAction::Delete,
        (None, Some(_)) => FileRestoreAction::Recreate,
        (Some(_), Some(_)) => FileRestoreAction::Restore,
    }
}

struct Skip {
    reason: FileSkipReason,
    message: Option<String>,
    journaled: bool,
}

impl From<FileSkipReason> for Skip {
    fn from(reason: FileSkipReason) -> Self {
        Self {
            reason,
            message: None,
            journaled: false,
        }
    }
}

impl Skip {
    fn failed(error: impl std::fmt::Display) -> Self {
        Self {
            message: Some(error.to_string()),
            ..FileSkipReason::Failed.into()
        }
    }

    fn of(self, path: &str) -> FileSkip {
        FileSkip {
            path: path.to_string(),
            reason: self.reason,
            message: self.message,
        }
    }
}

/// The one folder a restore writes in: the session's working directory, as the
/// permission engine sees it.
fn root_of(session: &SessionInfo) -> PathBuf {
    fsx::resolve(Path::new(&session.cwd), Path::new("/"))
}

/// Journal paths were resolved when they were written, so one that resolves to
/// something else now goes through a link that was put there since.
fn check_location(path: &Path, root: &Path) -> std::result::Result<(), Skip> {
    #[cfg(windows)]
    if !fsx::windows::is_local(path) {
        return Err(FileSkipReason::OutsideRoot.into());
    }
    if !path.is_absolute() || !within(&fsx::normalize(path), root) {
        return Err(FileSkipReason::OutsideRoot.into());
    }
    let resolved = fsx::resolve(path, Path::new("/"));
    if !within(&resolved, path) || !within(path, &resolved) {
        return Err(FileSkipReason::Symlink.into());
    }
    Ok(())
}

/// A file as it is now; everything `None` when there is none.
struct State {
    hash: Option<String>,
    mode: Option<u32>,
    bytes: Option<Vec<u8>>,
}

fn read(path: &Path) -> std::result::Result<State, Skip> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(State {
                hash: None,
                mode: None,
                bytes: None,
            });
        }
        Err(error) => return Err(Skip::failed(error)),
    };
    if meta.file_type().is_symlink() {
        return Err(FileSkipReason::Symlink.into());
    }
    if !meta.is_file() {
        return Err(FileSkipReason::NotAFile.into());
    }
    let bytes = fs::read(path).map_err(Skip::failed)?;
    Ok(State {
        hash: Some(sha256_hex(&bytes)),
        mode: fsx::mode_of(&meta),
        bytes: Some(bytes),
    })
}

/// A recorded content, checked against its hash: a truncated blob must not be written
/// over a file.
fn content(store: &dyn Store, hash: &str) -> std::result::Result<Vec<u8>, Skip> {
    match store.blob(hash) {
        Ok(bytes) if sha256_hex(&bytes) == hash => Ok(bytes),
        _ => Err(FileSkipReason::ContentMissing.into()),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

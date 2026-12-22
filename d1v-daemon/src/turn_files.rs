//! The files a whole-turn agent changes in one turn, for D1V's journal, so that a rewind can
//! take them back (`d1v_tools::restore`).
//!
//! The agent writes them itself, so what a file held before is seen from outside: when a call
//! that edits is announced or asks for permission ([`TurnFiles::look`]), and at the start of
//! the turn ([`Start`]). Neither is enough alone: some calls are only reported once they are
//! done, and a look can come after the write has begun. So a content counts as the one before
//! only if the start agrees with it, or it had been there for a while, or what the agent says
//! it replaced leads from it to what is there now. Anything else is journaled as unknown, and a
//! rewind leaves that file alone.
//!
//! Only files the agent names in a call that edits are journaled. What its commands change is
//! not told apart from what the user does meanwhile; a rewind reports the commands.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant, SystemTime},
};

use d1v_core::Store;
use d1v_tools::restore::{display, mode_of, resolve};
use serde_json::Value;

/// Larger files are not journaled.
const MAX_FILE: u64 = 20 * 1024 * 1024;
/// What is kept of the files Git does not have, or of a folder without Git.
const MAX_KEPT_FILE: u64 = 1024 * 1024;
const MAX_KEPT: u64 = 32 * 1024 * 1024;
const MAX_KEPT_FILES: usize = 3_000;
const MAX_ENTRIES: usize = 10_000;
/// How long a file must have been as it is not to be one that is being written. File systems
/// tell the time of a change to two seconds at worst.
const SETTLED: Duration = Duration::from_millis(2_500);
/// Not looked into where there is no Git to say what is ignored.
const SKIPPED: [&str; 8] = [
    ".git",
    "node_modules",
    "target",
    ".venv",
    "venv",
    "__pycache__",
    ".cache",
    "Library",
];

/// A file at some moment; no bytes when there was none.
#[derive(Clone, Debug, Default, PartialEq)]
struct State {
    bytes: Option<Vec<u8>>,
    mode: Option<u32>,
}

/// What was seen when a call was announced.
#[derive(Clone, Debug)]
pub struct Look {
    state: State,
    settled: bool,
}

/// By path, what a call's files held before it. `None` for what is no regular file.
pub type Looks = HashMap<PathBuf, Option<Look>>;

fn look(path: &Path) -> Option<Look> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Some(Look {
                state: State::default(),
                settled: true,
            });
        }
        Err(_) => return None,
    };
    if !meta.is_file() || meta.len() > MAX_FILE {
        return None;
    }
    let bytes = Some(std::fs::read(path).ok()?);
    let age = meta
        .modified()
        .ok()
        .and_then(|at| SystemTime::now().duration_since(at).ok());
    Some(Look {
        state: State {
            bytes,
            mode: mode_of(&meta),
        },
        settled: age.is_some_and(|age| age >= SETTLED),
    })
}

/// The session's folder as the turn began. Of what Git has, only the list is taken; the rest is
/// copied up to a limit.
#[derive(Default)]
pub struct Start {
    root: PathBuf,
    /// `git ls-files -s -z`, searched when a file is asked for.
    index: Option<Vec<u8>>,
    /// By path in the folder with `/`: files that differ from the index or are not in it, or
    /// without Git all that were found. `None` when the content was not kept.
    kept: HashMap<String, Option<State>>,
    /// Without Git: the folders that were read to the end.
    listed: HashSet<String>,
}

fn git(root: &Path) -> tokio::process::Command {
    let mut command = tokio::process::Command::new("git");
    command
        // The repository's settings must not start programs.
        .args(["-c", "core.fsmonitor=false", "-c", "core.quotePath=false"])
        .arg("-C")
        .arg(root)
        // `status` must not write the index it has refreshed.
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    command
}

async fn output(root: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let output = git(root).args(args).output().await.ok()?;
    output.status.success().then_some(output.stdout)
}

impl Start {
    /// Reads only. Dropping the future stops it.
    pub async fn take(cwd: &Path) -> Self {
        let root = resolve(cwd, Path::new("/"));
        let git = d1v_agent::prompt::git_root(&root).is_some();
        let mut start = Self {
            root,
            ..Self::default()
        };
        let mut files = VecDeque::new();
        if git {
            let status = [
                "status",
                "--porcelain=v1",
                "-z",
                "-uall",
                "--no-renames",
                "--ignore-submodules=all",
                "--",
                ".",
            ];
            let (index, status, prefix) = tokio::join!(
                output(&start.root, &["ls-files", "-s", "-z"]),
                output(&start.root, &status),
                output(&start.root, &["rev-parse", "--show-prefix"]),
            );
            let (Some(index), Some(status), Some(prefix)) = (index, status, prefix) else {
                return start;
            };
            let prefix = String::from_utf8_lossy(&prefix)
                .trim_end_matches('\n')
                .to_owned();
            for entry in status.split(|byte| *byte == 0) {
                // `XY path`: the second letter is the working tree against the index.
                let Some((state, path)) = entry.split_at_checked(3) else {
                    continue;
                };
                let path = std::str::from_utf8(path).ok();
                if state[1] != b' '
                    && let Some(path) = path.and_then(|path| path.strip_prefix(&*prefix))
                {
                    files.push_back(path.to_owned());
                }
            }
            start.index = Some(index);
        }
        let reading = tokio::task::spawn_blocking(move || {
            if git {
                start.keep(files);
            } else {
                start.walk();
            }
            start
        });
        reading.await.unwrap_or_default()
    }

    fn keep(&mut self, files: impl IntoIterator<Item = String>) {
        let mut left = MAX_KEPT;
        for (count, name) in files.into_iter().enumerate() {
            let path = self.root.join(&name);
            let size = std::fs::symlink_metadata(&path).map_or(0, |meta| meta.len());
            let state = if count < MAX_KEPT_FILES && size <= MAX_KEPT_FILE.min(left) {
                look(&path).map(|look| look.state)
            } else {
                None
            };
            left -= state
                .as_ref()
                .and_then(|state| state.bytes.as_ref())
                .map_or(0, |bytes| (bytes.len() as u64).min(left));
            self.kept.insert(name, state);
        }
    }

    /// The nearest folders first, for a limited time and number of entries.
    fn walk(&mut self) {
        // Everything of the user's would be in it, and macOS asks before some of that is read.
        if d1v_core::home_dir().is_none_or(|home| resolve(&home, &home).starts_with(&self.root)) {
            return;
        }
        let began = Instant::now();
        let mut folders = VecDeque::from([String::new()]);
        let mut files = vec![];
        let mut seen = 0;
        while let Some(folder) = folders.pop_front() {
            let Ok(entries) = std::fs::read_dir(self.root.join(&folder)) else {
                continue;
            };
            for entry in entries {
                seen += 1;
                let Ok(entry) = entry else { return };
                if seen > MAX_ENTRIES || began.elapsed() > Duration::from_millis(500) {
                    self.keep(files);
                    return;
                }
                let name = entry.file_name();
                let shown = name.to_string_lossy();
                let path = match folder.as_str() {
                    "" => shown.clone().into_owned(),
                    folder => format!("{folder}/{shown}"),
                };
                let kind = entry.file_type();
                if kind.as_ref().is_ok_and(|kind| kind.is_file()) {
                    files.push(path);
                } else {
                    let enter = kind.is_ok_and(|kind| kind.is_dir())
                        && !SKIPPED.iter().any(|skipped| name == OsStr::new(skipped));
                    if enter {
                        folders.push_back(path.clone());
                    }
                    // There, but no file whose content is known.
                    self.kept.insert(path, None);
                }
            }
            self.listed.insert(folder);
        }
        self.keep(files);
    }

    /// What `path` held. `None` when that is not known. `crlf` is how lines end in it now:
    /// Git may keep them differently.
    async fn state(&self, path: &Path, crlf: bool) -> Option<State> {
        let name = path.strip_prefix(&self.root).ok()?.to_str()?;
        #[cfg(windows)]
        let name = name.replace('\\', "/");
        #[cfg(windows)]
        let name = name.as_str();
        if let Some(state) = self.kept.get(name) {
            return state.clone();
        }
        // A file by another spelling of the name, or in something not looked into.
        if self.kept.keys().any(|kept| {
            let folder = kept.trim_end_matches('/');
            kept.eq_ignore_ascii_case(name)
                || self.index.is_some()
                    && name
                        .strip_prefix(folder)
                        .is_some_and(|rest| rest.starts_with('/'))
        }) {
            return None;
        }
        let Some(index) = &self.index else {
            // Not there if the nearest folder that was there has been read without finding it.
            let mut rest = name;
            loop {
                let folder = rest.rsplit_once('/').map_or("", |(folder, _)| folder);
                if self.listed.contains(folder) {
                    return (!self.kept.contains_key(rest)).then(State::default);
                }
                if folder.is_empty() {
                    return None;
                }
                rest = folder;
            }
        };
        if let Some((mode, id)) = entry(index, name) {
            let size = output(&self.root, &["cat-file", "-s", &id]).await?;
            let size: u64 = String::from_utf8(size).ok()?.trim().parse().ok()?;
            if size > MAX_FILE || !mode.starts_with("100") {
                return None;
            }
            let mut bytes = output(&self.root, &["cat-file", "blob", &id]).await?;
            if crlf && !bytes.contains(&b'\r') {
                bytes = with_crlf(&bytes);
            }
            return Some(State {
                bytes: Some(bytes),
                mode: (mode == "100755").then_some(0o755),
            });
        }
        // Git may spell it in another way, and what it ignores was not listed.
        if !name.is_ascii() || memchr::memmem::find(&lower(index), &lower_entry(name)).is_some() {
            return None;
        }
        let ignored = git(&self.root)
            .args(["check-ignore", "-q", "--", name])
            .stdout(Stdio::null())
            .status()
            .await
            .ok()?;
        (ignored.code() == Some(1)).then(State::default)
    }
}

fn lower(bytes: &[u8]) -> Vec<u8> {
    bytes.to_ascii_lowercase()
}

fn lower_entry(name: &str) -> Vec<u8> {
    lower(format!("\t{name}\0").as_bytes())
}

/// Mode and object of a path in `<mode> <object> <stage>\t<path>\0`…
fn entry(index: &[u8], name: &str) -> Option<(String, String)> {
    let at = memchr::memmem::find(index, format!("\t{name}\0").as_bytes())?;
    let start = memchr::memrchr(0, &index[..at]).map_or(0, |end| end + 1);
    let mut words = std::str::from_utf8(&index[start..at]).ok()?.split(' ');
    Some((words.next()?.into(), words.next()?.into()))
}

fn with_crlf(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + bytes.len() / 20);
    for byte in bytes {
        if *byte == b'\n' {
            out.push(b'\r');
        }
        out.push(*byte);
    }
    out
}

/// A replacement the agent reports: the whole file or a part of it. No old text: a new file.
type Step<'a> = (Option<&'a str>, &'a str);

/// One call as the turn knows it.
pub struct Edit<'a> {
    pub data: &'a Value,
    pub failed: bool,
    /// Where the session's journal is.
    pub store: &'a dyn Store,
    pub session_id: &'a str,
    pub turn_id: &'a str,
}

#[derive(Default)]
pub struct TurnFiles {
    pub start: Start,
    cwd: PathBuf,
    /// What the turn's files hold since its last change of them.
    known: HashMap<PathBuf, State>,
}

#[derive(Debug, PartialEq)]
enum Before {
    Same,
    Is(State),
    Unknown,
}

impl TurnFiles {
    pub fn new(cwd: &str) -> Self {
        Self {
            cwd: resolve(Path::new(cwd), Path::new("/")),
            ..Self::default()
        }
    }

    /// The files a call names. Only meant for calls that change files.
    fn paths(&self, call: &Value) -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = vec![];
        let items = [&call["locations"], &call["content"]];
        let listed = items.iter().filter_map(|items| items.as_array()).flatten();
        let named = listed.filter_map(|item| item["path"].as_str()).chain(
            ["Path", "file_path", "filePath", "path"]
                .iter()
                .filter_map(|key| call["rawInput"][key].as_str()),
        );
        for path in named.filter(|path| !path.is_empty()) {
            let path = resolve(Path::new(path), &self.cwd);
            if !found.contains(&path) {
                found.push(path);
            }
        }
        found
    }

    /// Notes what the files of a call hold, before it changes them.
    pub fn look(&self, call: &Value, looks: &mut Looks) {
        for path in self.paths(call) {
            looks.entry(path).or_insert_with_key(|path| look(path));
        }
    }

    /// Journals what a call that has ended changed. Returns the files it changed and what they
    /// hold now, which is what later calls start from.
    pub async fn finish(&mut self, edit: &Edit<'_>, looks: &Looks) -> Vec<(PathBuf, Look)> {
        let mut paths = self.paths(edit.data);
        paths.extend(
            looks
                .keys()
                .filter(|path| !paths.contains(path))
                .cloned()
                .collect::<Vec<_>>(),
        );
        let mut changed = vec![];
        for path in paths {
            let before = looks.get(&path);
            let Some(now) = look(&path) else {
                // Too large or no regular file: a rewind says that it leaves it alone.
                if !edit.failed && !path.is_dir() {
                    let (store, shown) = (edit.store, display(&path));
                    let _ = store.record_unknown(edit.session_id, edit.turn_id, &shown, None);
                }
                continue;
            };
            let text = |state: &State| state.bytes.as_deref().unwrap_or_default().contains(&b'\r');
            let crlf = text(&now.state) || matches!(before, Some(Some(look)) if text(&look.state));
            let start = match self.known.get(&path) {
                Some(state) => Some(state.clone()),
                None => self.start.state(&path, crlf).await,
            };
            let steps = steps(edit.data, &path, &self.cwd);
            let seen = before.and_then(Option::as_ref);
            let written = whole(edit.data);
            let before = decide(
                seen,
                start.as_ref(),
                &now.state,
                &steps,
                written,
                edit.failed,
            );
            let shown = display(&path);
            let (store, session, turn) = (edit.store, edit.session_id, edit.turn_id);
            let after = now.state.bytes.as_deref();
            let journaled = match &before {
                // An edit of the same file reported before this one has covered it.
                Before::Same if self.known.contains_key(&path) && !edit.failed => Ok(()),
                Before::Same => continue,
                Before::Is(state) => store.record_change_with_mode(
                    session,
                    turn,
                    &shown,
                    state.bytes.as_deref(),
                    after,
                    state.mode,
                ),
                Before::Unknown => store.record_unknown(session, turn, &shown, after),
            };
            if let Err(error) = journaled {
                tracing::warn!(%error, "a change of the agent could not be journaled");
            }
            self.known.insert(path.clone(), now.state.clone());
            let settled = true;
            let state = now.state;
            changed.push((path, Look { state, settled }));
        }
        changed
    }

    /// Journals a call that was stopped: whatever it still does is then found out by the file
    /// not being as it is now.
    pub fn stopped(&self, edit: &Edit<'_>, looks: &Looks) {
        for (path, before) in looks {
            let (Some(before), Some(now)) = (before, look(path)) else {
                continue;
            };
            let shown = display(path);
            let (store, session, turn) = (edit.store, edit.session_id, edit.turn_id);
            let after = now.state.bytes.as_deref();
            let trusted = before.settled || self.known.get(path) == Some(&before.state);
            let journaled = if trusted {
                let state = &before.state;
                let bytes = state.bytes.as_deref();
                store.record_change_with_mode(session, turn, &shown, bytes, after, state.mode)
            } else {
                store.record_unknown(session, turn, &shown, after)
            };
            if let Err(error) = journaled {
                tracing::warn!(%error, "a change of the agent could not be journaled");
            }
        }
    }
}

/// What the file held before the call, from what was seen then, what it held at the start of the
/// turn or after its last change, and what the agent reports.
fn decide(
    seen: Option<&Look>,
    start: Option<&State>,
    now: &State,
    steps: &[Step],
    written: Option<&str>,
    failed: bool,
) -> Before {
    let agrees = |state: &State| start.is_some_and(|start| start.bytes == state.bytes);
    let follows = |state: &State| leads(state, now, steps, written);
    if let Some(seen) = seen {
        let settled = match (&seen.state.bytes, start) {
            // It was there: some tools take a file away before they write it.
            (None, Some(start)) => start.bytes.is_none(),
            _ => seen.settled,
        };
        if seen.state.bytes != now.bytes {
            // The agent says it replaced another content: somebody changed it after the look.
            let other = steps.iter().any(|(old, new)| {
                Some(new.as_bytes()) == now.bytes.as_deref()
                    && old.is_some_and(|old| {
                        !old.is_empty() && Some(old.as_bytes()) != seen.state.bytes.as_deref()
                    })
                    && steps.len() == 1
            });
            if (agrees(&seen.state) || settled) && !other {
                return Before::Is(seen.state.clone());
            }
            if follows(&seen.state) {
                return Before::Is(seen.state.clone());
            }
        } else if settled {
            return Before::Same;
        }
    }
    match start {
        Some(start) if start.bytes == now.bytes => Before::Same,
        Some(start) if follows(start) => Before::Is(start.clone()),
        _ if failed => Before::Same,
        _ => Before::Unknown,
    }
}

/// Whether what the agent reports turns `before` into `now`.
fn leads(before: &State, now: &State, steps: &[Step], written: Option<&str>) -> bool {
    let Some(now) = now.bytes.as_deref() else {
        // Deleted: only what the report shows whole is certain.
        return matches!((steps, &before.bytes), ([(Some(old), "")], Some(bytes))
            if old.as_bytes() == bytes.as_slice());
    };
    let Some(before) = before.bytes.as_deref() else {
        let new = |(old, new): &Step| old.is_none_or(str::is_empty) && new.as_bytes() == now;
        return matches!(steps, [step] if new(step))
            || steps.is_empty() && written.is_some_and(|text| text.as_bytes() == now);
    };
    let Ok(before) = std::str::from_utf8(before) else {
        return false;
    };
    !steps.is_empty()
        && [false, true].iter().any(|all| {
            let mut text = before.to_owned();
            for (old, new) in steps {
                let Some(old) = old.filter(|old| !old.is_empty() && text.contains(old)) else {
                    return false;
                };
                text = if *all {
                    text.replace(old, new)
                } else {
                    text.replacen(old, new, 1)
                };
            }
            text.as_bytes() == now
        })
}

/// The replacements a call reports for a file: its diffs, or else its input.
fn steps<'a>(call: &'a Value, path: &Path, cwd: &Path) -> Vec<Step<'a>> {
    let mut found = vec![];
    for item in call["content"].as_array().into_iter().flatten() {
        if item["type"] == "diff"
            && item["path"]
                .as_str()
                .is_some_and(|named| resolve(Path::new(named), cwd) == path)
        {
            let new = item["newText"].as_str().unwrap_or_default();
            found.push((item["oldText"].as_str(), new));
        }
    }
    let input = &call["rawInput"];
    let text = |keys: [&str; 4]| keys.iter().find_map(|key| input[key].as_str());
    if found.is_empty()
        && let Some(old) = text(["Target", "old_string", "oldText", "oldString"])
        && let Some(new) = text(["Replacement", "new_string", "newText", "newString"])
    {
        found.push((Some(old), new));
    }
    found
}

/// The content of a call that writes a whole file.
fn whole(call: &Value) -> Option<&str> {
    let input = &call["rawInput"];
    ["Content", "content"]
        .iter()
        .find_map(|key| input[key].as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(text: &str) -> State {
        State {
            bytes: Some(text.into()),
            mode: None,
        }
    }

    fn seen(text: &str, settled: bool) -> Look {
        Look {
            state: state(text),
            settled,
        }
    }

    #[test]
    fn a_content_counts_only_when_something_speaks_for_it() {
        let none = State::default();
        let (a, b, x) = (state("a"), state("b"), state("x"));
        let is = |state: &State| Before::Is(state.clone());
        // Seen, and it had been there for a while or since the start.
        let before = |look: Option<&Look>, start: Option<&State>, steps: &[Step]| {
            decide(look, start, &b, steps, None, false)
        };
        assert_eq!(before(Some(&seen("a", true)), None, &[]), is(&a));
        assert_eq!(before(Some(&seen("a", false)), Some(&a), &[]), is(&a));
        // It may be half of what the agent was writing.
        assert_eq!(
            before(Some(&seen("a", false)), Some(&x), &[]),
            Before::Unknown
        );
        assert_eq!(before(Some(&seen("a", false)), None, &[]), Before::Unknown);
        // The look came too late or never.
        assert_eq!(
            before(Some(&seen("b", false)), Some(&a), &[]),
            Before::Unknown
        );
        let step = [(Some("a"), "b")];
        assert_eq!(before(Some(&seen("b", false)), Some(&a), &step), is(&a));
        assert_eq!(before(None, Some(&a), &step), is(&a));
        assert_eq!(before(None, Some(&x), &step), Before::Unknown);
        assert_eq!(before(None, None, &step), Before::Unknown);
        assert_eq!(before(None, Some(&none), &[(None, "b")]), is(&none));
        assert_eq!(before(None, Some(&a), &[(None, "b")]), Before::Unknown);
        assert_eq!(before(None, Some(&b), &[]), Before::Same);
        // The agent replaced something else than what was seen.
        let other = [(Some("x"), "b")];
        assert_eq!(
            before(Some(&seen("a", true)), None, &other),
            Before::Unknown
        );
        // Gone for the moment in which it was looked at.
        let gone = Look {
            state: none.clone(),
            settled: true,
        };
        assert_eq!(before(Some(&gone), Some(&a), &[]), Before::Unknown);
        assert_eq!(before(Some(&gone), Some(&none), &[]), is(&none));
    }

    #[test]
    fn the_index_is_searched_by_whole_names() {
        let index = b"100644 aaaa 0\tdir/file\x00100755 bbbb 0\tfile\x00120000 cccc 0\tlink\x00";
        let found = |name| entry(index, name);
        assert_eq!(found("file"), Some(("100755".into(), "bbbb".into())));
        assert_eq!(found("dir/file"), Some(("100644".into(), "aaaa".into())));
        assert_eq!(found("dir"), None);
        assert_eq!(found("ile"), None);
    }
}

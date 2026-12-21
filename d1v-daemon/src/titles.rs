//! Session titles and project metadata for the app's sidebar.
//!
//! When the first user message of a session with a placeholder title is taken into a
//! turn, the session gets a heuristic title and emoji at once, then a generated one in
//! the background; when that first turn ends, the title is generated once more with
//! the assistant's final text. A title the user set is never replaced: every write here
//! is an automatic [`SessionPatch`], which the store drops atomically for such
//! sessions. Generation runs beside the turn and never delays or fails it.
//!
//! Generators, in order: the app's on-device `titler` provider when registered, else
//! the session's own model. Any failure keeps the heuristic title.
//!
//! The git work tree (`project_root`) and branch of a session are read here too, from
//! the files under `.git`, at creation and after every turn.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use d1v_agent::title::{
    self, GeneratedTitle, MAX_OUTPUT_TOKENS, TITLER_PROVIDER, TITLER_TOOL, heuristic_emoji,
    heuristic_title,
};
use d1v_core::{CancellationToken, ChatRequest, EventSink, ModelResolver, SessionPatch, Store};
use d1v_proto::{Event, EventBody, ProviderCall, SessionInfo, StreamDelta, TaskInfo, TitleSource};

use crate::{external::Externals, runner::TurnHooks};

/// How long the app's on-device generator may take.
pub const PROVIDER_TIMEOUT: Duration = Duration::from_secs(8);
/// How long a model title request may take.
pub const MODEL_TIMEOUT: Duration = Duration::from_secs(45);

const MAIN_AGENT: &str = "main";

/// Per-session bookkeeping of the first turn's title jobs.
#[derive(Default)]
struct Titling {
    /// The first user message, kept for the regeneration at the end of the turn.
    user_text: String,
    /// Set until the first turn has ended.
    first_turn: bool,
    /// Jobs are numbered; a result older than the last one applied is dropped, so the
    /// title that saw the assistant's reply wins whatever order replies arrive in.
    next_job: u64,
    applied: u64,
}

pub struct Titles {
    store: Arc<dyn Store>,
    /// The client hub, not a [`TitleSink`], so nothing here observes its own writes.
    sink: Arc<dyn EventSink>,
    models: Arc<dyn ModelResolver>,
    externals: Arc<Externals>,
    sessions: Mutex<HashMap<String, Titling>>,
    me: Weak<Titles>,
}

impl Titles {
    pub fn new(
        store: Arc<dyn Store>,
        sink: Arc<dyn EventSink>,
        models: Arc<dyn ModelResolver>,
        externals: Arc<Externals>,
    ) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            store,
            sink,
            models,
            externals,
            sessions: Mutex::default(),
            me: me.clone(),
        })
    }

    /// Sees every event the agent appends; acts on a user message of the main agent.
    pub fn observe(&self, event: &Event) {
        if let EventBody::Message {
            source,
            text,
            attachments,
            ..
        } = &event.body
            && source.can_authorize()
            && event.agent_path.len() == 1
            && event.agent_path[0] == MAIN_AGENT
        {
            // A message of attachments only is named after its first file.
            let text = match attachments.first() {
                Some(attachment) if text.trim().is_empty() => &attachment.name,
                _ => text,
            };
            self.first_message(&event.session_id, text);
        }
    }

    fn first_message(&self, session_id: &str, text: &str) {
        let Ok(session) = self.store.session(session_id) else {
            return;
        };
        if session.title_source != TitleSource::Placeholder {
            return;
        }
        let patch = SessionPatch {
            title: Some(heuristic_title(text)),
            emoji: Some(heuristic_emoji(text).to_string()),
            title_source: Some(TitleSource::Auto),
            automatic: true,
            ..SessionPatch::default()
        };
        self.apply(session_id, &session, patch);
        self.sessions.lock().unwrap().insert(
            session_id.to_string(),
            Titling {
                user_text: text.to_string(),
                first_turn: true,
                ..Titling::default()
            },
        );
        self.spawn_job(session_id, text.to_string(), None);
    }

    /// After a turn: refreshes the git metadata, and regenerates the title once with the
    /// assistant's final text when this was the session's first turn.
    pub fn turn_finished(&self, session_id: &str) {
        let Ok(session) = self.store.session(session_id) else {
            return;
        };
        let mut meta = git_meta(Path::new(&session.cwd));
        // A worktree session belongs to the repository it was made from, not to the
        // worktree's own top directory.
        if session.worktree {
            meta.project_root = session.project_root.clone();
        }
        if meta.project_root != session.project_root || meta.branch != session.branch {
            let patch = SessionPatch {
                project_root: Some(meta.project_root),
                branch: Some(meta.branch),
                ..SessionPatch::default()
            };
            self.apply(session_id, &session, patch);
        }
        let user_text = {
            let mut sessions = self.sessions.lock().unwrap();
            match sessions.get_mut(session_id) {
                Some(titling) if titling.first_turn => {
                    titling.first_turn = false;
                    titling.user_text.clone()
                }
                _ => return,
            }
        };
        let Ok(session) = self.store.session(session_id) else {
            return;
        };
        if session.title_source != TitleSource::Auto {
            return;
        }
        let assistant = self.final_assistant_text(session_id);
        self.spawn_job(session_id, user_text, assistant);
    }

    fn final_assistant_text(&self, session_id: &str) -> Option<String> {
        let events = self.store.events(session_id, 0, 0).ok()?;
        let main = [MAIN_AGENT.to_string()];
        // Not text a rewind undid.
        d1v_agent::rewind::visible_on(&events, &main)
            .into_iter()
            .rev()
            .find_map(|event| match &event.body {
                EventBody::AssistantText { text, .. } if !text.trim().is_empty() => {
                    Some(text.clone())
                }
                _ => None,
            })
    }

    fn spawn_job(&self, session_id: &str, user_text: String, assistant: Option<String>) {
        let job = {
            let mut sessions = self.sessions.lock().unwrap();
            let titling = sessions.entry(session_id.to_string()).or_default();
            titling.next_job += 1;
            titling.next_job
        };
        let Some(me) = self.me.upgrade() else { return };
        let session_id = session_id.to_string();
        tokio::spawn(async move {
            let generated = me
                .generate(&session_id, &user_text, assistant.as_deref())
                .await;
            let Some(generated) = generated else {
                return;
            };
            let mut sessions = me.sessions.lock().unwrap();
            let Some(titling) = sessions.get_mut(&session_id) else {
                return;
            };
            if job < titling.applied {
                return;
            }
            titling.applied = job;
            let Ok(session) = me.store.session(&session_id) else {
                return;
            };
            if session.title_source != TitleSource::Auto {
                return;
            }
            let patch = SessionPatch {
                title: Some(generated.title),
                emoji: Some(generated.emoji),
                automatic: true,
                ..SessionPatch::default()
            };
            me.apply(&session_id, &session, patch);
        });
    }

    /// Writes `patch` and tells clients, unless nothing visible changed.
    fn apply(&self, session_id: &str, before: &SessionInfo, patch: SessionPatch) {
        match self.store.update_session(session_id, patch) {
            Ok(after) => {
                let changed = after.title != before.title
                    || after.emoji != before.emoji
                    || after.title_source != before.title_source
                    || after.project_root != before.project_root
                    || after.branch != before.branch;
                if changed {
                    self.sink.session_changed(&after);
                }
            }
            Err(error) => tracing::warn!(session_id, %error, "could not update the title"),
        }
    }

    async fn generate(
        &self,
        session_id: &str,
        user_text: &str,
        assistant: Option<&str>,
    ) -> Option<GeneratedTitle> {
        if self.externals.has_tool(TITLER_PROVIDER, TITLER_TOOL) {
            return self.ask_provider(session_id, user_text, assistant).await;
        }
        self.ask_model(session_id, user_text, assistant).await
    }

    async fn ask_provider(
        &self,
        session_id: &str,
        user_text: &str,
        assistant: Option<&str>,
    ) -> Option<GeneratedTitle> {
        let call = ProviderCall {
            session_id: session_id.to_string(),
            tool: TITLER_TOOL.to_string(),
            arguments: title::provider_arguments(user_text, assistant),
        };
        match self
            .externals
            .call_provider(TITLER_PROVIDER, call, PROVIDER_TIMEOUT)
            .await
        {
            Ok(result) if result.ok => {
                let parsed = title::parse_generated(&result.output, user_text);
                if parsed.is_none() {
                    tracing::debug!(session_id, "the titler answered something unusable");
                }
                parsed
            }
            Ok(result) => {
                tracing::debug!(session_id, output = %result.output, "the titler failed");
                None
            }
            Err(error) => {
                tracing::debug!(session_id, %error, "the titler did not answer");
                None
            }
        }
    }

    async fn ask_model(
        &self,
        session_id: &str,
        user_text: &str,
        assistant: Option<&str>,
    ) -> Option<GeneratedTitle> {
        let session = self.store.session(session_id).ok()?;
        if session
            .provider
            .as_deref()
            .is_some_and(|p| p.starts_with("agent:"))
        {
            return None;
        }
        let model = match self.models.resolve(&session).await {
            Ok(model) => model,
            Err(error) => {
                tracing::debug!(session_id, %error, "no model for a title");
                return None;
            }
        };
        let request = ChatRequest {
            model: model.model.clone(),
            messages: title::title_messages(user_text, assistant),
            tools: Vec::new(),
            max_output_tokens: MAX_OUTPUT_TOKENS.min(model.max_output_tokens.max(1)),
            tool_choice: Default::default(),
            effort: None,
        };
        // Deltas are not shown anywhere; the receiver is dropped at once.
        let (deltas, _) = tokio::sync::mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let reply = tokio::time::timeout(
            MODEL_TIMEOUT,
            model.client.chat(request, deltas, cancel.clone()),
        )
        .await;
        match reply {
            Ok(Ok(response)) => title::parse_generated(&response.text, user_text),
            Ok(Err(error)) => {
                tracing::debug!(session_id, %error, "the title request failed");
                None
            }
            Err(_) => {
                cancel.cancel();
                tracing::debug!(session_id, "the title request timed out");
                None
            }
        }
    }
}

impl TurnHooks for Titles {
    fn turn_finished(&self, session_id: &str) {
        Titles::turn_finished(self, session_id);
    }
}

/// The client hub with [`Titles`] watching the events that pass through it. This is the
/// sink the agent writes to.
pub struct TitleSink {
    pub inner: Arc<dyn EventSink>,
    pub titles: Arc<Titles>,
}

impl EventSink for TitleSink {
    fn event(&self, event: &Event) {
        self.inner.event(event);
        self.titles.observe(event);
    }

    fn delta(&self, delta: &StreamDelta) {
        self.inner.delta(delta);
    }

    fn session_changed(&self, session: &SessionInfo) {
        self.inner.session_changed(session);
    }

    fn task_changed(&self, task: &TaskInfo) {
        self.inner.task_changed(task);
    }

    fn inbox_changed(&self, session_id: &str) {
        self.inner.inbox_changed(session_id);
    }
}

/// Where a directory sits in git.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitMeta {
    /// Top of the work tree containing the directory.
    pub project_root: Option<String>,
    /// Checked-out branch; `None` when HEAD is detached.
    pub branch: Option<String>,
}

/// Reads git metadata from the files, without running git: walks up from `dir` to the
/// first `.git` (a directory, or a file with `gitdir:` as in worktrees and
/// submodules), then reads `HEAD`.
pub fn git_meta(dir: &Path) -> GitMeta {
    let mut current = Some(dir);
    while let Some(candidate) = current {
        let dot_git = candidate.join(".git");
        if let Some(git_dir) = resolve_git_dir(&dot_git) {
            return GitMeta {
                project_root: Some(candidate.to_string_lossy().into_owned()),
                branch: read_branch(&git_dir),
            };
        }
        current = candidate.parent();
    }
    GitMeta::default()
}

fn resolve_git_dir(dot_git: &Path) -> Option<PathBuf> {
    let metadata = std::fs::metadata(dot_git).ok()?;
    if metadata.is_dir() {
        return dot_git
            .join("HEAD")
            .is_file()
            .then(|| dot_git.to_path_buf());
    }
    // A worktree or submodule: `.git` is a file naming the real git directory.
    let text = std::fs::read_to_string(dot_git).ok()?;
    let target = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("gitdir:"))?
        .trim();
    if target.is_empty() {
        return None;
    }
    let target = Path::new(target);
    let git_dir = if target.is_absolute() {
        target.to_path_buf()
    } else {
        dot_git.parent()?.join(target)
    };
    git_dir.join("HEAD").is_file().then_some(git_dir)
}

fn read_branch(git_dir: &Path) -> Option<String> {
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let reference = head.trim().strip_prefix("ref:")?.trim();
    let branch = reference.strip_prefix("refs/heads/").unwrap_or(reference);
    (!branch.is_empty()).then(|| branch.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn a_plain_repository_from_a_subdirectory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        write(&root.join(".git/HEAD"), "ref: refs/heads/feature/titles\n");
        let nested = root.join("src/deep");
        std::fs::create_dir_all(&nested).unwrap();
        let expected = GitMeta {
            project_root: Some(root.to_string_lossy().into_owned()),
            branch: Some("feature/titles".into()),
        };
        assert_eq!(git_meta(&nested), expected);
        assert_eq!(git_meta(&root), expected);
    }

    #[test]
    fn a_detached_head_has_no_branch() {
        let dir = tempfile::tempdir().unwrap();
        write(
            &dir.path().join(".git/HEAD"),
            "3f786850e387550fdab836ed7e6dc881de23001b\n",
        );
        let meta = git_meta(dir.path());
        assert_eq!(
            meta.project_root,
            Some(dir.path().to_string_lossy().into_owned())
        );
        assert_eq!(meta.branch, None);
    }

    #[test]
    fn a_linked_worktree_reads_its_own_head() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main");
        write(&main.join(".git/HEAD"), "ref: refs/heads/main\n");
        write(
            &main.join(".git/worktrees/wt/HEAD"),
            "ref: refs/heads/session-branch\n",
        );
        // Relative gitdir, as `git worktree add --relative-paths` writes it.
        let relative = dir.path().join("wt-relative");
        write(
            &relative.join(".git"),
            "gitdir: ../main/.git/worktrees/wt\n",
        );
        let meta = git_meta(&relative.join("sub"));
        // `sub` does not exist; walking up still finds the worktree.
        assert_eq!(meta.branch.as_deref(), Some("session-branch"));
        assert_eq!(
            meta.project_root,
            Some(relative.to_string_lossy().into_owned())
        );
        // Absolute gitdir, the default.
        let absolute = dir.path().join("wt-absolute");
        write(
            &absolute.join(".git"),
            &format!("gitdir: {}\n", main.join(".git/worktrees/wt").display()),
        );
        assert_eq!(
            git_meta(&absolute).branch.as_deref(),
            Some("session-branch")
        );
    }

    #[test]
    fn outside_git_there_is_nothing() {
        let dir = tempfile::tempdir().unwrap();
        // A `.git` file pointing nowhere and a `.git` dir without HEAD do not count.
        let broken = dir.path().join("broken");
        write(&broken.join(".git"), "gitdir: ./missing\n");
        let empty = dir.path().join("empty");
        std::fs::create_dir_all(empty.join(".git")).unwrap();
        // The temp dir itself may sit inside a repository on a developer's machine, so
        // compare against what its parent resolves to rather than assuming nothing.
        let outer = git_meta(dir.path());
        assert_eq!(git_meta(&broken), outer);
        assert_eq!(git_meta(&empty), outer);
        assert_eq!(git_meta(Path::new("/")), GitMeta::default());
    }
}

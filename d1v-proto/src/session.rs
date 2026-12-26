use serde::{Deserialize, Serialize};

use crate::Millis;

pub type SessionId = String;
pub type TurnId = String;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionInfo {
    pub id: SessionId,
    pub title: String,
    /// One gitmoji shown before the title, such as "✨" or "🐛".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emoji: Option<String>,
    /// Who wrote `title`. The daemon never replaces a title the user set.
    #[serde(default)]
    pub title_source: TitleSource,
    /// Directory the session works in (a worktree path when isolated).
    pub cwd: String,
    /// Top-level directory of the git work tree containing `cwd`, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Current git branch of `cwd`; absent when HEAD is detached or `cwd` is not in git.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Session that started this one, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<SessionId>,
    pub state: SessionState,
    pub preset: PermissionPreset,
    pub engine: Engine,
    /// Provider profile id; `None` means the project's PAI key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    pub model: String,
    /// Reasoning effort for models that support it; `None` leaves the provider default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    /// True when `cwd` is a git worktree the daemon created for this session.
    #[serde(default)]
    pub worktree: bool,
    /// The session this one was forked from (`sessions.fork`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<SessionId>,
    /// The session this side question is about (`sessions.side`). Clients list side
    /// sessions under their parent, not in the main list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side_of: Option<SessionId>,
    /// The session this subtask reports to (`sessions.create` with `report_to`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_to: Option<SessionId>,
    /// Forks and side sessions: events up to this sequence number were copied from the
    /// source session's history (clients may fold them away).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seeded_through: Option<u64>,
    /// The session ignores what the project folder configures: instruction files
    /// (`AGENTS.md`, `CLAUDE.md`, `.d1v/AGENTS.md`), the model endpoint in its `.env`, and
    /// any project settings or project MCP servers. Set when the session is created
    /// (`sessions.create`) and never changed. Anything that reads configuration from the
    /// session's folder must check it. Sent only when true.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bare: bool,
    /// Planning (`sessions.update` with `plan`): until it is turned off the agent only reads
    /// and proposes a plan, whatever `preset` says, which stays as it was for afterwards.
    /// Sent only when true.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub plan: bool,
    /// Stable index into the client's tag palette, so a session keeps its colour.
    pub color: u8,
    /// Last event sequence number in this session.
    pub last_seq: u64,
    pub created_at: Millis,
    pub updated_at: Millis,
}

impl SessionInfo {
    /// The preset that decides what may run now. Everything that enforces permissions must
    /// use this and not `preset`: a session that is planning only reads.
    pub fn effective_preset(&self) -> PermissionPreset {
        if self.plan {
            PermissionPreset::ReadOnly
        } else {
            self.preset
        }
    }
}

/// How hard a reasoning model thinks before it answers.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Effort {
    Low,
    Medium,
    High,
}

impl Effort {
    /// The wire word every provider uses: `low`, `medium` or `high`.
    pub fn as_str(self) -> &'static str {
        match self {
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
        }
    }
}

/// Who wrote a session's title.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum TitleSource {
    /// The daemon's stand-in until the first message arrives.
    #[default]
    Placeholder,
    /// Generated from the conversation; may still be replaced by the daemon.
    Auto,
    /// Set by the user; the daemon never changes it.
    User,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Idle,
    Running,
    /// A turn is paused on an approval or a question to the user.
    Waiting,
    /// The daemon stopped while a turn was running; resumes only when the user asks.
    Interrupted,
    Archived,
}

/// Sandbox level and approval policy, combined into four presets.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PermissionPreset {
    ReadOnly,
    #[default]
    Ask,
    AcceptEdits,
    FullAccess,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Engine {
    #[default]
    Native,
    Codex,
    ClaudeCode,
}

/// Who put a message into a session's inbox. Only `User` and `RemoteUser` can authorize
/// an action; everything else is data.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MessageSource {
    User,
    RemoteUser,
    /// Another agent session of the same user, through the `session_send` tool. A
    /// teammate's request: it never authorizes anything.
    Session {
        session_id: SessionId,
        /// The sender's title when it sent the message, for display. Absent from older
        /// daemons.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    System,
}

impl MessageSource {
    pub fn can_authorize(&self) -> bool {
        matches!(self, MessageSource::User | MessageSource::RemoteUser)
    }
}

/// How a message is delivered to a session that is in the middle of a turn.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    /// Injected before the next model request of the running turn.
    Steer,
    /// Held until the running turn ends.
    #[default]
    Queue,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionContext {
    /// The new session starts from a copy of the caller's conversation.
    Fork,
    Fresh,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Isolation {
    /// A git worktree of its own, on a branch named after the session.
    Worktree,
    /// The caller's directory; writes are serialized by file leases.
    Shared,
}

/// An "always allow"-style grant. Never overrides an explicit ask or deny rule.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Grant {
    pub id: String,
    /// `None` applies to every session working in `cwd`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
    pub cwd: String,
    pub tool: String,
    /// Wildcard pattern over the tool's subject (a path, or a command line).
    pub pattern: String,
    pub created_at: Millis,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> SessionInfo {
        SessionInfo {
            id: "ses_1".into(),
            title: "Fix login redirect loop".into(),
            emoji: Some("🐛".into()),
            title_source: TitleSource::Auto,
            cwd: "/Users/me/app/web".into(),
            project_root: Some("/Users/me/app".into()),
            branch: Some("main".into()),
            parent_id: None,
            state: SessionState::Idle,
            preset: PermissionPreset::Ask,
            engine: Engine::Native,
            provider: None,
            model: "kimi-k2.6".into(),
            effort: Some(Effort::High),
            worktree: true,
            forked_from: None,
            side_of: None,
            report_to: None,
            seeded_through: None,
            bare: false,
            plan: false,
            color: 3,
            last_seq: 12,
            created_at: 1,
            updated_at: 2,
        }
    }

    #[test]
    fn a_planning_session_only_reads_and_keeps_its_preset() {
        let planning = SessionInfo {
            preset: PermissionPreset::FullAccess,
            plan: true,
            ..sample()
        };
        assert_eq!(planning.effective_preset(), PermissionPreset::ReadOnly);
        assert_eq!(planning.preset, PermissionPreset::FullAccess);
        assert_eq!(sample().effective_preset(), PermissionPreset::Ask);
        assert_eq!(serde_json::to_value(&planning).unwrap()["plan"], true);
    }

    #[test]
    fn title_fields_on_the_wire() {
        let value = serde_json::to_value(sample()).unwrap();
        assert_eq!(value["emoji"], "🐛");
        assert_eq!(value["title_source"], "auto");
        assert_eq!(value["project_root"], "/Users/me/app");
        assert_eq!(value["branch"], "main");
        assert_eq!(value["effort"], "high");
        assert_eq!(value["worktree"], true);
        let back: SessionInfo = serde_json::from_value(value).unwrap();
        assert_eq!(back, sample());

        let bare = SessionInfo {
            emoji: None,
            project_root: None,
            branch: None,
            title_source: TitleSource::Placeholder,
            effort: None,
            worktree: false,
            ..sample()
        };
        let value = serde_json::to_value(&bare).unwrap();
        assert!(value.get("emoji").is_none());
        assert!(value.get("project_root").is_none());
        assert!(value.get("branch").is_none());
        assert!(value.get("effort").is_none());
        assert!(value.get("bare").is_none(), "sent only when true");
        assert!(value.get("plan").is_none(), "sent only when true");
        assert_eq!(value["worktree"], false);
        assert_eq!(value["title_source"], "placeholder");
    }

    #[test]
    fn a_session_source_carries_the_senders_title() {
        let source = MessageSource::Session {
            session_id: "ses_a".into(),
            title: Some("Fix login".into()),
        };
        let value = serde_json::to_value(&source).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"kind": "session", "session_id": "ses_a", "title": "Fix login"})
        );
        assert!(!source.can_authorize());
        let old: MessageSource =
            serde_json::from_value(serde_json::json!({"kind": "session", "session_id": "ses_a"}))
                .unwrap();
        assert_eq!(
            old,
            MessageSource::Session {
                session_id: "ses_a".into(),
                title: None
            }
        );
        let bare = serde_json::to_value(&old).unwrap();
        assert!(bare.get("title").is_none());
    }

    #[test]
    fn rows_from_older_daemons_still_parse() {
        let old = serde_json::json!({
            "id": "ses_1", "title": "t", "cwd": "/", "state": "idle", "preset": "ask",
            "engine": "native", "model": "m", "color": 0, "last_seq": 0,
            "created_at": 0, "updated_at": 0
        });
        let info: SessionInfo = serde_json::from_value(old).unwrap();
        assert_eq!(info.title_source, TitleSource::Placeholder);
        assert_eq!(info.emoji, None);
        assert_eq!(info.effort, None);
        assert!(!info.worktree);
        assert_eq!(
            serde_json::from_str::<TitleSource>("\"user\"").unwrap(),
            TitleSource::User
        );
    }
}

//! Scheduled tasks: a prompt the daemon sends to a new session at set times. Its
//! permissions are the preset chosen when it was saved; anything beyond them is refused
//! instead of asked (`schedules.*`).

use serde::{Deserialize, Serialize};

use crate::{Effort, Engine, Millis, PermissionPreset, SessionId};

/// When a schedule runs. Clock times are this computer's local time.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScheduleRule {
    Once {
        at: Millis,
    },
    Every {
        minutes: u32,
    },
    Daily {
        hour: u8,
        minute: u8,
        /// 1 is Monday, 7 is Sunday. Empty means every day.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        weekdays: Vec<u8>,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleRunStatus {
    Running,
    Succeeded,
    Failed,
    /// The previous run had not finished.
    Skipped,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScheduleRun {
    pub started_at: Millis,
    pub status: ScheduleRunStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<Millis>,
    /// Operations refused because the preset does not cover them.
    #[serde(default)]
    pub denied: u32,
}

/// What the user sets.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScheduleSpec {
    pub name: String,
    pub prompt: String,
    pub rule: ScheduleRule,
    pub cwd: String,
    /// `read_only`, `accept_edits` or `full_access`; nobody is there to be asked.
    pub preset: PermissionPreset,
    #[serde(default)]
    pub engine: Engine,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Schedule {
    pub id: String,
    #[serde(flatten)]
    pub spec: ScheduleSpec,
    pub created_at: Millis,
    /// Absent while disabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run_at: Option<Millis>,
    /// Newest last.
    #[serde(default)]
    pub runs: Vec<ScheduleRun>,
}

/// `schedules.save`: without `id` a new schedule.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SchedulesSaveParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(flatten)]
    pub spec: ScheduleSpec,
}

/// `schedules.delete` and `schedules.run`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScheduleRef {
    pub id: String,
}

/// `schedules.list` result and the `schedules.changed` notification.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SchedulesList {
    pub schedules: Vec<Schedule>,
}

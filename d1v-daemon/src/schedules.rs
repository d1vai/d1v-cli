//! Runs scheduled tasks: at each due time a new session gets the schedule's prompt, with
//! the preset chosen when it was saved, and nobody is asked for more. Kept in
//! `schedules.json`; times missed while asleep or stopped are caught up once.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use d1v_core::{CancellationToken, CoreError, NewSession, Paths, Result, Services, new_id, now_ms};
use d1v_proto::{
    Decision, Delivery, EventBody, MessageSource, Millis, PermissionPreset, Schedule, ScheduleRule,
    ScheduleRun, ScheduleRunStatus, ScheduleSpec, SchedulesList, SchedulesSaveParams, SessionState,
    TitleSource, TurnOutcome, notifications,
};
use jiff::{Timestamp, ToSpan, tz::TimeZone};

use crate::{approvals::Approvals, hub::Hub, rpc::SessionControl, titles::git_meta};

const TICK: Duration = Duration::from_secs(10);
const MIN_INTERVAL_MINUTES: u32 = 5;
const KEPT_RUNS: usize = 20;
const EMOJI: &str = "⏰";

pub struct Schedules {
    path: PathBuf,
    all: Mutex<Vec<Schedule>>,
    services: Services,
    hub: Arc<Hub>,
    approvals: Arc<Approvals>,
    control: Arc<dyn SessionControl>,
}

impl Schedules {
    pub fn new(
        paths: &Paths,
        services: Services,
        hub: Arc<Hub>,
        approvals: Arc<Approvals>,
        control: Arc<dyn SessionControl>,
    ) -> Arc<Self> {
        let path = paths.root.join("schedules.json");
        let all = load(&path);
        // A run that was going when the daemon stopped is still nobody's to answer.
        for run in all.iter().flat_map(|schedule| &schedule.runs) {
            if run.status == ScheduleRunStatus::Running
                && let Some(session) = &run.session_id
            {
                approvals.leave_unattended(session);
            }
        }
        Arc::new(Self {
            path,
            all: Mutex::new(all),
            services,
            hub,
            approvals,
            control,
        })
    }

    pub async fn keep(self: Arc<Self>, stop: CancellationToken) {
        let mut ticks = tokio::time::interval(TICK);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = stop.cancelled() => return,
                _ = ticks.tick() => self.tick(now_ms()),
            }
        }
    }

    pub fn list(&self) -> SchedulesList {
        let mut all = self.all.lock().unwrap();
        // A client asking should not have to wait for the next tick to see a run end.
        self.settle(&mut all, now_ms());
        SchedulesList {
            schedules: all.clone(),
        }
    }

    fn settle(&self, all: &mut [Schedule], now: Millis) {
        let mut changed = false;
        for run in all.iter_mut().flat_map(|schedule| &mut schedule.runs) {
            if run.status == ScheduleRunStatus::Running {
                changed |= self.finish(run, now);
            }
        }
        if changed && let Err(error) = self.changed(all) {
            tracing::warn!(%error, "could not save schedules");
        }
    }

    pub fn save(&self, params: SchedulesSaveParams) -> Result<Schedule> {
        let spec = checked(params.spec)?;
        let now = now_ms();
        let mut all = self.all.lock().unwrap();
        let next = if spec.enabled {
            next_run(&spec.rule, now)
        } else {
            None
        };
        if spec.enabled && next.is_none() {
            return Err(CoreError::Invalid("that time has passed".into()));
        }
        let saved = match params.id {
            Some(id) => {
                let found = all
                    .iter_mut()
                    .find(|schedule| schedule.id == id)
                    .ok_or_else(|| CoreError::NotFound(format!("schedule {id}")))?;
                found.spec = spec;
                found.next_run_at = next;
                found.clone()
            }
            None => {
                let schedule = Schedule {
                    id: new_id("sch"),
                    spec,
                    created_at: now,
                    next_run_at: next,
                    runs: Vec::new(),
                };
                all.push(schedule.clone());
                schedule
            }
        };
        self.changed(&all)?;
        Ok(saved)
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        let mut all = self.all.lock().unwrap();
        let before = all.len();
        all.retain(|schedule| schedule.id != id);
        if all.len() == before {
            return Err(CoreError::NotFound(format!("schedule {id}")));
        }
        self.changed(&all)
    }

    /// Runs it now, leaving its next time as it was.
    pub fn run(&self, id: &str) -> Result<ScheduleRun> {
        let mut all = self.all.lock().unwrap();
        let schedule = all
            .iter_mut()
            .find(|schedule| schedule.id == id)
            .ok_or_else(|| CoreError::NotFound(format!("schedule {id}")))?;
        if running(schedule) {
            return Err(CoreError::Conflict("it is already running".into()));
        }
        let run = self.start(&schedule.spec, now_ms());
        push(schedule, run.clone());
        self.changed(&all)?;
        Ok(run)
    }

    fn tick(&self, now: Millis) {
        let mut all = self.all.lock().unwrap();
        self.settle(&mut all, now);
        let mut changed = false;
        for schedule in all.iter_mut() {
            if !schedule.spec.enabled || schedule.next_run_at.is_none_or(|due| due > now) {
                continue;
            }
            let run = if running(schedule) {
                ScheduleRun {
                    started_at: now,
                    status: ScheduleRunStatus::Skipped,
                    session_id: None,
                    finished_at: Some(now),
                    denied: 0,
                }
            } else {
                self.start(&schedule.spec, now)
            };
            push(schedule, run);
            if matches!(schedule.spec.rule, ScheduleRule::Once { .. }) {
                schedule.spec.enabled = false;
                schedule.next_run_at = None;
            } else {
                schedule.next_run_at = next_run(&schedule.spec.rule, now);
            }
            changed = true;
        }
        if changed && let Err(error) = self.changed(&all) {
            tracing::warn!(%error, "could not save schedules");
        }
    }

    fn start(&self, spec: &ScheduleSpec, now: Millis) -> ScheduleRun {
        let mut run = ScheduleRun {
            started_at: now,
            status: ScheduleRunStatus::Running,
            session_id: None,
            finished_at: None,
            denied: 0,
        };
        if let Err(error) = self.open(spec, &mut run) {
            tracing::warn!(schedule = %spec.name, %error, "scheduled run failed to start");
            run.status = ScheduleRunStatus::Failed;
            run.finished_at = Some(now);
        }
        run
    }

    fn open(&self, spec: &ScheduleSpec, run: &mut ScheduleRun) -> Result<()> {
        let cwd = Path::new(&spec.cwd);
        if !cwd.is_dir() {
            return Err(CoreError::Invalid(format!(
                "{} is not a directory",
                spec.cwd
            )));
        }
        let meta = git_meta(cwd);
        let store = &self.services.store;
        let session = store.create_session(NewSession {
            title: spec.name.clone(),
            title_source: TitleSource::User,
            emoji: Some(EMOJI.into()),
            cwd: spec.cwd.clone(),
            project_root: meta.project_root,
            branch: meta.branch,
            preset: spec.preset,
            engine: spec.engine,
            provider: spec.provider.clone(),
            model: spec.model.clone().unwrap_or_default(),
            effort: spec.effort,
            ..NewSession::default()
        })?;
        run.session_id = Some(session.id.clone());
        self.approvals.leave_unattended(&session.id);
        self.services.sink.session_changed(&session);
        store.push_inbox(
            &session.id,
            MessageSource::User,
            &spec.prompt,
            Delivery::Queue,
        )?;
        self.services.sink.inbox_changed(&session.id);
        self.control.wake(&session.id);
        Ok(())
    }

    /// Records how a run ended, once its turn has.
    fn finish(&self, run: &mut ScheduleRun, now: Millis) -> bool {
        let store = &self.services.store;
        let Some(id) = run.session_id.as_deref() else {
            run.status = ScheduleRunStatus::Failed;
            return true;
        };
        let (Ok(session), Ok(events)) = (store.session(id), store.events(id, 0, 0)) else {
            run.status = ScheduleRunStatus::Failed;
            run.finished_at = Some(now);
            return true;
        };
        if matches!(session.state, SessionState::Running | SessionState::Waiting) {
            return false;
        }
        let outcome = events.iter().rev().find_map(|event| match &event.body {
            EventBody::TurnFinished { outcome, .. } => Some(*outcome),
            _ => None,
        });
        let status = match outcome {
            Some(TurnOutcome::Completed) => ScheduleRunStatus::Succeeded,
            Some(_) => ScheduleRunStatus::Failed,
            None if session.state == SessionState::Idle => return false,
            None => ScheduleRunStatus::Failed,
        };
        run.status = status;
        run.finished_at = Some(now);
        run.denied = events
            .iter()
            .filter(|event| {
                matches!(
                    event.body,
                    EventBody::ApprovalResolved {
                        decision: Decision::Unavailable,
                        ..
                    }
                )
            })
            .count() as u32;
        true
    }

    fn changed(&self, all: &[Schedule]) -> Result<()> {
        let list = SchedulesList {
            schedules: all.to_vec(),
        };
        let text = serde_json::to_vec_pretty(&list).map_err(|e| CoreError::Other(e.to_string()))?;
        let staged = self.path.with_extension("json.tmp");
        std::fs::write(&staged, text)
            .and_then(|()| std::fs::rename(&staged, &self.path))
            .map_err(|e| CoreError::Storage(format!("could not save schedules: {e}")))?;
        self.hub.broadcast(notifications::SCHEDULES_CHANGED, &list);
        Ok(())
    }
}

/// A file that cannot be read is set aside rather than overwritten.
fn load(path: &Path) -> Vec<Schedule> {
    let Ok(text) = std::fs::read(path) else {
        return Vec::new();
    };
    match serde_json::from_slice::<SchedulesList>(&text) {
        Ok(list) => list.schedules,
        Err(error) => {
            tracing::warn!(%error, "schedules.json is unreadable; set aside");
            let _ = std::fs::rename(path, path.with_extension("json.unreadable"));
            Vec::new()
        }
    }
}

fn running(schedule: &Schedule) -> bool {
    schedule
        .runs
        .iter()
        .any(|run| run.status == ScheduleRunStatus::Running)
}

fn push(schedule: &mut Schedule, run: ScheduleRun) {
    schedule.runs.push(run);
    // The oldest finished runs go first; a running one is still being followed.
    while schedule.runs.len() > KEPT_RUNS {
        let Some(old) = schedule
            .runs
            .iter()
            .position(|run| run.status != ScheduleRunStatus::Running)
        else {
            break;
        };
        schedule.runs.remove(old);
    }
}

fn checked(mut spec: ScheduleSpec) -> Result<ScheduleSpec> {
    let invalid = |why: &str| Err(CoreError::Invalid(why.into()));
    spec.name = spec.name.trim().to_string();
    if spec.name.is_empty() || spec.prompt.trim().is_empty() {
        return invalid("a schedule needs a name and a prompt");
    }
    if spec.preset == PermissionPreset::Ask {
        return invalid("choose what it may do: nobody is there to be asked when it runs");
    }
    if !Path::new(&spec.cwd).is_absolute() || !Path::new(&spec.cwd).is_dir() {
        return invalid("choose an existing folder");
    }
    match &spec.rule {
        ScheduleRule::Every { minutes } if *minutes < MIN_INTERVAL_MINUTES => {
            invalid("the shortest interval is 5 minutes")
        }
        ScheduleRule::Daily {
            hour,
            minute,
            weekdays,
        } if *hour > 23 || *minute > 59 || weekdays.iter().any(|day| !(1..=7).contains(day)) => {
            invalid("that is not a time of day")
        }
        _ => Ok(spec),
    }
}

/// The first time after `now` the rule is due.
fn next_run(rule: &ScheduleRule, now: Millis) -> Option<Millis> {
    next_run_in(rule, now, &TimeZone::system())
}

fn next_run_in(rule: &ScheduleRule, now: Millis, zone: &TimeZone) -> Option<Millis> {
    match rule {
        ScheduleRule::Once { at } => (*at > now).then_some(*at),
        ScheduleRule::Every { minutes } => Some(now + i64::from(*minutes) * 60_000),
        ScheduleRule::Daily {
            hour,
            minute,
            weekdays,
        } => {
            let today = Timestamp::from_millisecond(now)
                .ok()?
                .to_zoned(zone.clone())
                .date();
            (0..=7).find_map(|ahead: i64| {
                let date = today.checked_add(ahead.days()).ok()?;
                let day = date.weekday().to_monday_one_offset() as u8;
                if !weekdays.is_empty() && !weekdays.contains(&day) {
                    return None;
                }
                let at = date
                    .at(*hour as i8, *minute as i8, 0, 0)
                    .to_zoned(zone.clone())
                    .ok()?
                    .timestamp()
                    .as_millisecond();
                (at > now).then_some(at)
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> Millis {
        text.parse::<Timestamp>().unwrap().as_millisecond()
    }

    #[test]
    fn the_next_time_of_each_rule() {
        let utc = TimeZone::UTC;
        // 2026-12-23 is a Wednesday.
        let now = at("2026-12-23T09:00:00Z");
        let daily = |hour, weekdays: &[u8]| ScheduleRule::Daily {
            hour,
            minute: 0,
            weekdays: weekdays.to_vec(),
        };
        let next = |rule| next_run_in(&rule, now, &utc);
        assert_eq!(next(daily(10, &[])), Some(at("2026-12-23T10:00:00Z")));
        // The time that is now is not due again until tomorrow.
        assert_eq!(next(daily(9, &[])), Some(at("2026-12-24T09:00:00Z")));
        assert_eq!(next(daily(8, &[3])), Some(at("2026-12-30T08:00:00Z")));
        assert_eq!(next(daily(8, &[1, 5])), Some(at("2026-12-25T08:00:00Z")));
        assert_eq!(
            next(ScheduleRule::Every { minutes: 30 }),
            Some(now + 1_800_000)
        );
        assert_eq!(next(ScheduleRule::Once { at: now }), None);
    }
}

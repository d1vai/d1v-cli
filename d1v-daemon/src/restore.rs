//! `sessions.rewind` with files: plans, records the intent, restores, logs.
//!
//! Order: the intent is stored, each file is journaled and then changed, the events
//! (`rewound` and what closes it when the conversation goes back too, then
//! `files_restored`) are appended in one transaction, the intent is removed. A daemon
//! that dies in between finishes the restore at its next start ([`Restorer::recover`]):
//! files already done are recognised by their content, the others are taken back unless
//! somebody changed them meanwhile. What a file needs is worked out in
//! `d1v_tools::restore`.

use std::path::PathBuf;

use d1v_core::{CoreError, RestoreIntent, Result, Services, TaskFilter, new_id};
use d1v_proto::{
    Event, EventBody, FileRestoreReport, SessionInfo, SessionsRewindPreviewResult,
    SessionsRewindResult,
};
use d1v_tools::restore::{self, Applied, Plan};

/// A session that may be rewound and its whole log (`Agent::check_rewind`).
type Checked = (SessionInfo, Vec<Event>);

pub struct Restorer {
    services: Services,
    trash: PathBuf,
}

impl Restorer {
    pub fn new(services: Services, trash: PathBuf) -> Self {
        Self { services, trash }
    }

    fn plan(&self, session: &SessionInfo, events: &[Event], through_seq: u64) -> Result<Plan> {
        let tasks = self.services.tasks.list(&TaskFilter {
            session_id: Some(session.id.clone()),
            include_finished: true,
            ..TaskFilter::default()
        })?;
        restore::plan(
            self.services.store.as_ref(),
            session,
            events,
            &tasks,
            through_seq,
        )
    }

    pub fn preview(
        &self,
        (session, events): Checked,
        through_seq: u64,
    ) -> Result<SessionsRewindPreviewResult> {
        Ok(SessionsRewindPreviewResult {
            through_seq,
            conversation: d1v_agent::rewind::anything_after(&events, through_seq),
            files: self.plan(&session, &events, through_seq)?.report,
        })
    }

    /// Called with the session's slot held, off the async workers.
    pub fn run(
        &self,
        (session, events): Checked,
        through_seq: u64,
        conversation: bool,
    ) -> Result<SessionsRewindResult> {
        if conversation && !d1v_agent::rewind::anything_after(&events, through_seq) {
            return Err(d1v_agent::rewind::nothing_after(through_seq));
        }
        let plan = self.plan(&session, &events, through_seq)?;
        if !conversation && plan.items.is_empty() {
            return Err(CoreError::Invalid(format!(
                "no file can be restored to how it was after {through_seq}"
            )));
        }
        let intent = RestoreIntent {
            id: new_id("restore"),
            session_id: session.id.clone(),
            through_seq,
            conversation,
            log_end: events.last().map_or(0, |event| event.seq),
            items: plan.items,
            report: plan.report,
        };
        self.services.store.begin_restore(&intent)?;
        self.finish(&session, &events, intent, false)
    }

    /// Does what `intent` says, from wherever it got to.
    fn finish(
        &self,
        session: &SessionInfo,
        events: &[Event],
        intent: RestoreIntent,
        resume: bool,
    ) -> Result<SessionsRewindResult> {
        let store = &self.services.store;
        let mut report = FileRestoreReport {
            files: Vec::new(),
            ..intent.report
        };
        for item in &intent.items {
            let applied = restore::apply(
                store.as_ref(),
                session,
                &intent.id,
                item,
                &self.trash,
                resume,
            );
            match applied {
                Applied::Done(file) => report.files.push(file),
                Applied::Nothing => {}
                Applied::Skipped(skip) => report.skipped.push(skip),
            }
        }
        report.skipped.sort_by(|a, b| a.path.cmp(&b.path));

        let main = vec!["main".to_string()];
        let mut bodies = Vec::new();
        if intent.conversation {
            bodies.push((
                main.clone(),
                EventBody::Rewound {
                    through_seq: intent.through_seq,
                },
            ));
            bodies.extend(d1v_agent::rewind::closing_events(
                events,
                intent.through_seq,
            ));
        }
        if !intent.conversation || !intent.items.is_empty() || !report.skipped.is_empty() {
            bodies.push((
                main,
                EventBody::FilesRestored {
                    restore_id: intent.id.clone(),
                    through_seq: intent.through_seq,
                    conversation: intent.conversation,
                    report: report.clone(),
                },
            ));
        }
        let appended = store.append_event_batch(&session.id, bodies)?;
        store.end_restore(&intent.id)?;
        for event in &appended {
            self.services.sink.event(event);
        }
        let event = appended
            .into_iter()
            .next()
            .ok_or_else(|| CoreError::Other("the restore wrote no event".into()))?;
        Ok(SessionsRewindResult {
            event,
            files: report,
        })
    }

    /// At startup: finishes the restores a previous run died in.
    pub fn recover(&self) {
        let open = match self.services.store.open_restores() {
            Ok(open) => open,
            Err(error) => {
                tracing::warn!(%error, "could not read the unfinished file restores");
                return;
            }
        };
        for intent in open {
            let id = intent.id.clone();
            if let Err(error) = self.recover_one(intent) {
                tracing::warn!(restore = %id, %error, "could not finish a file restore");
            }
        }
    }

    fn recover_one(&self, mut intent: RestoreIntent) -> Result<()> {
        let store = &self.services.store;
        let session = store.session(&intent.session_id)?;
        let events = store.events(&session.id, 0, 0)?;
        let since = events.iter().filter(|event| event.seq > intent.log_end);
        for event in since {
            match &event.body {
                // Only removing the intent was left.
                EventBody::FilesRestored { restore_id, .. } if *restore_id == intent.id => {
                    return store.end_restore(&intent.id);
                }
                // A `both` without any file writes no `files_restored` but is complete. And
                // when the session went on after a restore that could not be logged,
                // rewinding the conversation now would hide what came since.
                _ => intent.conversation = false,
            }
        }
        if !intent.conversation && intent.items.is_empty() {
            return store.end_restore(&intent.id);
        }
        self.finish(&session, &events, intent, true).map(|_| ())
    }
}

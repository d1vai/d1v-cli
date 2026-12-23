//! Decides when a session runs a turn: one turn at a time per session, started by a
//! message from the user or by a note in the inbox.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
};

use async_trait::async_trait;
use d1v_core::{CancellationToken, EventSink, SessionPatch, SessionWaker, Store};
use d1v_proto::{
    Event, EventBody, SessionState, SessionsRewindPreviewResult, SessionsRewindResult, TurnOutcome,
};

use crate::rpc::SessionControl;

/// Turns in a row that nobody at a keyboard asked for before a session is paused.
pub const MAX_UNATTENDED_TURNS: u32 = 8;

/// The part of the agent the runner needs. `d1v_agent::Agent` is the real one.
#[async_trait]
pub trait TurnEngine: Send + Sync {
    async fn run_turn(&self, session_id: &str, cancel: CancellationToken) -> TurnOutcome;
    fn live_text(&self, session_id: &str) -> String;
    /// The session was archived (sessions waiting for it to go idle are told).
    fn session_archived(&self, _session_id: &str) {}
    /// One-shot idle notice for `subscriber` when `target` next ends a turn.
    fn watch_idle(&self, _subscriber: &str, _target: &str) {}
    /// Compacts the session's history now. False when there was nothing to compact.
    async fn compact(
        &self,
        _session_id: &str,
        _cancel: CancellationToken,
    ) -> d1v_core::Result<bool> {
        Err(d1v_core::CoreError::Unavailable(
            "compaction is not supported here".into(),
        ))
    }
    /// Rewinds the session's conversation to just after event `through_seq`; returns
    /// the `rewound` event. Called with the session's slot held.
    fn rewind(&self, _session_id: &str, _through_seq: u64) -> d1v_core::Result<Event> {
        Err(d1v_core::CoreError::Unavailable(
            "rewinding is not supported here".into(),
        ))
    }
    /// [`SessionControl::rewind_files`], with the session's slot held.
    fn rewind_files(
        &self,
        _session_id: &str,
        _through_seq: u64,
        _conversation: bool,
    ) -> d1v_core::Result<SessionsRewindResult> {
        Err(d1v_core::CoreError::Unavailable(
            "restoring files is not supported here".into(),
        ))
    }
    fn rewind_preview(
        &self,
        _session_id: &str,
        _through_seq: u64,
    ) -> d1v_core::Result<SessionsRewindPreviewResult> {
        Err(d1v_core::CoreError::Unavailable(
            "restoring files is not supported here".into(),
        ))
    }
}

/// Work the runner triggers around turns (titles, git metadata). Must not block.
pub trait TurnHooks: Send + Sync {
    /// Called after a turn has ended and the session is idle again.
    fn turn_finished(&self, session_id: &str);
}

#[derive(Default)]
struct SessionSlot {
    running: Option<CancellationToken>,
    unattended: u32,
}

pub struct Runner {
    store: Arc<dyn Store>,
    sink: Arc<dyn EventSink>,
    engine: Arc<dyn TurnEngine>,
    hooks: Option<Arc<dyn TurnHooks>>,
    slots: Mutex<HashMap<String, SessionSlot>>,
    me: Weak<Runner>,
}

impl Runner {
    pub fn new(
        store: Arc<dyn Store>,
        sink: Arc<dyn EventSink>,
        engine: Arc<dyn TurnEngine>,
        hooks: Option<Arc<dyn TurnHooks>>,
    ) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            store,
            sink,
            engine,
            hooks,
            slots: Mutex::default(),
            me: me.clone(),
        })
    }

    /// Starts a turn unless one is running. `by_user` is true when a person sent the
    /// message; notes from tasks and other sessions pass false.
    fn start(&self, session_id: &str, by_user: bool) {
        let Ok(session) = self.store.session(session_id) else {
            return;
        };
        match session.state {
            SessionState::Archived => return,
            // Only the user resumes a session the daemon died under.
            SessionState::Interrupted if !by_user => return,
            _ => {}
        }
        let cancel = {
            let mut slots = self.slots.lock().unwrap();
            let slot = slots.entry(session_id.to_string()).or_default();
            if by_user {
                slot.unattended = 0;
            }
            if slot.running.is_some() {
                return;
            }
            if !by_user {
                if slot.unattended >= MAX_UNATTENDED_TURNS {
                    return;
                }
                slot.unattended += 1;
                if slot.unattended == MAX_UNATTENDED_TURNS {
                    drop(slots);
                    self.pause(session_id);
                    return;
                }
            }
            let cancel = CancellationToken::new();
            slot.running = Some(cancel.clone());
            cancel
        };
        let Some(me) = self.me.upgrade() else { return };
        let session_id = session_id.to_string();
        tokio::spawn(async move {
            let outcome = me.engine.run_turn(&session_id, cancel).await;
            if let Some(hooks) = &me.hooks {
                hooks.turn_finished(&session_id);
            }
            if let Some(slot) = me.slots.lock().unwrap().get_mut(&session_id) {
                slot.running = None;
            }
            // Do not advance the queue past a rejected model or failed login.
            if outcome == TurnOutcome::Failed {
                return;
            }
            // Messages queued during the turn start the next one.
            let pending = me.store.sessions_with_inbox().unwrap_or_default();
            if pending.contains(&session_id) {
                me.start(&session_id, false);
            }
        });
    }

    fn pause(&self, session_id: &str) {
        let message = format!(
            "Paused after {MAX_UNATTENDED_TURNS} turns in a row without a message from you. \
             Send a message to continue."
        );
        if let Ok(event) = self.store.append_event(
            session_id,
            &["main".to_string()],
            EventBody::Error { message },
        ) {
            self.sink.event(&event);
        }
    }

    /// At startup: sessions with something in their inbox that were idle continue.
    pub fn resume_pending(&self) {
        for session_id in self.store.sessions_with_inbox().unwrap_or_default() {
            self.start(&session_id, false);
        }
    }

    /// Stops every running turn, for shutdown.
    pub fn interrupt_all(&self) {
        for slot in self.slots.lock().unwrap().values() {
            if let Some(cancel) = &slot.running {
                cancel.cancel();
            }
        }
    }

    pub fn any_running(&self) -> bool {
        let slots = self.slots.lock().unwrap();
        slots.values().any(|slot| slot.running.is_some())
    }

    pub fn is_running(&self, session_id: &str) -> bool {
        self.slots
            .lock()
            .unwrap()
            .get(session_id)
            .is_some_and(|slot| slot.running.is_some())
    }
}

impl SessionControl for Runner {
    fn wake(&self, session_id: &str) {
        self.start(session_id, true);
    }

    fn interrupt(&self, session_id: &str) -> bool {
        let slots = self.slots.lock().unwrap();
        match slots.get(session_id).and_then(|slot| slot.running.as_ref()) {
            Some(cancel) => {
                cancel.cancel();
                true
            }
            None => {
                drop(slots);
                // A session left `Interrupted` or `Waiting` with no turn goes back to idle.
                if let Ok(session) = self.store.session(session_id)
                    && matches!(session.state, SessionState::Waiting | SessionState::Running)
                {
                    let patch = SessionPatch {
                        state: Some(SessionState::Idle),
                        ..SessionPatch::default()
                    };
                    if let Ok(session) = self.store.update_session(session_id, patch) {
                        self.sink.session_changed(&session);
                    }
                }
                false
            }
        }
    }

    fn live_text(&self, session_id: &str) -> String {
        self.engine.live_text(session_id)
    }

    fn archived(&self, session_id: &str) {
        self.engine.session_archived(session_id);
    }

    fn watch_idle(&self, subscriber: &str, target: &str) {
        self.engine.watch_idle(subscriber, target);
    }

    fn rewind(&self, session_id: &str, through_seq: u64) -> d1v_core::Result<Event> {
        self.rewind_session(session_id, through_seq)
    }

    fn rewind_files(
        &self,
        session_id: &str,
        through_seq: u64,
        conversation: bool,
    ) -> d1v_core::Result<SessionsRewindResult> {
        self.holding_slot(session_id, || {
            self.engine
                .rewind_files(session_id, through_seq, conversation)
        })
    }

    fn rewind_preview(
        &self,
        session_id: &str,
        through_seq: u64,
    ) -> d1v_core::Result<SessionsRewindPreviewResult> {
        if self.is_running(session_id) {
            return Err(mid_turn());
        }
        self.engine.rewind_preview(session_id, through_seq)
    }

    fn compact(&self, session_id: &str) -> crate::rpc::BoxFuture<d1v_core::Result<bool>> {
        let me = self.me.upgrade();
        let session_id = session_id.to_string();
        Box::pin(async move {
            let Some(me) = me else {
                return Err(d1v_core::CoreError::Unavailable(
                    "the daemon is stopping".into(),
                ));
            };
            // Holding the slot keeps turns from starting meanwhile; a message sent now
            // waits and starts a turn when the compaction is done.
            let cancel = {
                let mut slots = me.slots.lock().unwrap();
                let slot = slots.entry(session_id.clone()).or_default();
                let session = me.store.session(&session_id)?;
                if slot.running.is_some()
                    || matches!(session.state, SessionState::Running | SessionState::Waiting)
                {
                    return Err(d1v_core::CoreError::Conflict(
                        "the session is in the middle of a turn; compact it when the turn ends"
                            .into(),
                    ));
                }
                let cancel = CancellationToken::new();
                slot.running = Some(cancel.clone());
                cancel
            };
            let result = me.engine.compact(&session_id, cancel).await;
            if let Some(slot) = me.slots.lock().unwrap().get_mut(&session_id) {
                slot.running = None;
            }
            if me
                .store
                .sessions_with_inbox()
                .unwrap_or_default()
                .contains(&session_id)
            {
                me.start(&session_id, true);
            }
            result
        })
    }
}

impl Runner {
    /// `sessions.rewind`. Holds the session's slot like a turn, so no turn starts while
    /// the log is rewound; refused when a turn (or a compaction) has the slot. A message
    /// sent meanwhile waits and starts a turn right after.
    pub fn rewind_session(&self, session_id: &str, through_seq: u64) -> d1v_core::Result<Event> {
        self.holding_slot(session_id, || self.engine.rewind(session_id, through_seq))
    }

    fn holding_slot<T>(
        &self,
        session_id: &str,
        work: impl FnOnce() -> d1v_core::Result<T>,
    ) -> d1v_core::Result<T> {
        {
            let mut slots = self.slots.lock().unwrap();
            let slot = slots.entry(session_id.to_string()).or_default();
            if slot.running.is_some() {
                return Err(mid_turn());
            }
            slot.running = Some(CancellationToken::new());
        }
        let result = work();
        if let Some(slot) = self.slots.lock().unwrap().get_mut(session_id) {
            slot.running = None;
        }
        if self
            .store
            .sessions_with_inbox()
            .unwrap_or_default()
            .iter()
            .any(|id| id == session_id)
        {
            self.start(session_id, true);
        }
        result
    }
}

fn mid_turn() -> d1v_core::CoreError {
    d1v_core::CoreError::Conflict(
        "the session is in the middle of a turn; rewind it when the turn ends".into(),
    )
}

/// Wakes from tasks and other sessions: never from a person.
pub struct SystemWaker(pub Weak<Runner>);

impl SessionWaker for SystemWaker {
    fn wake(&self, session_id: &str) {
        if let Some(runner) = self.0.upgrade() {
            runner.start(session_id, false);
        }
    }
}

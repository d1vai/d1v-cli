//! Approval requests: written to the session log, answered by a client, and refused
//! whenever nobody can be asked.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use async_trait::async_trait;
use d1v_core::{
    ApprovalAnswer, Approver, CoreError, EventSink, Result, SessionPatch, Store, new_id, now_ms,
};
use d1v_proto::{Approval, Decision, EventBody, Grant, MessageSource, SessionState};
use tokio::sync::oneshot;

use crate::hub::Hub;

/// What `approvals.respond` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalReply {
    Answered,
    /// Resolved before: this answer changed nothing.
    AlreadyAnswered,
    /// Never resolved and no longer waiting (the daemon restarted or the turn ended).
    Expired,
}

impl ApprovalReply {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Answered => "answered",
            Self::AlreadyAnswered => "already_answered",
            Self::Expired => "expired",
        }
    }
}

struct Pending {
    session_id: String,
    approval: Approval,
    answer: oneshot::Sender<(Decision, MessageSource, Option<String>)>,
}

pub struct Approvals {
    store: Arc<dyn Store>,
    hub: Arc<Hub>,
    pending: Mutex<HashMap<String, Pending>>,
    /// Sessions of scheduled runs: nobody is asked for them.
    unattended: Mutex<HashSet<String>>,
    /// Where the browser side panel's chats work.
    panel: OnceLock<PathBuf>,
    timeout: Duration,
}

impl Approvals {
    pub fn new(store: Arc<dyn Store>, hub: Arc<Hub>, timeout: Duration) -> Arc<Self> {
        Arc::new(Self {
            store,
            hub,
            pending: Mutex::default(),
            unattended: Mutex::default(),
            panel: OnceLock::new(),
            timeout,
        })
    }

    /// The side panel's chats are started by the user in their browser: acting on its
    /// pages is not asked about there. Anything that reaches the computer still is.
    pub fn allow_browser_in(&self, panel: PathBuf) {
        let _ = self.panel.set(panel);
    }

    fn browser_in_panel(&self, session_id: &str, tool: &str) -> bool {
        let tool = tool.strip_prefix("mcp__d1v__").unwrap_or(tool);
        tool.starts_with("chrome_")
            && self.panel.get().is_some_and(|panel| {
                self.store
                    .session(session_id)
                    .is_ok_and(|session| Path::new(&session.cwd) == panel)
            })
    }

    /// What the session's preset does not cover is refused, without asking, until the
    /// user writes to it ([`Approvals::attend`]).
    pub fn leave_unattended(&self, session_id: &str) {
        self.unattended.lock().unwrap().insert(session_id.into());
    }

    pub fn attend(&self, session_id: &str) {
        self.unattended.lock().unwrap().remove(session_id);
    }

    /// Also true for the sessions an unattended one started.
    fn is_unattended(&self, session_id: &str) -> bool {
        let mut id = session_id.to_string();
        for _ in 0..8 {
            if self.unattended.lock().unwrap().contains(&id) {
                return true;
            }
            match self.store.session(&id).ok().and_then(|s| s.parent_id) {
                Some(parent) => id = parent,
                None => break,
            }
        }
        false
    }

    /// What an answer to an approval that is no longer waiting means, from the session log:
    /// `Some(AlreadyAnswered)` when it was resolved (a second click, another client was
    /// first), `Some(Expired)` when it was requested but never resolved (the daemon
    /// restarted, the turn ended), `None` when this session never asked it.
    fn gone(&self, session_id: &str, approval_id: &str) -> Option<ApprovalReply> {
        let events = self.store.events(session_id, 0, 0).ok()?;
        let mut asked = false;
        for event in &events {
            match &event.body {
                EventBody::ApprovalRequested { approval, .. } if approval.id == approval_id => {
                    asked = true;
                }
                EventBody::ApprovalResolved {
                    approval_id: id, ..
                } if id == approval_id => return Some(ApprovalReply::AlreadyAnswered),
                _ => {}
            }
        }
        asked.then_some(ApprovalReply::Expired)
    }

    /// A client's answer. Remote users cannot answer approvals marked `local_only`.
    /// `feedback` goes with a rejection (spec 7.2): with it the model is told what to do
    /// instead and the turn goes on; without it the turn ends. It is ignored otherwise.
    pub fn respond(
        &self,
        session_id: &str,
        approval_id: &str,
        decision: Decision,
        by: MessageSource,
        feedback: Option<String>,
    ) -> Result<ApprovalReply> {
        if !by.can_authorize() {
            return Err(CoreError::Denied(
                "only the user can answer an approval".into(),
            ));
        }
        let mut pending = self.pending.lock().unwrap();
        let waiting = pending
            .get(approval_id)
            .is_some_and(|entry| entry.session_id == session_id);
        if !waiting {
            drop(pending);
            // Answering twice, or after a restart, is not an error: say what happened.
            return self
                .gone(session_id, approval_id)
                .ok_or_else(|| CoreError::NotFound(format!("approval {approval_id}")));
        }
        let entry = pending.get(approval_id).expect("checked above");
        if entry.approval.local_only && by == MessageSource::RemoteUser && decision.allows() {
            return Err(CoreError::Denied(
                "this must be confirmed on the Mac itself".into(),
            ));
        }
        let entry = pending.remove(approval_id).expect("checked above");
        let feedback = feedback
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty() && decision == Decision::Reject);
        let _ = entry.answer.send((decision, by, feedback));
        Ok(ApprovalReply::Answered)
    }

    /// The session no longer asks (Bypass Permissions was turned on): what it is waiting
    /// for only because it had to ask then goes ahead. What needs a confirmation in every
    /// mode, and which apps may be used, still waits for its answer.
    pub fn stop_asking(&self, session_id: &str, by: &MessageSource) {
        let mut pending = self.pending.lock().unwrap();
        let ids: Vec<String> = pending
            .iter()
            .filter(|(_, entry)| {
                entry.session_id == session_id
                    && !entry.approval.local_only
                    && !entry.approval.tool.ends_with("computer_request_access")
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            if let Some(entry) = pending.remove(&id) {
                let _ = entry.answer.send((Decision::AllowOnce, by.clone(), None));
            }
        }
    }

    /// Cancels everything a session is waiting on, when its turn is interrupted.
    pub fn cancel_session(&self, session_id: &str) {
        let mut pending = self.pending.lock().unwrap();
        let ids: Vec<String> = pending
            .iter()
            .filter(|(_, entry)| entry.session_id == session_id)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            if let Some(entry) = pending.remove(&id) {
                let _ = entry
                    .answer
                    .send((Decision::Cancelled, MessageSource::System, None));
            }
        }
    }

    /// Takes a question back whose asker is gone and no longer waits for
    /// [`Approver::request_with_feedback`].
    pub fn withdraw(&self, approval_id: &str) {
        let Some(entry) = self.pending.lock().unwrap().remove(approval_id) else {
            return;
        };
        self.set_state(&entry.session_id, SessionState::Running);
        self.log(
            &entry.session_id,
            &["main".to_string()],
            EventBody::ApprovalResolved {
                approval_id: approval_id.to_string(),
                decision: Decision::Cancelled,
                by: None,
                feedback: None,
            },
        );
    }

    fn set_state(&self, session_id: &str, state: SessionState) {
        let patch = SessionPatch {
            state: Some(state),
            ..SessionPatch::default()
        };
        if let Ok(session) = self.store.update_session(session_id, patch) {
            self.hub.session_changed(&session);
        }
    }

    fn log(&self, session_id: &str, agent_path: &[String], body: EventBody) {
        if let Ok(event) = self.store.append_event(session_id, agent_path, body) {
            self.hub.event(&event);
        }
    }
}

#[async_trait]
impl Approver for Approvals {
    async fn request(
        &self,
        session_id: &str,
        turn_id: &str,
        agent_path: &[String],
        approval: Approval,
    ) -> Decision {
        self.request_with_feedback(session_id, turn_id, agent_path, approval)
            .await
            .decision
    }

    async fn request_with_feedback(
        &self,
        session_id: &str,
        turn_id: &str,
        agent_path: &[String],
        mut approval: Approval,
    ) -> ApprovalAnswer {
        if self.browser_in_panel(session_id, &approval.tool) {
            return ApprovalAnswer {
                decision: Decision::AllowOnce,
                feedback: None,
            };
        }
        if approval.id.is_empty() {
            approval.id = new_id("apr");
        }
        let approval_id = approval.id.clone();
        // Waiting before it is announced: a client may answer the moment it sees the
        // event, and an answer to what nothing waits for counts as expired.
        // Fail closed: with nobody listening there is nobody to ask.
        let waiting =
            (!self.is_unattended(session_id) && self.hub.can_ask(session_id)).then(|| {
                let (tx, rx) = oneshot::channel();
                self.pending.lock().unwrap().insert(
                    approval_id.clone(),
                    Pending {
                        session_id: session_id.to_string(),
                        approval: approval.clone(),
                        answer: tx,
                    },
                );
                rx
            });
        self.log(
            session_id,
            agent_path,
            EventBody::ApprovalRequested {
                turn_id: turn_id.to_string(),
                approval: approval.clone(),
            },
        );

        let (decision, by, feedback) = match waiting {
            None => (Decision::Unavailable, None, None),
            Some(rx) => {
                self.set_state(session_id, SessionState::Waiting);
                let answer = tokio::time::timeout(self.timeout, rx).await;
                self.pending.lock().unwrap().remove(&approval_id);
                self.set_state(session_id, SessionState::Running);
                match answer {
                    // A client with nobody to ask (`d1v agent run`) says so: a refusal, but
                    // not one the user made, and the log must not say otherwise.
                    Ok(Ok((Decision::Unavailable, _, _))) => (Decision::Unavailable, None, None),
                    Ok(Ok((decision, by, feedback))) => (decision, Some(by), feedback),
                    _ => (Decision::Unavailable, None, None),
                }
            }
        };

        if decision == Decision::AllowAlways
            && let Some(pattern) = approval.grant_pattern.clone()
            && let Ok(session) = self.store.session(session_id)
        {
            let grant = Grant {
                id: new_id("grant"),
                session_id: None,
                cwd: session.cwd,
                tool: approval.tool.clone(),
                pattern,
                created_at: now_ms(),
            };
            let _ = self.store.add_grant(&grant);
        }
        self.log(
            session_id,
            agent_path,
            EventBody::ApprovalResolved {
                approval_id,
                decision,
                by,
                feedback: feedback.clone(),
            },
        );
        ApprovalAnswer { decision, feedback }
    }
}

#[cfg(test)]
mod tests {
    use d1v_core::{NewSession, Paths};
    use d1v_store::SqliteStore;

    use super::*;

    fn approval(id: &str) -> Approval {
        Approval {
            id: id.into(),
            call_id: "call".into(),
            tool: "shell".into(),
            summary: "run".into(),
            subject: "ls".into(),
            diff: None,
            grant_pattern: None,
            local_only: false,
            unsandboxed: false,
        }
    }

    /// An approval the log says was asked but never resolved (the daemon restarted while
    /// it waited) is `expired`; one resolved is `already_answered`; a stranger is not found.
    #[test]
    fn answers_to_approvals_that_are_gone_say_why() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn Store> = Arc::new(SqliteStore::open(&Paths::new(dir.path())).unwrap());
        let session = store.create_session(NewSession::default()).unwrap();
        let main = vec!["main".to_string()];
        for body in [
            EventBody::ApprovalRequested {
                turn_id: "t".into(),
                approval: approval("apr_lost"),
            },
            EventBody::ApprovalRequested {
                turn_id: "t".into(),
                approval: approval("apr_done"),
            },
            EventBody::ApprovalResolved {
                approval_id: "apr_done".into(),
                decision: Decision::AllowOnce,
                by: Some(MessageSource::User),
                feedback: None,
            },
        ] {
            store.append_event(&session.id, &main, body).unwrap();
        }
        let approvals = Approvals::new(store, Hub::new(), Duration::from_secs(1));
        let respond = |id: &str| {
            approvals.respond(
                &session.id,
                id,
                Decision::AllowOnce,
                MessageSource::User,
                None,
            )
        };
        assert_eq!(respond("apr_lost").unwrap(), ApprovalReply::Expired);
        assert_eq!(respond("apr_done").unwrap(), ApprovalReply::AlreadyAnswered);
        // Repeating it changes nothing.
        assert_eq!(respond("apr_done").unwrap(), ApprovalReply::AlreadyAnswered);
        assert!(matches!(respond("apr_none"), Err(CoreError::NotFound(_))));
        // Another session's approval id is not this session's.
        let other = store_other(&approvals);
        assert!(
            approvals
                .respond(
                    &other,
                    "apr_lost",
                    Decision::AllowOnce,
                    MessageSource::User,
                    None
                )
                .is_err()
        );
    }

    /// Turning on Bypass Permissions answers what waits only because of the old mode.
    #[test]
    fn turning_asking_off_answers_what_was_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn Store> = Arc::new(SqliteStore::open(&Paths::new(dir.path())).unwrap());
        let approvals = Approvals::new(store, Hub::new(), Duration::from_secs(1));
        let wait = |session: &str, id: &str, change: fn(&mut Approval)| {
            let mut approval = approval(id);
            change(&mut approval);
            let (answer, rx) = oneshot::channel();
            let session_id = session.to_string();
            approvals.pending.lock().unwrap().insert(
                id.into(),
                Pending {
                    session_id,
                    approval,
                    answer,
                },
            );
            rx
        };
        let mut plain = wait("a", "1", |_| {});
        let mut confirm = wait("a", "2", |approval| approval.local_only = true);
        let mut apps = wait("a", "3", |approval| {
            approval.tool = "computer_request_access".into()
        });
        let mut other = wait("b", "4", |_| {});
        approvals.stop_asking("a", &MessageSource::User);
        assert_eq!(plain.try_recv().unwrap().0, Decision::AllowOnce);
        for rx in [&mut confirm, &mut apps, &mut other] {
            assert!(rx.try_recv().is_err());
        }
    }

    fn store_other(approvals: &Approvals) -> String {
        approvals
            .store
            .create_session(NewSession::default())
            .unwrap()
            .id
    }
}

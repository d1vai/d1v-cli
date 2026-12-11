//! Approval requests: written to the session log, answered by a client, and refused
//! whenever nobody can be asked.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use d1v_core::{
    ApprovalAnswer, Approver, CoreError, EventSink, Result, SessionPatch, Store, new_id, now_ms,
};
use d1v_proto::{Approval, Decision, EventBody, Grant, MessageSource, SessionState};
use tokio::sync::oneshot;

use crate::hub::Hub;

struct Pending {
    session_id: String,
    approval: Approval,
    answer: oneshot::Sender<(Decision, MessageSource, Option<String>)>,
}

pub struct Approvals {
    store: Arc<dyn Store>,
    hub: Arc<Hub>,
    pending: Mutex<HashMap<String, Pending>>,
    timeout: Duration,
}

impl Approvals {
    pub fn new(store: Arc<dyn Store>, hub: Arc<Hub>, timeout: Duration) -> Arc<Self> {
        Arc::new(Self {
            store,
            hub,
            pending: Mutex::default(),
            timeout,
        })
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
    ) -> Result<()> {
        if !by.can_authorize() {
            return Err(CoreError::Denied(
                "only the user can answer an approval".into(),
            ));
        }
        let mut pending = self.pending.lock().unwrap();
        let Some(entry) = pending.get(approval_id) else {
            return Err(CoreError::NotFound(format!("approval {approval_id}")));
        };
        if entry.session_id != session_id {
            return Err(CoreError::NotFound(format!("approval {approval_id}")));
        }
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
        Ok(())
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
        if approval.id.is_empty() {
            approval.id = new_id("apr");
        }
        let approval_id = approval.id.clone();
        self.log(
            session_id,
            agent_path,
            EventBody::ApprovalRequested {
                turn_id: turn_id.to_string(),
                approval: approval.clone(),
            },
        );

        // Fail closed: with nobody listening there is nobody to ask.
        let (decision, by, feedback) = if !self.hub.can_ask(session_id) {
            (Decision::Unavailable, None, None)
        } else {
            let (tx, rx) = oneshot::channel();
            self.pending.lock().unwrap().insert(
                approval_id.clone(),
                Pending {
                    session_id: session_id.to_string(),
                    approval: approval.clone(),
                    answer: tx,
                },
            );
            self.set_state(session_id, SessionState::Waiting);
            let answer = tokio::time::timeout(self.timeout, rx).await;
            self.pending.lock().unwrap().remove(&approval_id);
            self.set_state(session_id, SessionState::Running);
            match answer {
                Ok(Ok((decision, by, feedback))) => (decision, Some(by), feedback),
                _ => (Decision::Unavailable, None, None),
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

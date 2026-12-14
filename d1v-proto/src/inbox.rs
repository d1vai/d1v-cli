//! Messages waiting in a session's inbox: listed, cancelled and promoted by clients,
//! announced with `inbox.changed`. See "Pending messages" in
//! `docs/local-daemon/composer-protocol.md`. Every shape here is additive.

use serde::{Deserialize, Serialize};

use crate::{Attachment, Delivery, Mention, MessageSource, Millis, SessionId};

/// A message the session has not taken yet. Once a turn takes it, it leaves the
/// inbox and shows up as a `message` event instead.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InboxEntry {
    pub id: String,
    pub text: String,
    pub delivery: Delivery,
    pub source: MessageSource,
    pub created_at: Millis,
    /// As stored at send time (pictures and PDFs already copied); omitted when none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<Mention>,
}

/// `inbox.list` params are a `SessionRef`; the result is this, oldest first.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct InboxListResult {
    pub items: Vec<InboxEntry>,
}

/// `inbox.cancel` and `inbox.promote`. Both answer with the item ([`InboxEntry`]), and
/// `not_found` when a turn already took it (or it never existed).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InboxItemRef {
    pub session_id: SessionId,
    pub id: String,
}

/// `inbox.changed` notification: the session's whole pending list after a change
/// (an item was added, taken, cancelled or promoted). Sent to the clients that get the
/// session's events.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InboxChanged {
    pub session_id: SessionId,
    pub items: Vec<InboxEntry>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pending_items_on_the_wire() {
        let entry = InboxEntry {
            id: "inb_1".into(),
            text: "also check the docs".into(),
            delivery: Delivery::Queue,
            source: MessageSource::User,
            created_at: 5,
            attachments: Vec::new(),
            mentions: Vec::new(),
        };
        let changed = InboxChanged {
            session_id: "ses_1".into(),
            items: vec![entry.clone()],
        };
        assert_eq!(
            serde_json::to_value(&changed).unwrap(),
            json!({"session_id": "ses_1", "items": [{
                "id": "inb_1", "text": "also check the docs", "delivery": "queue",
                "source": {"kind": "user"}, "created_at": 5}]})
        );
        let back: InboxEntry = serde_json::from_value(json!({
            "id": "inb_1", "text": "also check the docs", "delivery": "queue",
            "source": {"kind": "user"}, "created_at": 5, "future_field": true}))
        .unwrap();
        assert_eq!(back, entry);
        let item: InboxItemRef =
            serde_json::from_value(json!({"session_id": "ses_1", "id": "inb_1"})).unwrap();
        assert_eq!(item.id, "inb_1");
    }
}

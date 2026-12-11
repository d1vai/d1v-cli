//! Interfaces between the parts of the d1v local daemon.
//!
//! This crate holds no behaviour: only the traits and plain types the other crates
//! agree on. `d1v-store` implements [`Store`]; `d1v-tasks` implements
//! [`TaskSupervisor`]; `d1v-tools` provides [`Tool`]s; `d1v-agent` implements
//! [`LlmClient`] and the turn loop; `d1v-daemon` implements [`EventSink`],
//! [`Approver`] and [`ExternalTools`] and wires everything into [`Services`].

pub mod error;
pub mod llm;
pub mod paths;
pub mod runtime;
pub mod store;
pub mod tool;

pub use error::{CoreError, Result};
pub use llm::*;
pub use paths::Paths;
pub use runtime::*;
pub use store::*;
pub use tool::*;

pub use d1v_proto as proto;
pub use tokio_util::sync::CancellationToken;

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> d1v_proto::Millis {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

/// A time-ordered unique id with a short prefix, such as `ses_0193…`.
pub fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::now_v7().simple())
}

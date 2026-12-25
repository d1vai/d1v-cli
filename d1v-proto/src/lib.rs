//! Wire protocol between the d1v local daemon (`d1vd`) and its clients.
//!
//! Transport: newline-delimited JSON-RPC 2.0 over a Unix socket, in both directions.
//! Every type here is plain data. Clients in other languages mirror these types; a
//! change to a serialized shape is a protocol change and must bump [`PROTOCOL_VERSION`].

pub mod composer;
pub mod event;
pub mod inbox;
pub mod mcp;
pub mod method;
pub mod remote;
pub mod rewind;
pub mod rpc;
pub mod schedule;
pub mod session;
pub mod task;

pub use composer::*;
pub use event::*;
pub use inbox::*;
pub use mcp::*;
pub use method::*;
pub use remote::*;
pub use rewind::*;
pub use rpc::*;
pub use schedule::*;
pub use session::*;
pub use task::*;

/// Bumped on any incompatible change. Exchanged in `hello`.
pub const PROTOCOL_VERSION: u32 = 1;

/// Milliseconds since the Unix epoch.
pub type Millis = i64;

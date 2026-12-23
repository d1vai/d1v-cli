//! Lets d1v agents use the user's own Chrome through the D1V extension.
//!
//! Chrome starts `d1v daemon chrome-bridge` or `d1vd --chrome-bridge` as a native
//! messaging host when the extension connects. The bridge registers the `chrome_*` tools with the local
//! daemon as the `chrome` capability provider and forwards each call to the
//! extension. See `README.md` for the threat model and install steps.

pub mod bridge;
pub mod extension;
pub mod framing;
pub mod host;
pub mod manifest;
pub mod protocol;
pub mod tools;

pub use bridge::{BridgeConfig, run, run_stdio};

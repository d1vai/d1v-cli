//! Thin wrappers over the OS: stopping a task's process tree, liveness checks, and the
//! process-information calls the resource sampler uses. Every `unsafe` block of the
//! crate lives under this module. A task is identified by its leader's pid (`pgid`):
//! on Unix that is its process group; on Windows the job object it was started in.

/// How to stop a task's processes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// Ask politely: SIGTERM, or Ctrl+Break on Windows.
    Term,
    /// Make sure: SIGKILL, or `TerminateJobObject`.
    Kill,
}

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

//! What the daemon process needs from the OS: one instance per root, and the requests
//! to stop. Unix: `flock` and SIGINT / SIGTERM. Windows: an exclusive lock file and
//! Ctrl+C, Ctrl+Break, console close, logoff and shutdown, plus a named event for a
//! daemon started without a console (`d1vd --stop`).

use std::{fs::File, io, path::Path};

use d1v_core::Paths;

/// Opens `path` and holds it exclusively for the life of the process. `Ok(None)` when
/// another process holds it.
pub fn lock_exclusive(path: &Path) -> io::Result<Option<File>> {
    imp::lock_exclusive(path)
}

/// Makes the process stoppable however it was started.
pub fn prepare_process() {
    imp::prepare_process();
}

/// Waits for a request to stop. Created before the daemon listens, so a stop request
/// that arrives as soon as the endpoint exists is not lost.
pub struct StopRequests(imp::StopRequests);

impl StopRequests {
    pub fn new(paths: &Paths) -> anyhow::Result<Self> {
        Ok(Self(imp::StopRequests::new(paths)?))
    }

    pub async fn wait(&mut self) {
        self.0.wait().await;
    }
}

#[cfg(unix)]
mod imp {
    use std::{fs::File, io, os::fd::AsRawFd, path::Path};

    use d1v_core::Paths;
    use tokio::signal::unix::{Signal, SignalKind, signal};

    pub fn lock_exclusive(path: &Path) -> io::Result<Option<File>> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        // SAFETY: `file` is an open descriptor owned by this function for the whole call.
        let locked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
        Ok(locked.then_some(file))
    }

    /// A process keeps the signal mask of the thread that started it. The macOS app
    /// starts the daemon from a GCD thread, which blocks most signals, so SIGTERM and
    /// SIGINT would stay pending forever and nothing could stop the daemon short of
    /// SIGKILL. `run` executes on the main thread; unblocking them there is enough for
    /// the kernel to deliver them.
    pub fn prepare_process() {
        // SAFETY: plain libc calls on a local, initialized sigset.
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
                libc::sigaddset(&mut set, signal);
            }
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
        }
    }

    pub struct StopRequests {
        terminate: Signal,
    }

    impl StopRequests {
        pub fn new(_paths: &Paths) -> anyhow::Result<Self> {
            Ok(Self {
                terminate: signal(SignalKind::terminate())?,
            })
        }

        pub async fn wait(&mut self) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = self.terminate.recv() => {}
            }
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::{fs::File, io, os::windows::fs::OpenOptionsExt, path::Path};

    use d1v_core::{Paths, ipc::StopSignal};
    use tokio::signal::windows::{
        CtrlBreak, CtrlC, CtrlClose, CtrlLogoff, CtrlShutdown, ctrl_break, ctrl_c, ctrl_close,
        ctrl_logoff, ctrl_shutdown,
    };

    /// `ERROR_SHARING_VIOLATION` / `ERROR_LOCK_VIOLATION`.
    const IN_USE: [i32; 2] = [32, 33];

    pub fn lock_exclusive(path: &Path) -> io::Result<Option<File>> {
        // No sharing at all: a second open, by any process, fails until we exit.
        match std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .share_mode(0)
            .open(path)
        {
            Ok(file) => Ok(Some(file)),
            Err(error)
                if error
                    .raw_os_error()
                    .is_some_and(|code| IN_USE.contains(&code)) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    pub fn prepare_process() {}

    /// The console events are optional: a process with no console may not get a
    /// handler registered, and still stops through the event.
    pub struct StopRequests {
        event: StopSignal,
        c: Option<CtrlC>,
        brk: Option<CtrlBreak>,
        close: Option<CtrlClose>,
        logoff: Option<CtrlLogoff>,
        shutdown: Option<CtrlShutdown>,
    }

    impl StopRequests {
        pub fn new(paths: &Paths) -> anyhow::Result<Self> {
            Ok(Self {
                event: StopSignal::create(&paths.stop_event())?,
                c: ctrl_c().ok(),
                brk: ctrl_break().ok(),
                close: ctrl_close().ok(),
                logoff: ctrl_logoff().ok(),
                shutdown: ctrl_shutdown().ok(),
            })
        }

        /// Console close, logoff and shutdown give a handler a few seconds before the
        /// system ends the process: enough to stop turns and the pipe. Tasks die with
        /// the daemon's job objects either way.
        pub async fn wait(&mut self) {
            macro_rules! or_never {
                ($listener:expr) => {
                    async {
                        match $listener {
                            Some(listener) => {
                                listener.recv().await;
                            }
                            None => std::future::pending::<()>().await,
                        }
                    }
                };
            }
            let Self {
                event,
                c,
                brk,
                close,
                logoff,
                shutdown,
            } = self;
            tokio::select! {
                _ = event.wait() => tracing::info!("stop requested"),
                _ = or_never!(c.as_mut()) => tracing::info!("Ctrl+C"),
                _ = or_never!(brk.as_mut()) => tracing::info!("Ctrl+Break"),
                _ = or_never!(close.as_mut()) => tracing::info!("console closed"),
                _ = or_never!(logoff.as_mut()) => tracing::info!("user logging off"),
                _ = or_never!(shutdown.as_mut()) => tracing::info!("system shutting down"),
            }
        }
    }
}

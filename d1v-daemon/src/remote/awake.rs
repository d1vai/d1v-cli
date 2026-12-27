//! Windows: keeps the computer from sleeping on its own while this value lives and it is on
//! mains power (macOS uses `caffeinate -s` for the same).

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::Duration;

use windows_sys::Win32::System::Power::{
    ES_CONTINUOUS, ES_SYSTEM_REQUIRED, GetSystemPowerStatus, SYSTEM_POWER_STATUS,
    SetThreadExecutionState,
};

/// How soon plugging in or unplugging takes effect.
const POWER_CHECK: Duration = Duration::from_secs(30);

/// Dropping it lets the computer sleep again.
pub(super) struct KeepAwake(#[allow(dead_code)] Sender<()>);

impl KeepAwake {
    pub(super) fn start() -> std::io::Result<Self> {
        let (stop, stopped) = std::sync::mpsc::channel();
        // The execution state belongs to the thread that set it, so one thread holds it.
        std::thread::Builder::new()
            .name("keep-awake".into())
            .spawn(move || hold(&stopped))?;
        Ok(Self(stop))
    }
}

fn hold(stopped: &Receiver<()>) {
    loop {
        set(if on_battery() {
            ES_CONTINUOUS
        } else {
            ES_CONTINUOUS | ES_SYSTEM_REQUIRED
        });
        if !matches!(
            stopped.recv_timeout(POWER_CHECK),
            Err(RecvTimeoutError::Timeout)
        ) {
            break;
        }
    }
    set(ES_CONTINUOUS);
}

fn set(state: u32) {
    // SAFETY: takes flags only and changes the calling thread's execution state.
    if unsafe { SetThreadExecutionState(state) } == 0 {
        tracing::warn!("could not change the sleep setting");
    }
}

/// False when Windows cannot say: a desktop without a battery is on mains power.
fn on_battery() -> bool {
    // SAFETY: a plain struct the call fills in.
    let mut status: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
    // SAFETY: `status` is valid for writes.
    unsafe { GetSystemPowerStatus(&mut status) != 0 && status.ACLineStatus == 0 }
}

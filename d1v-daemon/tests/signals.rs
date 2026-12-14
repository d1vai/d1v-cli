//! d1vd stops on SIGTERM even when started with it blocked, as the macOS app does from a
//! GCD thread.

use std::{
    os::unix::process::CommandExt,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[test]
fn d1vd_stops_on_sigterm_when_started_with_it_blocked() {
    let root = tempfile::Builder::new()
        .prefix("d1v-sig")
        .tempdir_in("/tmp")
        .unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_d1vd"));
    command
        .env("D1V_LOCAL_HOME", root.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: only async-signal-safe libc calls between fork and exec.
    unsafe {
        command.pre_exec(|| {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGTERM);
            libc::sigaddset(&mut set, libc::SIGINT);
            libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();

    let socket = root.path().join("run/d1vd.sock");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !socket.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(socket.exists(), "d1vd did not start");

    // SAFETY: kill with a pid we own.
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "d1vd exited with {status}");
            break;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("d1vd ignored SIGTERM");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!socket.exists(), "the socket is removed on shutdown");
}

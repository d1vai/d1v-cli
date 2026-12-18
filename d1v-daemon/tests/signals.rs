//! d1vd stops on SIGTERM even when started with it blocked, as the macOS app does from a
//! GCD thread. On Windows: started with no console at all, as the app starts it, it
//! stops through `d1vd --stop`.

#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::{
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[cfg(unix)]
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

#[cfg(windows)]
#[test]
fn d1vd_stops_when_asked_while_running_without_a_console() {
    use std::os::windows::process::CommandExt;
    /// DETACHED_PROCESS: no console at all; no handler can see a Ctrl event.
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    let root = tempfile::tempdir().unwrap();
    let bin = env!("CARGO_BIN_EXE_d1vd");
    let endpoint = Command::new(bin)
        .arg("--print-endpoint")
        .env("D1V_LOCAL_HOME", root.path())
        .output()
        .unwrap();
    let endpoint = std::path::PathBuf::from(String::from_utf8(endpoint.stdout).unwrap().trim());
    assert!(endpoint.to_string_lossy().starts_with(r"\\.\pipe\d1vd-"));
    assert_eq!(
        endpoint,
        d1v_core::Paths::new(root.path()).endpoint(),
        "the binary and the library agree"
    );

    let mut child = Command::new(bin)
        .env("D1V_LOCAL_HOME", root.path())
        .creation_flags(DETACHED_PROCESS)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !d1v_daemon::ipc::endpoint_exists(&endpoint) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        d1v_daemon::ipc::endpoint_exists(&endpoint),
        "d1vd did not start"
    );

    // A second daemon on the same root fails cleanly.
    let second = Command::new(bin)
        .env("D1V_LOCAL_HOME", root.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!second.status.success());
    assert!(
        String::from_utf8_lossy(&second.stderr).contains("already running"),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );

    let stop = Command::new(bin)
        .arg("--stop")
        .env("D1V_LOCAL_HOME", root.path())
        .output()
        .unwrap();
    assert!(
        stop.status.success(),
        "{}",
        String::from_utf8_lossy(&stop.stderr)
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "d1vd exited with {status}");
            break;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("d1vd ignored the stop request");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !d1v_daemon::ipc::endpoint_exists(&endpoint),
        "the pipe is gone"
    );
    // Nothing is listening any more.
    let again = Command::new(bin)
        .arg("--stop")
        .env("D1V_LOCAL_HOME", root.path())
        .output()
        .unwrap();
    assert!(!again.status.success());
}

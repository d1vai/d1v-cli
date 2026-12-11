//! Thin wrappers over the OS: signals, liveness checks and `ps`.

use std::time::Duration;

use tokio::process::Command;

/// How long any helper command (`ps`, `lsof`) may take before it is abandoned.
const HELPER_TIMEOUT: Duration = Duration::from_secs(5);

/// Sends `signal` to every process in group `pgid`. Returns false when no such group
/// exists (or the call failed for another reason).
pub fn kill_group(pgid: i32, signal: i32) -> bool {
    if pgid <= 1 {
        // Never signal "every process" (-1) or our own group (0).
        return false;
    }
    // SAFETY: kill(2) takes plain integers and has no memory-safety preconditions.
    unsafe { libc::kill(-pgid, signal) == 0 }
}

/// True while at least one process (zombies included) is in group `pgid`.
pub fn group_alive(pgid: i32) -> bool {
    if pgid <= 1 {
        return false;
    }
    // SAFETY: kill(2) with signal 0 only checks for existence and permission.
    let rc = unsafe { libc::kill(-pgid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// True while process `pid` exists (it may belong to another user).
pub fn pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: kill(2) with signal 0 only checks for existence and permission.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Runs a helper command and returns its exit code and stdout, or `None` when it
/// could not run, was killed, or took too long.
pub async fn run_helper(program: &str, args: &[&str]) -> Option<(i32, String)> {
    let output = Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(HELPER_TIMEOUT, output)
        .await
        .ok()?
        .ok()?;
    let code = output.status.code()?;
    Some((code, String::from_utf8_lossy(&output.stdout).into_owned()))
}

/// Start time of `pid` as `ps` prints it, and whether the process is a zombie.
pub async fn process_start(pid: i32) -> Option<(String, bool)> {
    let pid = pid.to_string();
    match run_helper("ps", &["-o", "stat=,lstart=", "-p", &pid]).await? {
        (0, out) => parse_stat_lstart(&out),
        _ => None,
    }
}

/// Parses one line of `ps -o stat=,lstart=`: `"Ss   Fri Dec 11 09:19:00 2026"`.
pub fn parse_stat_lstart(out: &str) -> Option<(String, bool)> {
    let line = out.lines().find(|line| !line.trim().is_empty())?.trim();
    let (stat, lstart) = line.split_once(char::is_whitespace)?;
    let token = lstart.split_whitespace().collect::<Vec<_>>().join(" ");
    if token.is_empty() {
        return None;
    }
    Some((token, stat.starts_with('Z')))
}

/// True when `pid` is alive, not a zombie, and (when known) started at `token`.
pub async fn same_process_alive(pid: i32, token: Option<&str>) -> bool {
    if !pid_alive(pid) {
        return false;
    }
    match process_start(pid).await {
        Some((now, zombie)) => !zombie && token.is_none_or(|token| token == now),
        // `ps` could not tell; trust kill(2) unless we have a token to compare.
        None => token.is_none(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stat_and_start() {
        assert_eq!(
            parse_stat_lstart("Ss   Fri Dec 11 09:19:00 2026\n"),
            Some(("Fri Dec 11 09:19:00 2026".to_string(), false))
        );
        assert_eq!(
            parse_stat_lstart("Z+ Thu Dec  3 01:02:03 2026"),
            Some(("Thu Dec 3 01:02:03 2026".to_string(), true))
        );
        assert_eq!(parse_stat_lstart(""), None);
        assert_eq!(parse_stat_lstart("S"), None);
    }
}

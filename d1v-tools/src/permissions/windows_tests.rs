//! Windows rules: drive letters, system folders, AppData, reserved names, Git Bash
//! paths and case-insensitive comparison. Like `tests.rs`, the home does not exist, so
//! every check is lexical.

use std::path::{Path, PathBuf};

use d1v_proto::PermissionPreset::{self, AcceptEdits, FullAccess};

use super::*;

fn home() -> PathBuf {
    PathBuf::from(r"C:\Users\d1v-perm-test")
}

fn cwd() -> PathBuf {
    home().join("proj")
}

fn run(preset: PermissionPreset, action: Action<'_>) -> Verdict {
    let tool = match action {
        Action::Shell { .. } => "shell",
        Action::Read(_) => "read",
        _ => "write",
    };
    evaluate(&Request {
        preset,
        tool,
        action,
        cwd: &cwd(),
        home: &home(),
        grants: &[],
    })
}

fn kind(verdict: &Verdict) -> &'static str {
    match verdict {
        Verdict::Allow => "allow",
        Verdict::Ask { .. } => "ask",
        Verdict::Deny { .. } => "deny",
    }
}

#[test]
fn drive_roots_home_and_appdata_are_never_deleted() {
    for path in [
        r"C:\",
        r"C:\Users\d1v-perm-test",
        r"C:\Users\d1v-perm-test\AppData",
        r"c:\users\D1V-PERM-TEST\appdata\local",
    ] {
        let verdict = run(FullAccess, Action::Delete(Path::new(path)));
        assert_eq!(kind(&verdict), "deny", "{path}: {verdict:?}");
    }
}

#[test]
fn system_folders_are_write_protected() {
    let windir = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let target = PathBuf::from(windir).join(r"System32\evil.dll");
    let verdict = run(FullAccess, Action::Write(&target));
    assert_eq!(kind(&verdict), "deny", "{verdict:?}");
    let daemon = home().join(r"AppData\Local\ai.d1v\local\models.json");
    assert_eq!(kind(&run(FullAccess, Action::Write(&daemon))), "deny");
}

#[test]
fn reserved_device_names_are_refused() {
    for name in ["CON", "nul.txt", "com1", "LPT9.log"] {
        let target = cwd().join(name);
        let verdict = run(FullAccess, Action::Write(&target));
        assert_eq!(kind(&verdict), "deny", "{name}: {verdict:?}");
    }
    assert_eq!(
        kind(&run(AcceptEdits, Action::Write(&cwd().join("console.txt")))),
        "allow"
    );
}

#[test]
fn paths_compare_without_case() {
    let target = PathBuf::from(r"c:\USERS\D1V-Perm-Test\PROJ\src\main.rs");
    assert_eq!(kind(&run(AcceptEdits, Action::Write(&target))), "allow");
}

#[test]
fn credential_folders_count_as_secrets() {
    let target = home().join(r"AppData\Roaming\Microsoft\Credentials\blob");
    let verdict = run(FullAccess, Action::Read(&target));
    assert_eq!(kind(&verdict), "ask", "{verdict:?}");
}

#[test]
fn git_bash_paths_are_read_as_windows_paths() {
    // `/c/Users/...` is the home folder; deleting it is refused like `rm -rf ~`.
    let verdict = run(
        FullAccess,
        Action::Shell {
            command: "rm -rf /c/Users/d1v-perm-test",
            workdir: &cwd(),
        },
    );
    assert_eq!(kind(&verdict), "deny", "{verdict:?}");
}

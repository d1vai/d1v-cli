//! The macOS Seatbelt write fence for shell commands (spec 7.2, DSH's profile).
//!
//! The profile restricts file writes only: reads, network and process execution stay
//! allowed, so ordinary toolchains keep working.

use std::path::{Path, PathBuf};

use crate::fsx;

pub const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// Quotes a string for SBPL.
fn sbpl_string(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Quotes a string for a POSIX shell.
pub fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Temporary directories every command may write to.
fn temp_roots() -> Vec<PathBuf> {
    vec![
        PathBuf::from("/tmp"),
        std::env::temp_dir(),
        PathBuf::from("/var/folders"),
    ]
}

/// Canonical, de-duplicated roots.
fn canonical(roots: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for root in roots {
        let resolved = fsx::resolve(&root, Path::new("/"));
        for candidate in [root, resolved] {
            if candidate.is_absolute() && !out.contains(&candidate) {
                out.push(candidate);
            }
        }
    }
    out
}

/// The Seatbelt profile that allows writes only under `writable` (plus the devices
/// commands write to). An empty list allows no file writes but those devices.
pub fn seatbelt_profile(writable: &[PathBuf]) -> String {
    let mut forms = vec![
        "(version 1)".to_string(),
        "(allow default)".to_string(),
        "(deny file-write*)".to_string(),
        format!(
            "(allow file-write* (literal {}) (literal {}) (literal {}) (literal {}) (regex #\"^/dev/fd/\") (regex #\"^/dev/ttys\"))",
            sbpl_string("/dev/null"),
            sbpl_string("/dev/tty"),
            sbpl_string("/dev/stdout"),
            sbpl_string("/dev/stderr")
        ),
    ];
    let roots = canonical(writable.iter().cloned());
    if !roots.is_empty() {
        forms.push(format!(
            "(allow file-write* {})",
            roots
                .iter()
                .map(|root| format!("(subpath {})", sbpl_string(&fsx::display(root))))
                .collect::<Vec<_>>()
                .join(" ")
        ));
    }
    forms.join(" ")
}

fn inner_shell() -> &'static str {
    if Path::new("/bin/zsh").exists() {
        "/bin/zsh"
    } else {
        "/bin/sh"
    }
}

fn wrap(command: &str, writable: Vec<PathBuf>) -> String {
    let profile = seatbelt_profile(&writable);
    format!(
        "exec {SANDBOX_EXEC} -p {} {} -c {}",
        shell_quote(&profile),
        inner_shell(),
        shell_quote(command)
    )
}

/// `command` as a shell command line that runs it under Seatbelt, able to write only
/// under `cwd`, `extra_writable` and the temporary directories.
pub fn sandboxed_command(command: &str, cwd: &Path, extra_writable: &[PathBuf]) -> String {
    let mut writable = vec![cwd.to_path_buf()];
    writable.extend(extra_writable.iter().cloned());
    writable.extend(temp_roots());
    wrap(command, writable)
}

/// `command` under Seatbelt with no file writes except the temporary directories.
pub fn sandboxed_read_only_command(command: &str) -> String {
    wrap(command, temp_roots())
}

/// True when this system can run the sandbox.
pub fn available() -> bool {
    cfg!(target_os = "macos") && Path::new(SANDBOX_EXEC).exists()
}

/// Recognises a write the sandbox refused, in a command's output.
pub fn denied_in(output: &str) -> bool {
    output.contains("Operation not permitted")
}

/// Recognises the sandbox runner itself failing.
pub fn runner_failed(output: &str) -> bool {
    output.starts_with("sandbox-exec: ") || output.contains("\nsandbox-exec: ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_shape() {
        let profile = seatbelt_profile(&[PathBuf::from("/nonexistent/a \"b\"")]);
        assert!(profile.starts_with("(version 1) (allow default) (deny file-write*)"));
        assert!(profile.contains("(subpath \"/nonexistent/a \\\"b\\\"\")"));
        let empty = seatbelt_profile(&[]);
        assert!(!empty.contains("subpath"));
    }

    #[test]
    fn quoting_survives_single_quotes() {
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sandboxed_touch_is_fenced_to_cwd() {
        use std::process::Command;
        if !available() {
            return;
        }
        // Outside $TMPDIR, which the profile always allows.
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/d1v-tools-test");
        std::fs::create_dir_all(&base).unwrap();
        let root = tempfile::tempdir_in(&base).unwrap();
        let cwd = root.path().join("project");
        let outside = root.path().join("outside");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let run = |command: String| {
            Command::new("/bin/sh")
                .arg("-c")
                .arg(command)
                .current_dir(&cwd)
                .output()
                .unwrap()
        };

        let inside = run(sandboxed_command("touch inside.txt", &cwd, &[]));
        assert!(inside.status.success(), "{inside:?}");
        assert!(cwd.join("inside.txt").exists());

        let target = outside.join("escape.txt");
        let escaped = run(sandboxed_command(
            &format!("touch {}", shell_quote(&fsx::display(&target))),
            &cwd,
            &[],
        ));
        assert!(!escaped.status.success());
        assert!(!target.exists());
        assert!(denied_in(&String::from_utf8_lossy(&escaped.stderr)));

        let read_only = run(sandboxed_read_only_command("touch again.txt"));
        assert!(!read_only.status.success());
        assert!(!cwd.join("again.txt").exists());

        // Reads stay allowed.
        let read = run(sandboxed_read_only_command("cat inside.txt && echo ok"));
        assert!(read.status.success(), "{read:?}");
    }
}

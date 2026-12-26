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

/// Temporary directories a `workspace-write` command may write to: `/tmp` and the
/// daemon's own temporary directory (DSH: canonical `/tmp` and `os.tmpdir()`).
fn temp_roots() -> Vec<PathBuf> {
    vec![PathBuf::from("/tmp"), std::env::temp_dir()]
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

/// DSH's Seatbelt profile: writes allowed only under `writable` and to `/dev/null`.
/// An empty list (`read-only`) allows no file writes but `/dev/null`. Writing to an
/// already open descriptor (stdout, stderr, a pipe) is not a file write and stays
/// allowed.
pub fn seatbelt_profile(writable: &[PathBuf]) -> String {
    let mut forms = vec![
        "(version 1)".to_string(),
        "(allow default)".to_string(),
        "(deny file-write*)".to_string(),
        format!("(allow file-write* (literal {}))", sbpl_string("/dev/null")),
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
    wrap_in(&seatbelt_profile(&writable), command)
}

fn wrap_in(profile: &str, command: &str) -> String {
    format!(
        "exec {SANDBOX_EXEC} -p {} {} -c {}",
        shell_quote(profile),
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

/// `command` under Seatbelt with no file writes at all but `/dev/null` (DSH
/// `read-only`: the first four forms of the profile only).
pub fn sandboxed_read_only_command(command: &str) -> String {
    wrap(command, Vec::new())
}

/// [`sandboxed_read_only_command`] without the network, other programs' events or signals to
/// them: for commands that run without being asked about.
pub fn looking_command(command: &str) -> String {
    let profile = format!(
        "{} (deny network*) (deny appleevent-send) (deny signal (target others))",
        seatbelt_profile(&[])
    );
    wrap_in(&profile, command)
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

    // The profile is a macOS Seatbelt profile built from Unix paths.
    #[cfg(unix)]
    #[test]
    fn profile_shape() {
        let profile = seatbelt_profile(&[PathBuf::from("/nonexistent/a \"b\"")]);
        assert!(profile.starts_with("(version 1) (allow default) (deny file-write*)"));
        assert!(profile.contains("(subpath \"/nonexistent/a \\\"b\\\"\")"));
        // DSH read-only: exactly the first four forms, `/dev/null` the only device.
        assert_eq!(
            seatbelt_profile(&[]),
            "(version 1) (allow default) (deny file-write*) (allow file-write* (literal \"/dev/null\"))"
        );
        // workspace-write: the workspace and the temporary roots, nothing broader.
        let line = sandboxed_command("true", Path::new("/nonexistent/ws"), &[]);
        assert!(line.contains("(subpath \"/nonexistent/ws\")"), "{line}");
        assert!(line.contains("(subpath \"/tmp\")"), "{line}");
        assert!(!line.contains("\"/var/folders\""), "{line}");
        assert!(
            !line.contains("/dev/tty") && !line.contains("/dev/fd"),
            "{line}"
        );
        assert!(!sandboxed_read_only_command("true").contains("subpath"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_looking_command_reads_and_reaches_nothing_else() {
        if !available() {
            return;
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.txt"), "hello").unwrap();
        let run = |command: &str| {
            std::process::Command::new("/bin/sh")
                .args(["-c", &looking_command(command)])
                .current_dir(root.path())
                .output()
                .unwrap()
        };
        let read = run("cat a.txt | head -1");
        assert_eq!(String::from_utf8_lossy(&read.stdout), "hello", "{read:?}");
        assert!(!run("touch b.txt").status.success());
        assert!(!root.path().join("b.txt").exists());
        let reach = format!("/usr/bin/nc -z 127.0.0.1 {port}");
        let plain = std::process::Command::new("/bin/sh")
            .args(["-c", &reach])
            .status();
        assert!(plain.unwrap().success());
        assert!(!run(&reach).status.success());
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
        // Read-only allows no temporary files either; `/dev/null` and stderr still work.
        let temp = tempfile::NamedTempFile::new().unwrap();
        let in_temp = run(sandboxed_read_only_command(&format!(
            "echo x > {}",
            shell_quote(&fsx::display(temp.path()))
        )));
        assert!(!in_temp.status.success(), "{in_temp:?}");
        let quiet = run(sandboxed_read_only_command(
            "echo x > /dev/null; echo y >&2",
        ));
        assert!(quiet.status.success(), "{quiet:?}");

        // Reads stay allowed.
        let read = run(sandboxed_read_only_command("cat inside.txt && echo ok"));
        assert!(read.status.success(), "{read:?}");
    }
}

//! Starting a task's process on Windows. There is no `/bin/sh` wrapper: the daemon
//! is the parent of every task (they cannot outlive it), so it records the exit status
//! itself and, for `split_stderr`, copies the two pipes into `stdout.log`,
//! `stderr.log` and the combined `output.log`.
//!
//! How the command reaches the shell, by [`ShellKind`]:
//! - POSIX (Git Bash): `bash.exe <task_dir>/command.sh`. The MSYS runtime re-parses a
//!   command line with its own quoting and globbing, so the command goes in the file
//!   the supervisor already writes rather than in an argument.
//! - PowerShell: `-Command <script>`, one argument quoted the way .NET parses it, the
//!   script being the command plus a line that turns the last statement's outcome into
//!   the exit code (a native program's own code, else 0 or 1).
//! - cmd: `/d /s /c "<command>"` passed verbatim (`raw_arg`), since cmd.exe does not
//!   follow the MSVC quoting rules.

use std::{
    fs::File,
    io::Write,
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex},
};

use d1v_core::{ShellKind, shell::Shell};
use d1v_proto::TaskSpec;
use tokio::{io::AsyncReadExt, process::Command, task::JoinHandle};

use crate::{SupervisorConfig, sys};

/// Run before a PowerShell command: no progress records in the log, UTF-8 output.
const POWERSHELL_PRELUDE: &str = "$ProgressPreference = 'SilentlyContinue'\ntry { [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false) } catch {}\n$OutputEncoding = [System.Text.UTF8Encoding]::new($false)\n";

/// Run after it: the exit code bash would give.
const POWERSHELL_EPILOGUE: &str =
    "\nif ($?) { exit 0 } elseif ($LASTEXITCODE) { exit $LASTEXITCODE } else { exit 1 }";

pub struct Launched {
    pub child: tokio::process::Child,
    pub pid: i32,
    /// Copy the pipes of a split task; done once the task's processes are gone.
    pub copiers: Vec<JoinHandle<()>>,
}

/// The PowerShell script for `command`.
pub fn powershell_script(command: &str) -> String {
    format!("{POWERSHELL_PRELUDE}{command}{POWERSHELL_EPILOGUE}")
}

pub fn launch(
    config: &SupervisorConfig,
    dir: &Path,
    spec: &TaskSpec,
    id: &str,
    log: File,
) -> std::io::Result<Launched> {
    let shell = Shell::from_program(&config.shell, config.shell_args.clone());
    let mut command = Command::new(&shell.program);
    match shell.kind {
        ShellKind::Posix => {
            let script = dir.join("command.sh").to_string_lossy().replace('\\', "/");
            command.args(&shell.args).arg(script);
        }
        ShellKind::PowerShell => {
            command
                .args(&shell.args)
                .arg(powershell_script(&spec.command));
        }
        ShellKind::Cmd => {
            for arg in &shell.args {
                command.raw_arg(arg);
            }
            command.raw_arg(format!("\"{}\"", spec.command));
        }
    }
    command
        .current_dir(&spec.cwd)
        .envs(spec.env.iter().map(|(key, value)| (key, value)))
        // cmd (and anything else using `SearchPath`) would otherwise run `git.exe` or
        // `node.cmd` from the working directory before `PATH`: a file the agent wrote
        // there would run in place of the real program. Set after the task's own
        // variables so a command cannot turn it off.
        .env("NoDefaultCurrentDirectoryInExePath", "1")
        .env("D1V_TASK_ID", id)
        .stdin(Stdio::null())
        .creation_flags(sys::creation_flags())
        .kill_on_drop(false);
    if spec.split_stderr {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
    } else {
        command
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log.try_clone()?));
    }
    let mut child = command.spawn()?;
    let pid = child.id().unwrap_or(0) as i32;
    let adopted = match child.raw_handle() {
        Some(handle) => sys::adopt_suspended(pid, handle),
        None => Err(std::io::Error::other("the task exited before it started")),
    };
    if let Err(error) = adopted {
        let _ = child.start_kill();
        return Err(error);
    }
    let mut copiers = Vec::new();
    if spec.split_stderr {
        let combined = Arc::new(Mutex::new(log));
        if let Some(stdout) = child.stdout.take() {
            let own = File::options()
                .create(true)
                .append(true)
                .open(dir.join("stdout.log"))?;
            copiers.push(tokio::spawn(copy(stdout, own, combined.clone())));
        }
        if let Some(stderr) = child.stderr.take() {
            let own = File::options()
                .create(true)
                .append(true)
                .open(dir.join("stderr.log"))?;
            copiers.push(tokio::spawn(copy(stderr, own, combined)));
        }
    }
    Ok(Launched {
        child,
        pid,
        copiers,
    })
}

async fn copy(
    mut from: impl tokio::io::AsyncRead + Unpin,
    mut own: File,
    combined: Arc<Mutex<File>>,
) {
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let n = match from.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        let _ = own.write_all(&buf[..n]);
        let _ = combined
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .write_all(&buf[..n]);
    }
}

/// The file `program` names, as cmd would find it: a bare name is looked up on `PATH` with
/// the usual extensions (`npx` is `npx.cmd`), never in the working directory. Anything
/// else, and a name that is not found, is returned as it is.
pub fn find_program(program: &str, cwd: &Path) -> std::path::PathBuf {
    let extensions = ["", "exe", "cmd", "bat", "com"];
    let candidate = |base: std::path::PathBuf| {
        extensions.iter().find_map(|extension| {
            let mut path = base.clone();
            if extension.is_empty() {
                path.extension()?;
            } else {
                let mut name = path.file_name()?.to_os_string();
                name.push(".");
                name.push(extension);
                path.set_file_name(name);
            }
            path.is_file().then_some(path)
        })
    };
    let found = if program.contains(['/', '\\']) {
        candidate(cwd.join(program))
    } else {
        std::env::var_os("PATH").and_then(|path| {
            std::env::split_paths(&path)
                .filter(|dir| dir.is_absolute())
                .find_map(|dir| candidate(dir.join(program)))
        })
    };
    found.unwrap_or_else(|| program.into())
}

/// Records the leader's status where the Unix wrapper would: `<dir>/exit`.
pub fn write_exit(dir: &Path, code: Option<i32>) {
    let Some(code) = code else {
        return;
    };
    let temp = dir.join("exit.tmp");
    if std::fs::write(&temp, format!("{code}\n")).is_ok() {
        let _ = std::fs::rename(&temp, dir.join("exit"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_powershell_script_ends_with_the_exit_rule() {
        let script = powershell_script("cargo build");
        assert!(
            script.contains("\ncargo build\nif ($?) { exit 0 }"),
            "{script}"
        );
        assert!(script.starts_with("$ProgressPreference"));
    }
}

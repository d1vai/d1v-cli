//! Processes the daemon talks to over stdin and stdout (MCP servers). Only stderr goes to
//! the task's log, without the secrets the process was given.

use std::{io::Write, path::Path, process::Stdio};

use d1v_core::{CoreError, PipedSpec, PipedTask, Result, new_id};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader},
    process::Command,
};

use crate::{Supervisor, sys};

/// What a piped process inherits from the daemon. The rest of the daemon's environment
/// may hold keys the process has no business with.
const INHERITED: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TERM",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TZ",
    "TMPDIR",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "XDG_DATA_HOME",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    // Windows
    "SystemRoot",
    "SystemDrive",
    "windir",
    "ComSpec",
    "PATHEXT",
    "TEMP",
    "TMP",
    "USERPROFILE",
    "USERNAME",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "ProgramData",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "PROCESSOR_ARCHITECTURE",
    "NUMBER_OF_PROCESSORS",
];

/// The most stderr kept; the rest is read and dropped so the process never blocks.
const MAX_LOG_BYTES: usize = 1024 * 1024;
const MAX_LINE_BYTES: u64 = 16 * 1024;

impl Supervisor {
    pub(crate) async fn spawn_piped_process(&self, spec: PipedSpec) -> Result<PipedTask> {
        self.ensure_open()?;
        let PipedSpec {
            mut task,
            program,
            args,
            env,
            secrets,
        } = spec;
        task.env.clear();
        if program.trim().is_empty() || task.command.trim().is_empty() {
            return Err(CoreError::Invalid("empty command".into()));
        }
        if !Path::new(&task.cwd).is_dir() {
            return Err(CoreError::Invalid(format!(
                "working directory does not exist: {}",
                task.cwd
            )));
        }
        let id = new_id("task");
        let dir = self.paths.task_dir(&id);
        tokio::fs::create_dir_all(&dir).await?;
        let output_path = dir.join("output.log");
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&output_path)?;

        // The login shell only finds the program (an app started from the Dock has a bare
        // PATH); the program and its arguments are passed as they are, never parsed.
        #[cfg(not(windows))]
        let mut command = {
            let mut command = Command::new(&self.config.shell);
            command
                .args(&self.config.shell_args)
                .arg(r#"exec "$@""#)
                .arg("d1v-mcp")
                .arg(&program);
            command
        };
        #[cfg(windows)]
        let mut command = Command::new(crate::windows_launch::find_program(
            &program,
            Path::new(&task.cwd),
        ));
        command.args(&args).current_dir(&task.cwd).env_clear();
        for name in INHERITED {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command
            .envs(env)
            .env("D1V_TASK_ID", &id)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(false);
        #[cfg(not(windows))]
        command.process_group(0);
        #[cfg(windows)]
        command
            .env("NoDefaultCurrentDirectoryInExePath", "1")
            .creation_flags(sys::creation_flags());
        let mut child = command.spawn()?;
        let pid = child
            .id()
            .ok_or_else(|| CoreError::Other("task exited before it was tracked".into()))?
            as i32;
        #[cfg(windows)]
        {
            let adopted = match child.raw_handle() {
                Some(handle) => sys::adopt_suspended(pid, handle),
                None => Err(std::io::Error::other("the task exited before it started")),
            };
            if let Err(error) = adopted {
                let _ = child.start_kill();
                return Err(error.into());
            }
        }
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            sys::kill_group(pid, sys::Signal::Kill);
            return Err(CoreError::Other("the task has no pipes".into()));
        };
        let copier = tokio::spawn(copy_redacted(stderr, log, secrets));
        let info = self
            .track_process(id, dir, task, output_path, child, pid, vec![copier])
            .await?;
        Ok(PipedTask {
            info,
            stdin: Box::pin(stdin),
            stdout: Box::pin(stdout),
        })
    }
}

async fn copy_redacted(from: impl AsyncRead + Unpin, mut log: std::fs::File, secrets: Vec<String>) {
    let mut from = BufReader::new(from);
    let mut written = 0;
    loop {
        let mut line = Vec::new();
        match (&mut from)
            .take(MAX_LINE_BYTES)
            .read_until(b'\n', &mut line)
            .await
        {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        if written >= MAX_LOG_BYTES {
            continue;
        }
        let mut text = String::from_utf8_lossy(&line).into_owned();
        for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
            text = text.replace(secret.as_str(), "***");
        }
        written += text.len();
        let _ = log.write_all(text.as_bytes());
        if written >= MAX_LOG_BYTES {
            let _ = log.write_all(b"\n[log full; the rest is not kept]\n");
        }
    }
}

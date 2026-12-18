//! `shell` (spec 3.7). Never starts a process itself: every command is a task of the
//! supervisor, carrying the session, turn and agent that started it.

use std::{path::Path, sync::Arc, time::Duration};

use async_trait::async_trait;
use d1v_core::{OutputStream, Tool, ToolContext, ToolOutput};
use d1v_proto::{
    Lifetime, Origin, PermissionPreset, TaskInfo, TaskKind, TaskSpec, TaskState, ToolDescriptor,
    Wake,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    Shared, args, fsx,
    gate::{self, Subject},
    sandbox,
};

pub const DEFAULT_TIMEOUT_MS: u64 = 120_000;
pub const MAX_TIMEOUT_MS: u64 = 600_000;
/// The tail of each output stream the model sees (DSH `maxOutputBytes`).
pub const MAX_OUTPUT_BYTES: u32 = 64_000;

const DESCRIPTION: &str = "Execute a shell command and return its output: stdout, then stderr under a `[stderr]` line, then markers such as `[exit code: N]`. Commands run with the user's shell in the session working directory; pass `workdir` instead of using `cd`. Quote file paths containing spaces or special characters. Prefer dedicated tools (read, grep, glob, edit) over shell commands when possible. Long output is truncated to its tail. Before any delete or move, verify that the resolved absolute target path is the intended one; an unset variable expands to an empty string, so guard variables in such paths with `${VAR:?}`. Deletions of the home folder, ~/Library, ~/.ssh and anything outside the working directory are refused. Commands may run under a file sandbox that only allows writes inside the working directory and temporary folders; a blocked write is reported as `[sandbox: file access denied under <mode> mode]`, a policy denial: do not retry another way. A foreground command still running after its timeout moves to the background: it keeps running after the turn ends, the call returns its task id, and you are notified when it finishes; read more output with task_output or stop it with task_stop. Use run_in_background for dev servers and watchers: the call returns at once and you are notified when the command ends. DO NOT poll for completion of background commands.";

pub struct ShellTool(pub Arc<Shared>);

#[derive(Deserialize)]
struct ShellArgs {
    command: String,
    #[serde(default, alias = "cwd", deserialize_with = "args::opt_string")]
    workdir: Option<String>,
    #[serde(
        default,
        alias = "timeoutMs",
        alias = "timeout_ms",
        deserialize_with = "args::opt_u64"
    )]
    timeout: Option<u64>,
    #[serde(default, alias = "background", deserialize_with = "args::opt_bool")]
    run_in_background: Option<bool>,
    #[serde(default, deserialize_with = "args::opt_string")]
    description: Option<String>,
}

/// Words that mark a long-running server, for the task kind.
pub fn looks_like_dev_server(command: &str) -> bool {
    let words: Vec<&str> = command
        .split(|c: char| c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')' | '"' | '\''))
        .filter(|word| !word.is_empty())
        .collect();
    let single = [
        "dev",
        "serve",
        "server",
        "start",
        "runserver",
        "vite",
        "http-server",
        "http.server",
        "live-server",
        "nodemon",
        "watch",
    ];
    words.iter().any(|word| {
        single.contains(word)
            || word.starts_with("dev:")
            || word.starts_with("start:")
            || word.starts_with("serve:")
    })
}

#[async_trait]
impl Tool for ShellTool {
    fn descriptor(&self) -> ToolDescriptor {
        // Windows names its shell (Git Bash, PowerShell or cmd); elsewhere the text is
        // exactly the one the model has always seen.
        #[cfg(windows)]
        let description = format!("{DESCRIPTION} {}", d1v_core::Shell::system().guidance());
        #[cfg(not(windows))]
        let description = DESCRIPTION.to_string();
        ToolDescriptor {
            name: "shell".into(),
            description,
            parameters: json!({
                "type": "object",
                "properties": {
                    "description": {"type": "string", "description": "Clear, concise description of what this command does in active voice, 5-10 words (shown in the UI)."},
                    "command": {"type": "string", "description": "Shell command string to execute"},
                    "workdir": {"type": "string", "description": "Working directory to execute the command in. Defaults to the session working directory; a relative path is resolved against it. When possible, avoid changing directories in the command and set the working directory here instead."},
                    "timeout": {"type": "integer", "minimum": 0, "description": "Optional timeout in milliseconds (default 120000, at most 600000). When it expires, a foreground command moves to the background and the call returns its task id; you are notified when it finishes."},
                    "run_in_background": {"type": "boolean", "description": "Run the command in the background and return immediately (useful for dev servers and long-running builds). You do not need to use '&' at the end of the command when using this parameter. You will be notified when it completes. DO NOT poll for completion."}
                },
                "required": ["command"],
                "additionalProperties": false
            }),
            read_only: false,
        }
    }

    async fn call(&self, ctx: &ToolContext, arguments: Value) -> ToolOutput {
        let args: ShellArgs = match args::parse("shell", &arguments) {
            Ok(args) => args,
            Err(error) => return error,
        };
        let command = args.command.trim().to_string();
        if command.is_empty() {
            return ToolOutput::error("command must be a non-empty string");
        }
        let cwd = fsx::resolve(&ctx.cwd, Path::new("/"));
        let workdir = match args.workdir.as_deref() {
            Some(dir) => gate::resolve_arg(&self.0, ctx, dir),
            None => cwd.clone(),
        };
        // Windows: a share is not opened (not even to see that it exists) before the
        // user agrees, and commands do not start in one.
        #[cfg(windows)]
        if let Err(refusal) = gate::refuse_remote(&workdir) {
            return refusal;
        }
        if !workdir.is_dir() {
            return ToolOutput::error(format!(
                "Working directory does not exist: {}",
                fsx::display(&workdir)
            ));
        }
        let preset = gate::effective_preset(ctx);
        let background = args.run_in_background.unwrap_or(false);
        let title = args
            .description
            .clone()
            .unwrap_or_else(|| first_line(&command, 80));
        let ask = gate::Ask {
            summary: format!(
                "Run{}: {title}",
                if background { " in the background" } else { "" }
            ),
            diff: None,
            preset,
            tool: "shell",
        };
        let subject = Subject::Shell {
            command: command.clone(),
            workdir: workdir.clone(),
        };
        if let Err(refusal) = gate::authorize(ctx, &self.0, &[subject], ask).await {
            return refusal;
        }
        if ctx.cancel.is_cancelled() {
            return gate::cancelled("shell");
        }

        let sandboxed =
            self.0.config.sandbox && preset != PermissionPreset::FullAccess && sandbox::available();
        let mode = if preset == PermissionPreset::ReadOnly {
            "read-only"
        } else {
            "workspace-write"
        };
        let line = if !sandboxed {
            command.clone()
        } else if preset == PermissionPreset::ReadOnly {
            sandbox::sandboxed_read_only_command(&command)
        } else {
            let mut extra = self.0.config.extra_writable.clone();
            extra.extend(self.0.config.task_root.iter().cloned());
            sandbox::sandboxed_command(&command, &cwd, &extra)
        };
        let kind = if background && looks_like_dev_server(&command) {
            TaskKind::DevServer
        } else {
            TaskKind::Shell
        };
        let spec = TaskSpec {
            kind,
            title: title.clone(),
            origin: Origin {
                session_id: ctx.session_id.clone(),
                turn_id: Some(ctx.turn_id.clone()),
                agent_path: ctx.agent_path.clone(),
            },
            command: line,
            cwd: fsx::display(&workdir),
            env: vec![("D1V_SESSION_ID".into(), ctx.session_id.clone())],
            wake: if background { Wake::Origin } else { Wake::None },
            lifetime: if background {
                Lifetime::Session
            } else {
                Lifetime::Turn
            },
            // A foreground result shows stdout and a `[stderr]` section (DSH).
            split_stderr: !background,
        };
        let task = match ctx.services.tasks.spawn(spec).await {
            Ok(task) => task,
            Err(error) => {
                return ToolOutput::error(format!("Could not start the command: {error}"));
            }
        };
        let detail = |task: &TaskInfo| {
            json!({
                "task_id": task.id,
                "state": task.state,
                "exit_code": task.exit_code,
                "background": background,
                "sandboxed": sandboxed,
            })
        };
        if background {
            return ToolOutput::ok(format!(
                "Started background task {} ({}).\nYou will be notified automatically when it finishes; DO NOT poll for completion. Read its output with task_output or stop it with task_stop.",
                task.id,
                kind_name(kind)
            ))
            .with_detail(detail(&task));
        }

        let timeout_ms = args
            .timeout
            .filter(|ms| *ms > 0)
            .unwrap_or(DEFAULT_TIMEOUT_MS)
            .min(MAX_TIMEOUT_MS);
        let waited = tokio::select! {
            result = ctx.services.tasks.wait(&task.id, Duration::from_millis(timeout_ms)) => Some(result),
            _ = ctx.cancel.cancelled() => None,
        };
        let task_id = task.id.clone();
        let mut info = match waited {
            None => {
                let stopped = ctx.services.tasks.stop(&task_id).await.ok();
                let (output, _) = self.render_streams(ctx, &task_id);
                let mut text = format!("Command interrupted by the user (task ID: {task_id}).");
                if output != NO_OUTPUT {
                    text.push('\n');
                    text.push_str(&output);
                }
                let shown = stopped.unwrap_or(task);
                return ToolOutput::error(text).with_detail(detail(&shown));
            }
            Some(Err(error)) => {
                return ToolOutput::error(format!(
                    "Lost track of task {task_id}: {error}. Check it with task_output."
                ));
            }
            Some(Ok(info)) => info,
        };
        if !info.state.is_terminal() {
            // OC and DSH: a foreground command that outlives its timeout is not killed;
            // it becomes a background task that survives the turn and reports its end.
            match ctx.services.tasks.to_background(&task_id).await {
                // It ended in the meantime: report it as finished.
                Ok(moved) if moved.state.is_terminal() => info = moved,
                Ok(moved) => return self.moved_to_background(ctx, &moved, timeout_ms, detail),
                Err(_) => {
                    let (mut output, _) = self.render_streams(ctx, &task_id);
                    push_line(
                        &mut output,
                        &format!(
                            "[still running after {timeout_ms}ms; it is stopped when this turn ends]"
                        ),
                    );
                    output.push_str("\nDo not start another copy while it is running. Read more output with task_output or stop it with task_stop.");
                    return ToolOutput::ok(output).with_detail(detail(&info));
                }
            }
        }
        let (mut output, truncated) = self.render_streams(ctx, &task_id);
        let stderr = ctx
            .services
            .tasks
            .tail_stream(&task_id, OutputStream::Stderr, MAX_OUTPUT_BYTES)
            .ok()
            .flatten()
            .map(|tail| tail.text)
            .unwrap_or_else(|| output.clone());
        // DSH: trailing markers one per line, the exit marker last.
        let mut markers = Vec::new();
        if sandboxed && sandbox::runner_failed(&stderr) {
            markers.push(format!("[sandbox: the sandbox runner itself failed under {mode} mode — the command did not run; this is a sandbox problem, not a command failure]"));
        } else if sandboxed && sandbox::denied_in(&stderr) && info.exit_code != Some(0) {
            markers.push(format!("[sandbox: file access denied under {mode} mode]"));
        }
        match info.state {
            TaskState::Stopped => markers.push("[stopped: the task was stopped]".into()),
            TaskState::Lost => markers.push("[stopped: the process was lost]".into()),
            _ => {}
        }
        match info.exit_code {
            Some(0) => {}
            Some(code) => markers.push(format!("[exit code: {code}]")),
            None if info.state == TaskState::Failed => markers.push("[exit code: unknown]".into()),
            None => {}
        }
        for marker in markers {
            push_line(&mut output, &marker);
        }
        let failed = info.state != TaskState::Succeeded;
        let result = if failed {
            ToolOutput::error(output)
        } else {
            ToolOutput::ok(output)
        };
        let mut extra = detail(&info);
        extra["truncated"] = json!(truncated);
        result.with_detail(extra)
    }
}

/// What an empty command output renders as.
const NO_OUTPUT: &str = "(no output)";

/// Appends `line` on a line of its own.
fn push_line(text: &mut String, line: &str) {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(line);
}

impl ShellTool {
    /// Where a task's file is, for the model.
    fn location(&self, task_id: &str, file: &str) -> String {
        self.0
            .config
            .task_root
            .as_ref()
            .map(|root| fsx::display(&root.join(task_id).join(file)))
            .unwrap_or_else(|| format!("task_output with task_id {task_id}"))
    }

    /// One stream's tail; a cut stream ends with DSH's truncation marker.
    fn stream_text(&self, text: String, total: u64, file: &str, task_id: &str) -> (String, bool) {
        let truncated = total > text.len() as u64;
        let mut text = text;
        if truncated {
            push_line(
                &mut text,
                &format!(
                    "[output truncated; full output: {}]",
                    self.location(task_id, file)
                ),
            );
        }
        (text, truncated)
    }

    /// DSH rendering: stdout, then a `[stderr]` section when stderr is not empty, or
    /// `(no output)`. Each stream keeps its last [`MAX_OUTPUT_BYTES`]. Tasks without
    /// separate streams show the combined output. Returns the text and whether
    /// anything was cut.
    fn render_streams(&self, ctx: &ToolContext, task_id: &str) -> (String, bool) {
        let tasks = &ctx.services.tasks;
        let stdout = tasks
            .tail_stream(task_id, OutputStream::Stdout, MAX_OUTPUT_BYTES)
            .ok()
            .flatten();
        let stderr = tasks
            .tail_stream(task_id, OutputStream::Stderr, MAX_OUTPUT_BYTES)
            .ok()
            .flatten();
        let (mut text, mut truncated) = match (stdout, stderr) {
            (None, None) => match tasks.tail(task_id, None, MAX_OUTPUT_BYTES) {
                Ok(tail) => self.stream_text(tail.text, tail.next_offset, "output.log", task_id),
                Err(_) => (String::new(), false),
            },
            (stdout, stderr) => {
                let (mut text, mut cut) = match stdout {
                    Some(tail) => {
                        self.stream_text(tail.text, tail.next_offset, "stdout.log", task_id)
                    }
                    None => (String::new(), false),
                };
                if let Some(tail) = stderr.filter(|tail| !tail.text.is_empty()) {
                    let (err, err_cut) =
                        self.stream_text(tail.text, tail.next_offset, "stderr.log", task_id);
                    push_line(&mut text, "[stderr]\n");
                    text.push_str(&err);
                    cut |= err_cut;
                }
                (text, cut)
            }
        };
        if text.trim().is_empty() {
            text = NO_OUTPUT.into();
            truncated = false;
        }
        (text, truncated)
    }

    /// The result of a foreground command that was moved to the background.
    fn moved_to_background(
        &self,
        ctx: &ToolContext,
        task: &TaskInfo,
        timeout_ms: u64,
        detail: impl Fn(&TaskInfo) -> Value,
    ) -> ToolOutput {
        let (mut output, _) = self.render_streams(ctx, &task.id);
        push_line(
            &mut output,
            &format!(
                "[still running after {timeout_ms}ms; moved to background task {}]",
                task.id
            ),
        );
        let pid = task
            .pid
            .map(|pid| format!(" (PID {pid})"))
            .unwrap_or_default();
        output.push_str(&format!(
            "\nThe command did not finish within its timeout of {} seconds and was moved to the background{pid}. It keeps running after this turn ends; output is streaming to: {}\nYou will be notified automatically when it finishes. DO NOT poll for completion, and do not start another copy while it is running. Read more output with task_output or stop it with task_stop.",
            timeout_ms / 1000,
            self.location(&task.id, "output.log")
        ));
        let mut extra = detail(task);
        extra["moved_to_background"] = json!(true);
        extra["truncated"] = json!(true);
        ToolOutput::ok(output).with_detail(extra)
    }
}

fn first_line(command: &str, max: usize) -> String {
    let line = command.lines().next().unwrap_or(command);
    if line.chars().count() > max {
        let cut: String = line.chars().take(max).collect();
        format!("{cut}…")
    } else {
        line.to_string()
    }
}

pub fn kind_name(kind: TaskKind) -> &'static str {
    match kind {
        TaskKind::Shell => "shell",
        TaskKind::DevServer => "dev server",
        TaskKind::Subagent => "subagent",
        TaskKind::Session => "session",
        TaskKind::Monitor => "monitor",
        TaskKind::Schedule => "schedule",
        TaskKind::Build => "build",
        TaskKind::Simulator => "simulator",
        TaskKind::Mcp => "mcp",
        TaskKind::Cloud => "cloud",
    }
}

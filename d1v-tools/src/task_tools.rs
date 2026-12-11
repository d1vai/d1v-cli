//! `task_output` and `task_stop`: the model's view of its own background tasks.

use async_trait::async_trait;
use d1v_core::{Tool, ToolContext, ToolOutput};
use d1v_proto::{TaskInfo, TaskState, ToolDescriptor};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    args,
    shell::{MAX_OUTPUT_BYTES, kind_name},
};

pub struct TaskOutputTool;
pub struct TaskStopTool;

#[derive(Deserialize)]
struct OutputArgs {
    task_id: String,
    #[serde(default, deserialize_with = "args::opt_u64")]
    offset: Option<u64>,
}

#[derive(Deserialize)]
struct StopArgs {
    task_id: String,
}

/// The task, if it exists and was started by this session.
fn own_task(ctx: &ToolContext, task_id: &str) -> Result<TaskInfo, ToolOutput> {
    let not_found = || {
        ToolOutput::error(format!(
            "Task not found: {task_id}. Only tasks started by this session can be read or stopped."
        ))
    };
    match ctx.services.tasks.get(task_id.trim()) {
        Ok(task) if task.origin.session_id == ctx.session_id => Ok(task),
        _ => Err(not_found()),
    }
}

fn state_name(state: TaskState) -> &'static str {
    match state {
        TaskState::Queued => "queued",
        TaskState::Running => "running",
        TaskState::Waiting => "waiting",
        TaskState::Succeeded => "succeeded",
        TaskState::Failed => "failed",
        TaskState::Stopped => "stopped",
        TaskState::Lost => "lost",
    }
}

fn header(task: &TaskInfo) -> String {
    let mut text = format!(
        "Task {} ({}): {}",
        task.id,
        kind_name(task.kind),
        state_name(task.state)
    );
    if let Some(code) = task.exit_code {
        text.push_str(&format!(", exit code {code}"));
    }
    if !task.ports.is_empty() {
        let ports: Vec<String> = task.ports.iter().map(u16::to_string).collect();
        text.push_str(&format!(", listening on port {}", ports.join(", ")));
    }
    text
}

#[async_trait]
impl Tool for TaskOutputTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "task_output".into(),
            description: "Read the output of a background task started by this session (a shell command that moved to the background, or one started with run_in_background). Without offset it returns the tail of the output; pass the returned next_offset to read only what was written since. Do not call it in a loop to wait for a task: you are notified when a background task ends.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "task_id": {"type": "string", "description": "The task id returned by shell"},
                    "offset": {"type": "integer", "minimum": 0, "description": "Byte offset to read from, as returned in next_offset. Omit to read the tail."}
                },
                "required": ["task_id"],
                "additionalProperties": false
            }),
            read_only: true,
        }
    }

    async fn call(&self, ctx: &ToolContext, arguments: Value) -> ToolOutput {
        let args: OutputArgs = match args::parse("task_output", &arguments) {
            Ok(args) => args,
            Err(error) => return error,
        };
        let task = match own_task(ctx, &args.task_id) {
            Ok(task) => task,
            Err(error) => return error,
        };
        let tail = match ctx
            .services
            .tasks
            .tail(&task.id, args.offset, MAX_OUTPUT_BYTES)
        {
            Ok(tail) => tail,
            Err(error) => return ToolOutput::error(format!("Cannot read task output: {error}")),
        };
        let mut text = header(&task);
        text.push('\n');
        if tail.text.is_empty() {
            text.push_str("(no new output)");
        } else {
            text.push_str(&tail.text);
            if !tail.text.ends_with('\n') {
                text.push('\n');
            }
        }
        text.push_str(&format!("\n[next_offset: {}]", tail.next_offset));
        ToolOutput::ok(text).with_detail(json!({
            "task_id": task.id,
            "state": task.state,
            "next_offset": tail.next_offset,
        }))
    }
}

#[async_trait]
impl Tool for TaskStopTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "task_stop".into(),
            description: "Stop a background task started by this session.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "task_id": {"type": "string", "description": "The task id returned by shell"}
                },
                "required": ["task_id"],
                "additionalProperties": false
            }),
            read_only: false,
        }
    }

    async fn call(&self, ctx: &ToolContext, arguments: Value) -> ToolOutput {
        let args: StopArgs = match args::parse("task_stop", &arguments) {
            Ok(args) => args,
            Err(error) => return error,
        };
        let task = match own_task(ctx, &args.task_id) {
            Ok(task) => task,
            Err(error) => return error,
        };
        if task.state.is_terminal() {
            return ToolOutput::ok(format!("{} — already finished.", header(&task)));
        }
        match ctx.services.tasks.stop(&task.id).await {
            Ok(stopped) => ToolOutput::ok(format!("Stopped. {}", header(&stopped)))
                .with_detail(json!({"task_id": stopped.id, "state": stopped.state})),
            Err(error) => ToolOutput::error(format!("Could not stop task {}: {error}", task.id)),
        }
    }
}

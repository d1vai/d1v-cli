//! `todo` (spec 3.8): replaces the turn's pinned task list.

use async_trait::async_trait;
use d1v_core::{Tool, ToolContext, ToolOutput};
use d1v_proto::{EventBody, TodoItem, TodoStatus, ToolDescriptor};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::args;

const DESCRIPTION: &str = "Create and update a todo list for the current session. The user sees it as your working plan.\n\nUse it proactively when a task has 3 or more distinct steps, or when the user gives several tasks or asks for a todo list. Skip it for a single simple task or a purely conversational request. When in doubt, use it.\n\n- Send the full list on every call; it replaces the previous one.\n- Mark items `in_progress` when you start them and `completed` as soon as they're actually done. At most one item may be `in_progress`.\n- Only call it when the list changes.";

pub struct TodoTool;

#[derive(Deserialize)]
struct TodoArgs {
    todos: Vec<TodoArg>,
}

#[derive(Deserialize)]
struct TodoArg {
    content: String,
    status: String,
}

fn parse_status(text: &str) -> Option<TodoStatus> {
    match text
        .trim()
        .to_ascii_lowercase()
        .replace(['-', ' '], "_")
        .as_str()
    {
        "pending" => Some(TodoStatus::Pending),
        "in_progress" => Some(TodoStatus::InProgress),
        "completed" | "done" => Some(TodoStatus::Completed),
        _ => None,
    }
}

/// Checks a list and turns it into items.
pub fn validate(todos: Vec<(String, String)>) -> Result<Vec<TodoItem>, String> {
    let mut items = Vec::with_capacity(todos.len());
    for (index, (content, status)) in todos.into_iter().enumerate() {
        let content = content.trim().to_string();
        if content.is_empty() {
            return Err(format!("todos[{index}].content must be a non-empty string"));
        }
        let Some(status) = parse_status(&status) else {
            return Err(format!(
                "todos[{index}].status must be one of pending, in_progress, completed (got \"{status}\")"
            ));
        };
        items.push(TodoItem { content, status });
    }
    let in_progress = items
        .iter()
        .filter(|item| item.status == TodoStatus::InProgress)
        .count();
    if in_progress > 1 {
        return Err(format!(
            "{in_progress} todos are in_progress; at most one may be in_progress at a time. Mark the others pending or completed."
        ));
    }
    Ok(items)
}

pub fn summary(items: &[TodoItem]) -> String {
    if items.is_empty() {
        return "Todos cleared".into();
    }
    let count = |status| items.iter().filter(|item| item.status == status).count();
    let mut text = format!(
        "Todos updated: {}/{} completed, {} in progress, {} pending.",
        count(TodoStatus::Completed),
        items.len(),
        count(TodoStatus::InProgress),
        count(TodoStatus::Pending)
    );
    if let Some(current) = items
        .iter()
        .find(|item| item.status == TodoStatus::InProgress)
    {
        text.push_str(&format!(" In progress: \"{}\"", current.content));
    }
    text
}

#[async_trait]
impl Tool for TodoTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "todo".into(),
            description: DESCRIPTION.into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "todos": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "content": {"type": "string", "description": "Brief description of the task"},
                                "status": {"type": "string", "enum": ["pending", "in_progress", "completed"]}
                            },
                            "required": ["content", "status"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["todos"],
                "additionalProperties": false
            }),
            read_only: true,
        }
    }

    async fn call(&self, ctx: &ToolContext, arguments: Value) -> ToolOutput {
        let args: TodoArgs = match args::parse("todo", &arguments) {
            Ok(args) => args,
            Err(error) => return error,
        };
        let items = match validate(
            args.todos
                .into_iter()
                .map(|todo| (todo.content, todo.status))
                .collect(),
        ) {
            Ok(items) => items,
            Err(error) => return ToolOutput::error(error),
        };
        let body = EventBody::Todo {
            turn_id: ctx.turn_id.clone(),
            items: items.clone(),
        };
        match ctx
            .services
            .store
            .append_event(&ctx.session_id, &ctx.agent_path, body)
        {
            Ok(event) => ctx.services.sink.event(&event),
            Err(error) => {
                return ToolOutput::error(format!("Could not save the todo list: {error}"));
            }
        }
        ToolOutput::ok(summary(&items)).with_detail(json!({ "todos": items }))
    }
}

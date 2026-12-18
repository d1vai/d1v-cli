//! `write` (spec 3.2): create or replace a whole file.

use std::{fs, io, sync::Arc};

use async_trait::async_trait;
use d1v_core::{Tool, ToolContext, ToolOutput};
use d1v_proto::ToolDescriptor;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    Shared, args, fsx,
    gate::{self, Subject},
    versions::{Guard, guard_message},
};

const DESCRIPTION: &str = "Writes a file to the local filesystem, overwriting if one exists.\n\nMissing parent directories are created automatically.\n\nUse this tool to create new files or overwrite existing files. For partial changes, use the edit tool instead. An existing file must have been read with the read tool in this session first.";

pub struct WriteTool(pub Arc<Shared>);

#[derive(Deserialize)]
struct WriteArgs {
    #[serde(alias = "file_path", alias = "filePath")]
    path: String,
    content: String,
}

#[async_trait]
impl Tool for WriteTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "write".into(),
            description: DESCRIPTION.into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Path to the file to write to"},
                    "content": {"type": "string", "description": "Content to write to the file"}
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }),
            read_only: false,
        }
    }

    async fn call(&self, ctx: &ToolContext, arguments: Value) -> ToolOutput {
        let args: WriteArgs = match args::parse("write", &arguments) {
            Ok(args) => args,
            Err(error) => return error,
        };
        if let Err(refusal) = gate::require_write(ctx, "write") {
            return refusal;
        }
        if args.path.trim().is_empty() {
            return ToolOutput::error("path must be a non-empty string");
        }
        if args.content.contains('\0') {
            return ToolOutput::error("content contains a NUL byte; write only writes text files");
        }
        let path = gate::resolve_arg(&self.0, ctx, &args.path);
        let shown = fsx::display(&path);
        #[cfg(windows)]
        if let Err(refusal) = gate::refuse_remote(&path) {
            return refusal;
        }
        let before = match fs::metadata(&path) {
            Ok(meta) if meta.is_dir() => {
                return ToolOutput::error(format!("Path is a directory, not a file: {shown}"));
            }
            Ok(_) => {
                if let Err(text) =
                    self.0
                        .versions
                        .check_message(&ctx.session_id, &path, "overwrite")
                {
                    return ToolOutput::error(text);
                }
                match fs::read(&path) {
                    Ok(bytes) => Some(bytes),
                    Err(error) => {
                        return ToolOutput::error(format!("Cannot read {shown}: {error}"));
                    }
                }
            }
            Err(_) => None,
        };
        let had_bom = before
            .as_deref()
            .map(|bytes| fsx::split_bom(bytes).0)
            .unwrap_or(false);
        let content = args
            .content
            .strip_prefix('\u{FEFF}')
            .unwrap_or(&args.content);
        let after = fsx::with_bom(had_bom, content);
        let old_text = before.as_deref().map(fsx::lossy_text).unwrap_or_default();
        let diff = fsx::unified_diff(&shown, &old_text, content);

        let verb = if before.is_some() {
            "Overwrite"
        } else {
            "Create"
        };
        let ask = gate::Ask {
            summary: format!("{verb} {shown}"),
            diff: Some(diff.clone()),
            preset: gate::effective_preset(ctx),
            tool: "write",
        };
        if let Err(refusal) =
            gate::authorize(ctx, &self.0, &[Subject::Write(path.clone())], ask).await
        {
            return refusal;
        }
        if let Err(conflict) = gate::lease(ctx, &path) {
            return conflict;
        }
        if ctx.cancel.is_cancelled() {
            return gate::cancelled("write");
        }
        // Compare-and-swap: the file must still be what was read, or still absent.
        if before.is_some()
            && let Err(text) = self
                .0
                .versions
                .check_message(&ctx.session_id, &path, "overwrite")
        {
            return ToolOutput::error(text);
        }
        if let Err(error) = fsx::atomic_write(&path, &after, before.is_none()) {
            return if error.kind() == io::ErrorKind::AlreadyExists {
                ToolOutput::error(guard_message(&Guard::NotObserved, &path, "overwrite"))
            } else {
                ToolOutput::error(format!("Cannot write {shown}: {error}"))
            };
        }
        let warning = gate::journal(ctx, &path, before.as_deref(), Some(&after));
        self.0.versions.refresh(&ctx.session_id, &path);
        let mut output = if before.is_some() {
            format!("Wrote file successfully: {shown}")
        } else {
            format!("Created file successfully: {shown}")
        };
        if let Some(warning) = warning {
            output.push_str(&warning);
        }
        ToolOutput::ok(output).with_detail(json!({"path": shown, "diff": diff}))
    }
}

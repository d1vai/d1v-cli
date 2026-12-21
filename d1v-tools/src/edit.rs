//! `edit` (spec 3.3 and 4.1-4.4): find and replace in one file.

use std::{fs, sync::Arc};

use async_trait::async_trait;
use d1v_core::{Tool, ToolContext, ToolOutput};
use d1v_proto::ToolDescriptor;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    Shared, args,
    edit_match::{self, EditError},
    fsx,
    gate::{self, Subject},
    permissions::{self, Action, Request, Verdict},
};

const DESCRIPTION: &str = "Replace exact text in a file: oldString must match the file exactly and is replaced by newString. Copy text from read output without the `<line>: ` prefix and keep its indentation. Write line breaks as \\n. CRLF or LF endings are preserved; to change the endings themselves, let oldString and newString differ only in \\r. If there is no exact match, the edit retries ignoring quote, dash and space variants, then trailing whitespace. It fails if oldString is not found, or matches several times unless replaceAll is true: add context to make it unique, or set replaceAll to replace every occurrence (for example a rename). The file must have been read in this session and not changed since.";

pub struct EditTool(pub Arc<Shared>);

#[derive(Deserialize)]
struct EditArgs {
    #[serde(alias = "file_path", alias = "filePath")]
    path: String,
    #[serde(rename = "oldString", alias = "old_string")]
    old_string: String,
    #[serde(rename = "newString", alias = "new_string")]
    new_string: String,
    #[serde(
        rename = "replaceAll",
        alias = "replace_all",
        default,
        deserialize_with = "args::opt_bool"
    )]
    replace_all: Option<bool>,
}

#[async_trait]
impl Tool for EditTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "edit".into(),
            description: DESCRIPTION.into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File to edit"},
                    "oldString": {"type": "string", "description": "Exact text to find and replace"},
                    "newString": {"type": "string", "description": "Text to replace oldString with (must differ from oldString)"},
                    "replaceAll": {"type": "boolean", "description": "Whether to replace every occurrence of oldString. When false, oldString must match exactly once. Defaults to false."}
                },
                "required": ["path", "oldString", "newString"],
                "additionalProperties": false
            }),
            read_only: false,
        }
    }

    async fn call(&self, ctx: &ToolContext, arguments: Value) -> ToolOutput {
        let args: EditArgs = match args::parse("edit", &arguments) {
            Ok(args) => args,
            Err(error) => return error,
        };
        if let Err(refusal) = gate::require_write(ctx, "edit") {
            return refusal;
        }
        if args.old_string == args.new_string {
            return ToolOutput::error(EditError::Identical.message(""));
        }
        if args.old_string.is_empty() {
            return ToolOutput::error(EditError::EmptyOld.message(""));
        }
        let path = gate::resolve_arg(&self.0, ctx, &args.path);
        let shown = fsx::display(&path);
        #[cfg(windows)]
        if let Err(refusal) = gate::refuse_remote(&path) {
            return refusal;
        }
        match fs::metadata(&path) {
            Err(_) => return ToolOutput::error(format!("File not found: {shown}")),
            Ok(meta) if meta.is_dir() => {
                return ToolOutput::error(format!("Path is a directory, not a file: {shown}"));
            }
            Ok(_) => {}
        }
        // The version guard comes before matching, so an edit based on an old read
        // reports a stale file rather than a failed match (spec section 9, item 19).
        if let Err(text) = self
            .0
            .versions
            .check_message(&ctx.session_id, &path, "edit")
        {
            return ToolOutput::error(text);
        }
        let before = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => return ToolOutput::error(format!("Cannot read {shown}: {error}")),
        };
        let (bom, body) = fsx::split_bom(&before);
        if body.contains(&0) {
            return ToolOutput::error(format!(
                "Unable to edit {shown}: it is a binary file and was left unchanged."
            ));
        }
        let Ok(source) = std::str::from_utf8(body) else {
            return ToolOutput::error(format!(
                "Unable to edit {shown}: file is not valid UTF-8. It was left unchanged because rewriting it as text would replace every byte that is not UTF-8 with U+FFFD; change it with a tool that preserves its bytes, or convert it to UTF-8 first"
            ));
        };
        let replace_all = args.replace_all.unwrap_or(false);
        let edited =
            match edit_match::apply_edit(source, &args.old_string, &args.new_string, replace_all) {
                Ok(edited) => edited,
                Err(EditError::NotFound { hint }) => {
                    // Only show file lines the session may read anyway.
                    let readable = matches!(
                        permissions::evaluate(&Request {
                            preset: gate::effective_preset(ctx),
                            tool: "read",
                            action: Action::Read(&path),
                            cwd: &ctx.cwd,
                            home: &self.0.config.home,
                            grants: &[],
                        }),
                        Verdict::Allow
                    );
                    let hint = hint.filter(|_| readable);
                    return ToolOutput::error(EditError::NotFound { hint }.message(&shown));
                }
                Err(error) => return ToolOutput::error(error.message(&shown)),
            };
        let after = fsx::with_bom(bom, &edited.text);
        let diff = fsx::unified_diff(&shown, source, &edited.text);
        let ask = gate::Ask {
            summary: format!("Edit {shown}"),
            diff: Some(diff.clone()),
            preset: gate::effective_preset(ctx),
            tool: "edit",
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
            return gate::cancelled("edit");
        }
        if let Err(text) = self
            .0
            .versions
            .check_message(&ctx.session_id, &path, "edit")
        {
            return ToolOutput::error(text);
        }
        if let Err(error) = fsx::atomic_write(&path, &after, false) {
            return ToolOutput::error(format!("Cannot write {shown}: {error}"));
        }
        let warning = gate::journal(ctx, &path, Some(&before), Some(&after));
        self.0.versions.refresh(&ctx.session_id, &path);
        let count = edited.replacements;
        let mut output = format!(
            "Edited {shown} ({count} replacement{})",
            if count == 1 { "" } else { "s" }
        );
        if let Some(warning) = warning {
            output.push_str(&warning);
        }
        ToolOutput::ok(output).with_detail(json!({"path": shown, "diff": diff}))
    }
}

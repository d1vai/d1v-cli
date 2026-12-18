//! `apply_patch` (spec 3.4 and 4.5): add, update, move and delete several files in one
//! call. Everything is verified first; nothing is written unless the whole patch
//! applies.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use async_trait::async_trait;
use d1v_core::{Tool, ToolContext, ToolOutput};
use d1v_proto::ToolDescriptor;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    Shared, args, fsx,
    gate::{self, Subject},
    patch::{self, Operation},
    permissions,
    versions::guard_message,
};

const DESCRIPTION: &str = "Create, update, delete, or move UTF-8 text files with one patch; prefer it over multiple edit calls when a change spans several files or separated regions. The patch language is a stripped-down, file-oriented diff format designed to be easy to parse and safe to apply:

*** Begin Patch
[ one or more file sections ]
*** End Patch

Each operation starts with one of three headers:

*** Add File: <path> - create a new file. Every following line is a + line (the initial contents).
*** Delete File: <path> - remove an existing file (it is moved to the Trash). Nothing follows.
*** Update File: <path> - patch an existing file in place (optionally followed by *** Move to: <path> to rename it).

In an update, @@ or @@ <context line> starts a hunk; then space-prefixed context lines, - removed lines and + added lines. *** End of File anchors the last hunk to the end of the file. Hunks must appear in file order.

Example patch:

*** Begin Patch
*** Add File: hello.txt
+Hello world
*** Update File: src/app.py
*** Move to: src/main.py
@@ def greet():
-print(\"Hi\")
+print(\"Hello, world!\")
*** Delete File: obsolete.txt
*** End Patch

It is important to remember:

- You must include a header with your intended action (Add/Delete/Update)
- You must prefix new lines with `+` even when creating a new file
- Files you update, delete or overwrite must have been read in this session
- Paths are relative to the session working directory
- The whole patch is verified before anything is written; if any part fails, no file changes";

pub struct ApplyPatchTool(pub Arc<Shared>);

#[derive(Deserialize)]
struct PatchArgs {
    #[serde(alias = "patchText", alias = "patch", alias = "patch_text")]
    input: String,
}

/// A file as the patch sees it while verifying.
struct FileState {
    /// Bytes on disk before the patch, `None` when absent.
    original: Option<Vec<u8>>,
    /// Text after the operations so far, `None` when deleted / absent.
    current: Option<String>,
    bom: bool,
    crlf: bool,
}

#[async_trait]
impl Tool for ApplyPatchTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "apply_patch".into(),
            description: DESCRIPTION.into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "input": {"type": "string", "description": "Patch text: start with *** Begin Patch and end with *** End Patch. Use *** Add File: path with + lines; *** Update File: path, optionally followed by *** Move to: path, with @@ or @@ context and space-prefixed context, + added, or - removed lines; *** End of File anchors the last hunk to the file end. Use *** Delete File: path to delete. Paths are relative to the Session working directory."}
                },
                "required": ["input"],
                "additionalProperties": false
            }),
            read_only: false,
        }
    }

    async fn call(&self, ctx: &ToolContext, arguments: Value) -> ToolOutput {
        let args: PatchArgs = match args::parse("apply_patch", &arguments) {
            Ok(args) => args,
            Err(error) => return error,
        };
        if let Err(refusal) = gate::require_write(ctx, "apply_patch") {
            return refusal;
        }
        let operations = match patch::parse(&args.input) {
            Ok(operations) => operations,
            Err(error) => return ToolOutput::error(error),
        };
        let plan = match self.verify(ctx, &operations) {
            Ok(plan) => plan,
            Err(error) => {
                return ToolOutput::error(format!(
                    "patch verification failed: {error}\nNo files were changed."
                ));
            }
        };
        self.commit(ctx, plan).await
    }
}

/// A file to change: path, bytes before (`None`: new), bytes after (`None`: delete).
type PlannedWrite = (PathBuf, Option<Vec<u8>>, Option<Vec<u8>>);

struct Plan {
    /// Touched files in the order first touched.
    order: Vec<PathBuf>,
    files: HashMap<PathBuf, FileState>,
    /// `A path` / `M path` / `D path` lines.
    summary: Vec<String>,
    /// Case-only renames: (from, to).
    recased: Vec<(PathBuf, PathBuf)>,
}

impl ApplyPatchTool {
    fn verify(&self, ctx: &ToolContext, operations: &[Operation]) -> Result<Plan, String> {
        let mut plan = Plan {
            order: Vec::new(),
            files: HashMap::new(),
            summary: Vec::new(),
            recased: Vec::new(),
        };
        for operation in operations {
            if ctx.cancel.is_cancelled() {
                return Err("cancelled".into());
            }
            if operation.path().is_empty() {
                return Err("a file header has an empty path".into());
            }
            let path = gate::resolve_arg(&self.0, ctx, operation.path());
            let shown = fsx::display(&path);
            match operation {
                Operation::Add { contents, .. } => {
                    let state = self.load(ctx, &mut plan, &path, "overwrite", true)?;
                    if contents.contains('\0') {
                        return Err(format!("{shown}: content contains a NUL byte"));
                    }
                    state.current = Some(contents.clone());
                    plan.summary.push(format!("A {shown}"));
                }
                Operation::Delete { .. } => {
                    let state = self.load(ctx, &mut plan, &path, "delete", false)?;
                    if state.current.is_none() {
                        return Err(format!("Failed to delete {shown}: file not found"));
                    }
                    state.current = None;
                    plan.summary.push(format!("D {shown}"));
                }
                Operation::Update {
                    move_to, chunks, ..
                } => {
                    let state = self.load(ctx, &mut plan, &path, "edit", false)?;
                    let Some(current) = state.current.clone() else {
                        return Err(format!("Failed to update {shown}: file not found"));
                    };
                    let updated = patch::apply_chunks(&current, chunks, &shown)?;
                    match move_to {
                        None => {
                            state.current = Some(updated);
                            plan.summary.push(format!("M {shown}"));
                        }
                        Some(target) => {
                            let (bom, crlf) = (state.bom, state.crlf);
                            let destination = gate::resolve_arg(&self.0, ctx, target);
                            let destination_shown = fsx::display(&destination);
                            let same_file = destination == path
                                || (permissions::within(&destination, &path)
                                    && permissions::within(&path, &destination));
                            if same_file {
                                // Only the letter case changes (or nothing): write in
                                // place, then rename (spec section 9, item 4).
                                state.current = Some(updated);
                                if destination != path {
                                    plan.recased.push((path.clone(), destination.clone()));
                                }
                            } else {
                                state.current = None;
                                let target_state =
                                    self.load(ctx, &mut plan, &destination, "overwrite", true)?;
                                if target_state.current.is_some() {
                                    return Err(format!(
                                        "Cannot move {shown} to {destination_shown}: the destination already exists"
                                    ));
                                }
                                target_state.current = Some(updated);
                                target_state.bom = bom;
                                target_state.crlf = crlf;
                            }
                            plan.summary.push(format!("M {destination_shown}"));
                        }
                    }
                }
            }
        }
        Ok(plan)
    }

    /// The verification state of `path`, reading it from disk the first time.
    fn load<'p>(
        &self,
        ctx: &ToolContext,
        plan: &'p mut Plan,
        path: &Path,
        verb: &str,
        may_be_absent: bool,
    ) -> Result<&'p mut FileState, String> {
        if !plan.files.contains_key(path) {
            let shown = fsx::display(path);
            #[cfg(windows)]
            if !fsx::windows::is_local(path) {
                return Err(format!(
                    "{shown} is a network, device or NT path; files there are not changed"
                ));
            }
            let original = match fs::metadata(path) {
                Ok(meta) if meta.is_dir() => {
                    return Err(format!("Path is a directory, not a file: {shown}"));
                }
                Ok(_) => {
                    if let Err(guard) = self.0.versions.check(&ctx.session_id, path) {
                        return Err(guard_message(&guard, path, verb));
                    }
                    Some(fs::read(path).map_err(|error| format!("Cannot read {shown}: {error}"))?)
                }
                Err(_) if may_be_absent => None,
                Err(_) => return Err(format!("File not found: {shown}")),
            };
            let (bom, current, crlf) = match &original {
                None => (false, None, false),
                Some(bytes) => {
                    let (bom, body) = fsx::split_bom(bytes);
                    if verb == "delete" {
                        (bom, Some(String::from_utf8_lossy(body).into_owned()), false)
                    } else {
                        if body.contains(&0) {
                            return Err(format!("Unable to change {shown}: it is a binary file"));
                        }
                        let text = std::str::from_utf8(body).map_err(|_| {
                            format!("Unable to change {shown}: file is not valid UTF-8")
                        })?;
                        let crlf = text.matches("\r\n").count() * 2 > text.matches('\n').count();
                        (bom, Some(text.replace("\r\n", "\n")), crlf)
                    }
                }
            };
            plan.order.push(path.to_path_buf());
            plan.files.insert(
                path.to_path_buf(),
                FileState {
                    original,
                    current,
                    bom,
                    crlf,
                },
            );
        }
        plan.files
            .get_mut(path)
            .ok_or_else(|| "internal error: file state missing".to_string())
    }

    async fn commit(&self, ctx: &ToolContext, plan: Plan) -> ToolOutput {
        // What will be written, per file, and the combined diff.
        let mut subjects = Vec::new();
        let mut diffs = Vec::new();
        let mut writes: Vec<PlannedWrite> = Vec::new();
        for path in &plan.order {
            let Some(state) = plan.files.get(path) else {
                continue;
            };
            let after = state.current.as_ref().map(|text| {
                let text = if state.crlf {
                    text.replace('\n', "\r\n")
                } else {
                    text.clone()
                };
                fsx::with_bom(state.bom, &text)
            });
            if state.original.is_none() && after.is_none() {
                continue;
            }
            if state.original == after && !plan.recased.iter().any(|(from, _)| from == path) {
                continue;
            }
            let shown = fsx::display(path);
            let old_text = state
                .original
                .as_deref()
                .map(fsx::lossy_text)
                .unwrap_or_default();
            let new_text = after.as_deref().map(fsx::lossy_text).unwrap_or_default();
            diffs.push(fsx::unified_diff(&shown, &old_text, &new_text));
            subjects.push(match after {
                Some(_) => Subject::Write(path.clone()),
                None => Subject::Delete(path.clone()),
            });
            writes.push((path.clone(), state.original.clone(), after));
        }
        for (_, to) in &plan.recased {
            subjects.push(Subject::Write(to.clone()));
        }
        let diff = diffs.concat();
        let paths: Vec<String> = writes
            .iter()
            .map(|(path, _, _)| fsx::display(path))
            .collect();
        let ask = gate::Ask {
            summary: format!(
                "Apply a patch to {} file(s): {}",
                paths.len(),
                paths.join(", ")
            ),
            diff: Some(diff.clone()),
            preset: gate::effective_preset(ctx),
            tool: "apply_patch",
        };
        if let Err(refusal) = gate::authorize(ctx, &self.0, &subjects, ask).await {
            return refusal;
        }
        let mut lease_paths: Vec<&PathBuf> = writes.iter().map(|(path, _, _)| path).collect();
        lease_paths.extend(plan.recased.iter().map(|(_, to)| to));
        lease_paths.sort();
        for path in lease_paths {
            if let Err(conflict) = gate::lease(ctx, path) {
                return conflict;
            }
        }
        if ctx.cancel.is_cancelled() {
            return gate::cancelled("apply_patch");
        }
        // Re-check every existing file right before the first write.
        for (path, before, _) in &writes {
            if before.is_some()
                && let Err(text) = self
                    .0
                    .versions
                    .check_message(&ctx.session_id, path, "change")
            {
                return ToolOutput::error(format!(
                    "patch verification failed: {text}\nNo files were changed."
                ));
            }
        }

        let trash = self
            .0
            .config
            .trash_dir
            .clone()
            .unwrap_or_else(|| fsx::default_trash_dir(&self.0.config.home));
        let mut done: Vec<String> = Vec::new();
        let mut warnings = String::new();
        for (path, before, after) in &writes {
            let shown = fsx::display(path);
            let result = match after {
                Some(bytes) => fsx::atomic_write(path, bytes, before.is_none())
                    .map_err(|error| format!("write {shown}: {error}")),
                None => {
                    // A delete is journaled first, so undo can always bring it back.
                    if let Some(warning) = gate::journal(ctx, path, before.as_deref(), None) {
                        warnings.push_str(&warning);
                    }
                    fsx::move_to_trash(path, &trash)
                        .map(|_| ())
                        .map_err(|error| format!("delete {shown}: {error}"))
                }
            };
            if let Err(error) = result {
                let completed = if done.is_empty() {
                    "none".to_string()
                } else {
                    done.join(", ")
                };
                return ToolOutput::error(format!(
                    "{error}. Completed before failure: {completed}"
                ));
            }
            if after.is_some()
                && let Some(warning) = gate::journal(ctx, path, before.as_deref(), after.as_deref())
            {
                warnings.push_str(&warning);
            }
            self.0.versions.refresh(&ctx.session_id, path);
            done.push(shown);
        }
        for (from, to) in &plan.recased {
            if let Err(error) = fs::rename(from, to) {
                return ToolOutput::error(format!(
                    "rename {} to {}: {error}. Completed before failure: {}",
                    fsx::display(from),
                    fsx::display(to),
                    done.join(", ")
                ));
            }
            self.0.versions.forget(&ctx.session_id, from);
            self.0.versions.refresh(&ctx.session_id, to);
        }
        let mut output = String::from("Success. Updated the following files:");
        for line in &plan.summary {
            output.push('\n');
            output.push_str(line);
        }
        output.push_str(&warnings);
        let first = paths.first().cloned().unwrap_or_default();
        ToolOutput::ok(output).with_detail(json!({
            "path": first,
            "paths": paths,
            "diff": diff,
        }))
    }
}

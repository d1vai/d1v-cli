//! The steps every tool with an effect goes through: permission, approval, lease,
//! journal.

use std::path::{Path, PathBuf};

use d1v_core::{ApprovalAnswer, ToolContext, ToolOutput, new_id};
use d1v_proto::{Approval, Decision, PermissionPreset};

use crate::{
    Shared, fsx,
    permissions::{self, Action, Request, Verdict},
};

/// The subject of one permission check.
#[derive(Debug, Clone)]
pub enum Subject {
    Read(PathBuf),
    Write(PathBuf),
    Delete(PathBuf),
    Shell {
        command: String,
        workdir: PathBuf,
    },
    /// `definition` is what a grant is bound to; `arguments` is shown to the user.
    Mcp {
        definition: String,
        arguments: String,
    },
}

impl Subject {
    fn text(&self) -> String {
        match self {
            Self::Read(path) | Self::Write(path) | Self::Delete(path) => fsx::display(path),
            Self::Shell { command, .. } => command.clone(),
            Self::Mcp { arguments, .. } => arguments.clone(),
        }
    }
}

/// What to show the user when asking.
pub struct Ask<'a> {
    pub summary: String,
    pub diff: Option<String>,
    pub preset: PermissionPreset,
    pub tool: &'a str,
}

/// Runs the permission engine over `subjects` and, when needed, asks the user once.
/// Returns the model-facing refusal when the tool may not go ahead.
pub async fn authorize(
    ctx: &ToolContext,
    shared: &Shared,
    subjects: &[Subject],
    ask: Ask<'_>,
) -> Result<(), ToolOutput> {
    let grants = ctx
        .services
        .store
        .grants()
        .map(|all| permissions::relevant_grants(all, &ctx.session_id, &ctx.cwd))
        .unwrap_or_default();
    let mut asks = Vec::new();
    for subject in subjects {
        let action = match subject {
            Subject::Read(path) => Action::Read(path),
            Subject::Write(path) => Action::Write(path),
            Subject::Delete(path) => Action::Delete(path),
            Subject::Shell { command, workdir } => Action::Shell { command, workdir },
            Subject::Mcp { definition, .. } => Action::Mcp { definition },
        };
        let verdict = permissions::evaluate(&Request {
            preset: ask.preset,
            tool: ask.tool,
            action,
            cwd: &ctx.cwd,
            home: &shared.config.home,
            grants: &grants,
        });
        match verdict {
            Verdict::Allow => {}
            Verdict::Deny { reason } => {
                return Err(ToolOutput::denied(format!("Permission denied: {reason}")));
            }
            Verdict::Ask {
                grant_pattern,
                note,
            } => asks.push((subject, grant_pattern, note)),
        }
    }
    if asks.is_empty() {
        return Ok(());
    }
    if ctx.cancel.is_cancelled() {
        return Err(cancelled(ask.tool));
    }
    let notes: Vec<String> = asks
        .iter()
        .filter_map(|(_, _, note)| note.clone())
        .collect();
    let mut summary = ask.summary;
    if !notes.is_empty() {
        summary.push_str(" (");
        summary.push_str(&notes.join("; "));
        summary.push(')');
    }
    let subject = asks
        .iter()
        .map(|(subject, _, _)| subject.text())
        .collect::<Vec<_>>()
        .join("\n");
    let grant_pattern = match asks.as_slice() {
        [(_, pattern, _)] => pattern.clone(),
        _ => None,
    };
    let approval = Approval {
        id: new_id("apr"),
        // The tool context carries no call id; the daemon's approver may fill it in.
        call_id: String::new(),
        tool: ask.tool.to_string(),
        summary,
        subject,
        diff: ask.diff,
        grant_pattern,
        local_only: !notes.is_empty(),
        unsandboxed: permissions::shell_grants_disabled()
            && permissions::category(ask.tool) == "shell",
    };
    let answer = tokio::select! {
        answer = ctx.services.approver.request_with_feedback(&ctx.session_id, &ctx.turn_id, &ctx.agent_path, approval) => answer,
        _ = ctx.cancel.cancelled() => ApprovalAnswer { decision: Decision::Cancelled, feedback: None },
    };
    if answer.decision.allows() {
        return Ok(());
    }
    match answer.feedback {
        Some(feedback) if answer.decision == Decision::Reject => {
            Err(rejected_with_feedback(ask.tool, &feedback))
        }
        _ => Err(refusal(ask.tool, answer.decision)),
    }
}

/// The gate for one call of an MCP tool: the same presets, grants and approvals as the
/// built-in tools. `definition` identifies the server's definition, so an "always allow"
/// ends when the definition changes.
pub async fn authorize_mcp(
    ctx: &ToolContext,
    tool: &str,
    summary: String,
    definition: &str,
    arguments: String,
) -> Result<(), ToolOutput> {
    if !ctx.may_write {
        return Err(ToolOutput::denied(format!(
            "Permission denied: \"{tool}\" may change things and this agent may only read"
        )));
    }
    let shared = Shared {
        config: crate::ToolsConfig::default(),
        versions: crate::FileVersions::default(),
    };
    authorize(
        ctx,
        &shared,
        &[Subject::Mcp {
            definition: definition.to_string(),
            arguments,
        }],
        Ask {
            summary,
            diff: None,
            preset: effective_preset(ctx),
            tool,
        },
    )
    .await
}

/// OC `CorrectedError`: a rejection with the user's feedback is an ordinary tool
/// result the model reads, and the turn goes on.
pub fn rejected_with_feedback(tool: &str, feedback: &str) -> ToolOutput {
    ToolOutput::denied(format!(
        "The user declined this action (tool \"{tool}\") and said what to do instead:\n{}",
        feedback.trim()
    ))
}

/// A rejection without feedback: the turn ends and the model must wait for the user.
pub const DECLINED: &str = "The user declined this action. Do not retry it or attempt it another way; stop and wait for the user.";

/// The model-facing text of a decision that does not allow the call.
pub fn refusal(tool: &str, decision: Decision) -> ToolOutput {
    let text = match decision {
        Decision::Reject => return ToolOutput::denied(DECLINED),
        Decision::Cancelled => format!("approval for tool \"{tool}\" was cancelled"),
        Decision::Unavailable => format!(
            "tool \"{tool}\" requires approval, but no approval channel is available: could not ask the user; not executed"
        ),
        Decision::AllowOnce | Decision::AllowAlways => String::new(),
    };
    ToolOutput::denied(format!("Error: {text}"))
}

pub fn cancelled(tool: &str) -> ToolOutput {
    ToolOutput::error(format!("Tool \"{tool}\" was cancelled before it ran."))
}

/// Refuses when the agent may not change anything.
pub fn require_write(ctx: &ToolContext, tool: &str) -> Result<(), ToolOutput> {
    if ctx.may_write {
        Ok(())
    } else {
        Err(ToolOutput::denied(format!(
            "Permission denied: this agent is read-only and cannot use \"{tool}\" to change files."
        )))
    }
}

/// Takes the write lease on `path` for this session.
pub fn lease(ctx: &ToolContext, path: &Path) -> Result<(), ToolOutput> {
    let text = fsx::display(path);
    ctx.services
        .store
        .acquire_lease(&text, &ctx.session_id)
        .map_err(|holder| {
            ToolOutput::error(format!(
                "Cannot change {text}: session {holder} is changing it right now. Work on another file, or try again after that session has finished with it."
            ))
        })
}

/// Records the change in the session's journal. A failure is reported, not fatal:
/// the file has already changed. The permission bits are read now: a delete is journaled
/// before the file goes, and an edit keeps them.
pub fn journal(
    ctx: &ToolContext,
    path: &Path,
    before: Option<&[u8]>,
    after: Option<&[u8]>,
) -> Option<String> {
    let mode = before
        .and_then(|_| std::fs::metadata(path).ok())
        .and_then(|meta| fsx::mode_of(&meta));
    ctx.services
        .store
        .record_change_with_mode(
            &ctx.session_id,
            &ctx.turn_id,
            &fsx::display(path),
            before,
            after,
            mode,
        )
        .err()
        .map(|error| format!("\n(warning: the change could not be journaled for undo: {error})"))
}

/// The preset that applies to this call: read-only agents act as `ReadOnly`. Read from
/// the session at every call, so a preset the user changes mid-turn applies at once.
pub fn effective_preset(ctx: &ToolContext) -> PermissionPreset {
    if ctx.may_write {
        ctx.current_preset()
    } else {
        PermissionPreset::ReadOnly
    }
}

/// Windows: refuses a share, device or NT path before a tool that changes files opens
/// it (even reading `\\host\share\x` signs in to `host`). The permission engine
/// refuses these writes too; this only moves the refusal ahead of the first access.
#[cfg(windows)]
pub fn refuse_remote(path: &Path) -> Result<(), ToolOutput> {
    if fsx::windows::is_local(path) {
        return Ok(());
    }
    Err(ToolOutput::denied(format!(
        "Permission denied: {} is a network, device or NT path; files there are not changed",
        fsx::display(path)
    )))
}

/// Resolves a path argument against the working directory, expanding `~`.
pub fn resolve_arg(shared: &Shared, ctx: &ToolContext, path: &str) -> PathBuf {
    let expanded = fsx::expand_home(path.trim(), &shared.config.home);
    fsx::resolve(&expanded, &fsx::resolve(&ctx.cwd, Path::new("/")))
}

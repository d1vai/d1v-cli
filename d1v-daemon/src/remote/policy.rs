//! What a remote connection may call (section 4 of `remote-control.md`). An allowlist:
//! a method not named here is refused, and so is anything that cannot be checked.
//! [`admit`] runs before dispatch, for every call of every remote connection.

use std::path::{Component, Path, PathBuf};

use d1v_core::{CoreError, Result, Store};
use d1v_proto::{
    ApprovalsRespondParams, CommandsExpandParams, CommandsListParams, Decision, FilesSearchParams,
    InboxItemRef, Mention, ModelsListParams, PermissionPreset, RemoteAccess, SessionRef,
    SessionsCreateParams, SessionsSendParams, SessionsSideParams, SessionsUpdateParams, TaskRef,
    methods,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use RemoteAccess::{Control, Full, View};

/// The least level that may call `method`; `None`: no device may.
pub fn minimum(method: &str) -> Option<RemoteAccess> {
    Some(match method {
        methods::HELLO
        | methods::REMOTE_SELF
        | methods::SESSIONS_LIST
        | methods::SESSIONS_GET
        | methods::EVENTS_SUBSCRIBE
        | methods::EVENTS_LIST
        | methods::TASKS_LIST
        | methods::TASKS_GET
        | methods::TASKS_TAIL
        | methods::INBOX_LIST
        | methods::MODELS_LIST
        | methods::USAGE_LIST => View,
        methods::SESSIONS_CREATE
        | methods::SESSIONS_SEND
        | methods::SESSIONS_INTERRUPT
        | methods::SESSIONS_UPDATE
        | methods::SESSIONS_ARCHIVE
        | methods::SESSIONS_COMPACT
        | methods::SESSIONS_FORK
        | methods::ACCOUNT_SWITCH
        | methods::SESSIONS_SIDE
        | methods::APPROVALS_RESPOND
        | methods::INBOX_CANCEL
        | methods::INBOX_PROMOTE
        | methods::TASKS_STOP
        | methods::FILES_SEARCH
        | methods::COMMANDS_LIST
        | methods::COMMANDS_EXPAND => Control,
        _ => return None,
    })
}

/// What `hello` lists for a device, sorted.
pub fn methods_for(access: Option<RemoteAccess>) -> Vec<String> {
    let mut names: Vec<String> = crate::rpc::all_methods()
        .iter()
        .filter(|method| minimum(method).is_some_and(|least| access >= Some(least)))
        .map(|method| method.to_string())
        .collect();
    names.sort();
    names
}

fn denied(message: &str) -> CoreError {
    CoreError::Denied(message.into())
}

const NEEDS_FULL: &str = "this needs Full Control: change this device's access on the computer, \
                          under Settings > Cloud Computer";

fn read<T: DeserializeOwned>(params: &Value) -> Result<T> {
    let params = if params.is_null() {
        json!({})
    } else {
        params.clone()
    };
    serde_json::from_value(params).map_err(|error| CoreError::Invalid(error.to_string()))
}

/// The session a background task belongs to.
pub type TaskOwner<'a> = &'a dyn Fn(&str) -> Result<String>;

/// Refuses or lets through one call. The returned params are what is dispatched: a
/// folder in them is replaced by its real path, so what was checked is what is used.
pub fn admit(
    access: Option<RemoteAccess>,
    method: &str,
    mut params: Value,
    store: &dyn Store,
    task_owner: TaskOwner,
) -> Result<Value> {
    let Some(access) = access else {
        return Err(denied("this device no longer has access to the computer"));
    };
    match minimum(method) {
        None => return Err(denied("this can only be done on the computer itself")),
        Some(least) if access < least => {
            return Err(denied(
                "this device may only view: change its access on the computer, under \
                 Settings > Cloud Computer",
            ));
        }
        Some(_) => {}
    }
    // Named fields only: a list would read as the same structs by position, and the
    // folder below could not be replaced in it.
    if !(params.is_null() || params.is_object()) {
        return Err(CoreError::Invalid("the params must be an object".into()));
    }
    let full = access >= Full;
    // A session in Full Access, and anything done to it, is for Full Control.
    let in_reach = |session_id: &str| -> Result<()> {
        if !full && store.session(session_id)?.preset == PermissionPreset::FullAccess {
            return Err(denied(NEEDS_FULL));
        }
        Ok(())
    };
    match method {
        methods::SESSIONS_CREATE => {
            let create: SessionsCreateParams = read(&params)?;
            if !full && create.preset == PermissionPreset::FullAccess {
                return Err(denied(NEEDS_FULL));
            }
            if let Some(parent) = &create.report_to {
                in_reach(parent)?;
            }
            params["cwd"] = json!(known_folder(&create.cwd, store)?);
        }
        methods::SESSIONS_UPDATE => {
            let update: SessionsUpdateParams = read(&params)?;
            if !full && update.preset == Some(PermissionPreset::FullAccess) {
                return Err(denied(NEEDS_FULL));
            }
            in_reach(&update.session_id)?;
        }
        methods::SESSIONS_SEND => {
            let send: SessionsSendParams = read(&params)?;
            in_reach(&send.session_id)?;
            if !send.attachments.is_empty() {
                return Err(denied("attachments cannot be sent from another device yet"));
            }
            let cwd = store.session(&send.session_id)?.cwd;
            for mention in &send.mentions {
                if let Mention::File { path, .. } = mention
                    && !inside(Path::new(&cwd), Path::new(path))
                {
                    return Err(denied(
                        "a mentioned file must be inside the session's folder",
                    ));
                }
            }
        }
        methods::SESSIONS_FORK
        | methods::SESSIONS_INTERRUPT
        | methods::SESSIONS_ARCHIVE
        | methods::SESSIONS_COMPACT => {
            in_reach(&read::<SessionRef>(&params)?.session_id)?;
        }
        methods::SESSIONS_SIDE => {
            in_reach(&read::<SessionsSideParams>(&params)?.session_id)?;
        }
        methods::INBOX_CANCEL | methods::INBOX_PROMOTE => {
            in_reach(&read::<InboxItemRef>(&params)?.session_id)?;
        }
        methods::TASKS_STOP => {
            in_reach(&task_owner(&read::<TaskRef>(&params)?.task_id)?)?;
        }
        methods::APPROVALS_RESPOND => {
            let respond: ApprovalsRespondParams = read(&params)?;
            if !full && respond.decision == Decision::AllowAlways {
                return Err(denied("\"Always allow\" needs Full Control"));
            }
            in_reach(&respond.session_id)?;
        }
        methods::FILES_SEARCH => {
            let search: FilesSearchParams = read(&params)?;
            params["cwd"] = json!(known_folder(&search.cwd, store)?);
        }
        methods::COMMANDS_LIST => {
            let list: CommandsListParams = read(&params)?;
            params["cwd"] = json!(known_folder(&list.cwd, store)?);
        }
        methods::COMMANDS_EXPAND => {
            let expand: CommandsExpandParams = read(&params)?;
            params["cwd"] = json!(known_folder(&expand.cwd, store)?);
        }
        methods::MODELS_LIST => {
            let list: ModelsListParams = read(&params)?;
            if let Some(cwd) = list.cwd {
                params["cwd"] = json!(known_folder(&cwd, store)?);
            }
        }
        _ => {}
    }
    Ok(params)
}

/// The real path, with symlinks and `..` resolved.
fn real(path: &Path) -> Option<PathBuf> {
    // Windows: a share is not opened just to look (it would send the user's credentials).
    #[cfg(windows)]
    if !d1v_tools::permissions::is_local_path(path) {
        return None;
    }
    let real = path.canonicalize().ok()?;
    #[cfg(windows)]
    let real = d1v_core::paths::simplify_verbatim(real);
    Some(real)
}

/// The real path of `cwd`, when it is the folder or project of a session this computer
/// already has.
fn known_folder(cwd: &str, store: &dyn Store) -> Result<String> {
    let refused =
        || denied("only folders that already have a session on the computer can be used from here");
    let path = Path::new(cwd);
    if !path.is_absolute() {
        return Err(refused());
    }
    let wanted = real(path).ok_or_else(refused)?;
    let known = store.sessions(true)?.iter().any(|session| {
        [Some(&session.cwd), session.project_root.as_ref()]
            .into_iter()
            .flatten()
            .any(|folder| real(Path::new(folder)).as_ref() == Some(&wanted))
    });
    match wanted.to_str() {
        Some(wanted) if known => Ok(wanted.to_string()),
        _ => Err(refused()),
    }
}

/// True when `path` (relative to `folder`, or absolute) stays inside it, symlinks
/// followed. A part that does not exist yet must be plain names.
fn inside(folder: &Path, path: &Path) -> bool {
    let Some(folder) = real(folder) else {
        return false;
    };
    if path.components().any(|part| part == Component::ParentDir) {
        return false;
    }
    let mut at = folder.join(path);
    loop {
        // Something is there (a dangling link too): it must resolve inside.
        if at.symlink_metadata().is_ok() {
            return real(&at).is_some_and(|at| at.starts_with(&folder));
        }
        if !at.pop() {
            return false;
        }
    }
}

#[cfg(test)]
#[path = "policy_tests.rs"]
mod tests;

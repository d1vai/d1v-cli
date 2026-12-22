//! Which MCP servers there are, and which of them may run.
//!
//! - The user's own: `<root>/mcp.json` (mode 0600), `{"mcpServers": {"name": {…}}}`.
//! - A project's: the nearest `.mcp.json` from the session's folder up to the repository
//!   root, in the same shape. It comes with the repository, so it is data: nothing in it
//!   runs or is contacted until the user approved that definition for that project.
//!
//! Approvals and switched-off project servers live in `<root>/mcp-state.json`.

use std::path::{Path, PathBuf};

use d1v_core::{CoreError, Result, now_ms};
use d1v_proto::{McpScope, Millis, SessionInfo};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::models::write_private;

pub const PROJECT_FILE: &str = ".mcp.json";
const MAX_FILE_BYTES: u64 = 256 * 1024;
const MAX_SERVERS: usize = 50;
const MASK: &str = "***";

#[derive(Debug, Clone, PartialEq)]
pub enum Transport {
    Stdio {
        command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
    },
    Http {
        url: String,
        headers: Vec<(String, String)>,
    },
}

/// One server as a file defines it, `${VAR}` not expanded yet.
#[derive(Debug, Clone, PartialEq)]
pub struct Definition {
    pub transport: Transport,
    /// How long one tool call may take, in milliseconds.
    pub timeout: Option<u64>,
}

/// Whether a server may be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    Allowed,
    PendingApproval,
    Disabled,
    Shadowed,
}

/// A server that applies to a folder.
#[derive(Debug, Clone)]
pub struct Configured {
    pub name: String,
    pub scope: McpScope,
    pub definition: std::result::Result<Definition, String>,
    /// For people: secrets masked.
    pub display: Value,
    pub fingerprint: String,
    pub source: PathBuf,
    /// What an approval is for (project servers).
    pub project: Option<String>,
    /// Where a stdio server runs.
    pub dir: PathBuf,
    pub standing: Standing,
}

/// A definition ready to use. Holds secrets: never logged, shown or stored.
pub struct Expanded {
    pub transport: Transport,
    pub secrets: Vec<String>,
}

fn strings(
    value: Option<&Value>,
    field: &str,
) -> std::result::Result<Vec<(String, String)>, String> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let Some(map) = value.as_object() else {
        return Err(format!("`{field}` must be an object of strings"));
    };
    map.iter()
        .map(|(key, value)| match value.as_str() {
            Some(text) => Ok((key.clone(), text.to_string())),
            None => Err(format!("`{field}.{key}` must be a string")),
        })
        .collect()
}

pub fn parse(value: &Value) -> std::result::Result<Definition, String> {
    let Some(map) = value.as_object() else {
        return Err("the definition must be an object".into());
    };
    let text = |field: &str| match map.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(Some(text.clone())),
        Some(_) => Err(format!("`{field}` must be a non-empty string")),
    };
    let command = text("command")?;
    let url = text("url")?;
    let kind = match text("type")?.as_deref() {
        None if command.is_some() => "stdio",
        None => "http",
        Some("stdio") => "stdio",
        Some("http" | "streamable-http" | "streamable_http") => "http",
        Some("sse") => {
            return Err(
                "the old HTTP+SSE transport is not supported; use the server's Streamable HTTP address with type \"http\"".into(),
            );
        }
        Some(other) => return Err(format!("unknown type \"{other}\"; use stdio or http")),
    };
    let transport = match (kind, command, url) {
        (_, Some(_), Some(_)) => return Err("give either `command` or `url`, not both".into()),
        ("stdio", Some(command), None) => Transport::Stdio {
            command,
            args: match map.get("args") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(args)) => args
                    .iter()
                    .map(|arg| arg.as_str().map(str::to_string))
                    .collect::<Option<_>>()
                    .ok_or("`args` must be a list of strings")?,
                Some(_) => return Err("`args` must be a list of strings".into()),
            },
            env: strings(map.get("env"), "env")?,
        },
        ("http", None, Some(url)) => Transport::Http {
            url,
            headers: strings(map.get("headers"), "headers")?,
        },
        ("stdio", ..) => return Err("`command` is missing".into()),
        _ => return Err("`command` or `url` is missing".into()),
    };
    let timeout = match map.get("timeout") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .filter(|ms| *ms > 0)
                .ok_or("`timeout` must be a number of milliseconds")?,
        ),
    };
    Ok(Definition { transport, timeout })
}

/// JSON with sorted keys, so the same definition always hashes the same.
fn canonical(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for key in keys {
                out.push_str(&Value::String(key.clone()).to_string());
                out.push(':');
                canonical(&map[key], out);
                out.push(',');
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for item in items {
                canonical(item, out);
                out.push(',');
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

pub fn hex_digest(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Everything in the definition counts, known field or not, except the on/off switch.
pub fn fingerprint(value: &Value) -> String {
    let mut value = value.clone();
    if let Some(map) = value.as_object_mut() {
        map.remove("disabled");
    }
    let mut text = String::new();
    canonical(&value, &mut text);
    hex_digest(&text)
}

fn looks_secret(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [
        "key",
        "token",
        "secret",
        "passw",
        "auth",
        "cookie",
        "credential",
        "pwd",
    ]
    .iter()
    .any(|word| name.contains(word))
}

/// `value` unless it is a literal secret; `${VAR}` references are shown.
fn mask(name: &str, value: &str) -> String {
    if looks_secret(name) && !value.contains("${") {
        MASK.into()
    } else {
        value.to_string()
    }
}

fn mask_url(url: &str) -> String {
    let (url, fragment) = url
        .split_once('#')
        .map_or((url, ""), |(url, rest)| (url, rest));
    let (base, query) = url
        .split_once('?')
        .map_or((url, None), |(b, q)| (b, Some(q)));
    let base = match base.split_once("://") {
        Some((scheme, rest)) => {
            let end = rest.find('/').unwrap_or(rest.len());
            match rest[..end].rfind('@') {
                Some(at) if !rest[..at].contains("${") => {
                    format!("{scheme}://{MASK}{}", &rest[at..])
                }
                _ => base.to_string(),
            }
        }
        None => base.to_string(),
    };
    let mut out = base;
    if let Some(query) = query {
        let parts: Vec<String> = query
            .split('&')
            .map(|part| match part.split_once('=') {
                Some((name, value)) => format!("{name}={}", mask(name, value)),
                None => part.to_string(),
            })
            .collect();
        out.push('?');
        out.push_str(&parts.join("&"));
    }
    if !fragment.is_empty() {
        out.push('#');
        out.push_str(fragment);
    }
    out
}

fn mask_args(args: &[Value]) -> Vec<Value> {
    let mut secret_next = false;
    args.iter()
        .map(|arg| {
            let Some(text) = arg.as_str() else {
                return arg.clone();
            };
            let hidden = std::mem::take(&mut secret_next) && !text.starts_with('-');
            if hidden {
                return json!(mask("token", text));
            }
            if text.starts_with('-') {
                if let Some((name, value)) = text.split_once('=') {
                    return json!(format!("{name}={}", mask(name, value)));
                }
                secret_next = looks_secret(text);
            }
            if text.contains("://") {
                return json!(mask_url(text));
            }
            arg.clone()
        })
        .collect()
}

/// The definition for people: what looks like a literal secret is masked, characters
/// that could disguise the text (bidirectional controls, zero width) are spelled out.
pub fn display(value: &Value) -> Value {
    let mut value = value.clone();
    if let Some(map) = value.as_object_mut() {
        for field in ["env", "headers"] {
            if let Some(entries) = map.get_mut(field).and_then(Value::as_object_mut) {
                for (name, value) in entries.iter_mut() {
                    if let Some(text) = value.as_str() {
                        *value = json!(mask(name, text));
                    }
                }
            }
        }
        if let Some(args) = map.get("args").and_then(Value::as_array) {
            map.insert("args".into(), Value::Array(mask_args(args)));
        }
        if let Some(url) = map.get("url").and_then(Value::as_str) {
            map.insert("url".into(), json!(mask_url(url)));
        }
    }
    reveal(value)
}

fn reveal(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(visible(&text)),
        Value::Array(items) => items.into_iter().map(reveal).collect(),
        Value::Object(map) => map
            .into_iter()
            .map(|(key, value)| (visible(&key), reveal(value)))
            .collect::<Map<_, _>>()
            .into(),
        other => other,
    }
}

pub fn visible(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{feff}' => format!("<U+{:04X}>", c as u32),
            c if c.is_control() => format!("<U+{:04X}>", c as u32),
            c => c.to_string(),
        })
        .collect()
}

/// Variables whose values are not secrets, and too common to hide from output.
const PLAIN_VARS: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "USERNAME",
    "USERPROFILE",
    "PATH",
    "PWD",
    "SHELL",
    "LANG",
    "TERM",
    "TMPDIR",
    "TEMP",
    "TMP",
    "HOSTNAME",
    "APPDATA",
    "LOCALAPPDATA",
];
/// Shorter values are not hidden: they would match ordinary text.
const MIN_SECRET: usize = 6;

/// Expands `${VAR}` and `${VAR:-default}`; an unset variable without a default is an
/// error that names the variable only.
fn expand(
    text: &str,
    lookup: &dyn Fn(&str) -> Option<String>,
    secrets: &mut Vec<String>,
) -> std::result::Result<String, String> {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        let Some(len) = rest[start..].find('}') else {
            break;
        };
        out.push_str(&rest[..start]);
        let inner = &rest[start + 2..start + len];
        let (name, default) = match inner.split_once(":-") {
            Some((name, default)) => (name, Some(default)),
            None => (inner, None),
        };
        let valid = !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !valid {
            return Err(format!("\"${{{inner}}}\" is not a variable reference"));
        }
        match (lookup(name).filter(|value| !value.is_empty()), default) {
            (Some(value), _) => {
                out.push_str(&value);
                if !PLAIN_VARS.contains(&name) {
                    secrets.push(value);
                }
            }
            (None, Some(default)) => out.push_str(default),
            (None, None) => {
                return Err(format!("the environment variable {name} is not set"));
            }
        }
        rest = &rest[start + len + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

impl Definition {
    pub fn expand(
        &self,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> std::result::Result<Expanded, String> {
        let mut secrets = Vec::new();
        let pairs = |pairs: &[(String, String)],
                     secrets: &mut Vec<String>|
         -> std::result::Result<Vec<(String, String)>, String> {
            pairs
                .iter()
                .map(|(name, value)| {
                    let value = expand(value, lookup, secrets)?;
                    if looks_secret(name) {
                        secrets.push(value.clone());
                        // `Bearer abc`: the token alone counts too.
                        secrets.extend(value.split_whitespace().last().map(str::to_string));
                    }
                    Ok((name.clone(), value))
                })
                .collect()
        };
        let transport = match &self.transport {
            Transport::Stdio { command, args, env } => {
                let env = pairs(env, &mut secrets)?;
                let mut secret_next = false;
                let args = args
                    .iter()
                    .map(|arg| {
                        let value = expand(arg, lookup, &mut secrets)?;
                        if std::mem::take(&mut secret_next) && !value.starts_with('-') {
                            secrets.push(value.clone());
                        } else if value.starts_with('-') {
                            match value.split_once('=') {
                                Some((name, value)) if looks_secret(name) => {
                                    secrets.push(value.to_string());
                                }
                                Some(_) => {}
                                None => secret_next = looks_secret(&value),
                            }
                        }
                        Ok(value)
                    })
                    .collect::<std::result::Result<_, String>>()?;
                Transport::Stdio {
                    command: expand(command, lookup, &mut secrets)?,
                    args,
                    env,
                }
            }
            Transport::Http { url, headers } => {
                let headers = pairs(headers, &mut secrets)?;
                let url = expand(url, lookup, &mut secrets)?;
                if let Some((_, query)) = url.split_once('?') {
                    for (name, value) in query.split('&').filter_map(|part| part.split_once('=')) {
                        if looks_secret(name) {
                            secrets.push(value.to_string());
                        }
                    }
                }
                Transport::Http { url, headers }
            }
        };
        secrets.retain(|secret| secret.len() >= MIN_SECRET);
        // Longest first, so a secret inside another does not break up the longer one.
        secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
        secrets.dedup();
        Ok(Expanded { transport, secrets })
    }
}

pub fn redact(text: &str, secrets: &[String]) -> String {
    let mut text = text.to_string();
    for secret in secrets {
        if text.contains(secret.as_str()) {
            text = text.replace(secret.as_str(), MASK);
        }
    }
    text
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct Approved {
    project: String,
    name: String,
    fingerprint: String,
    approved_at: Millis,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct Off {
    project: String,
    name: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct State {
    #[serde(default)]
    approvals: Vec<Approved>,
    #[serde(default)]
    disabled: Vec<Off>,
}

/// The files. Callers serialize writers with a lock of their own.
pub struct Files {
    pub user: PathBuf,
    state: PathBuf,
}

fn read_json(path: &Path) -> Result<Option<Value>> {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let fail = |what: String| CoreError::Invalid(format!("{}: {what}", path.display()));
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return Err(fail("not a file, or too large".into()));
    }
    let text = std::fs::read_to_string(path)?;
    // The error is not quoted from the file: only where it is.
    serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map(Some)
        .map_err(|error| {
            fail(format!(
                "not valid JSON (line {}, column {})",
                error.line(),
                error.column()
            ))
        })
}

fn servers_of(path: &Path, value: Value) -> Result<Map<String, Value>> {
    let mut value = value;
    match value.get_mut("mcpServers").map(Value::take) {
        Some(Value::Object(map)) if map.len() <= MAX_SERVERS => Ok(map),
        Some(Value::Object(_)) => Err(CoreError::Invalid(format!(
            "{}: more than {MAX_SERVERS} servers",
            path.display()
        ))),
        None if value.as_object().is_some_and(Map::is_empty) => Ok(Map::new()),
        _ => Err(CoreError::Invalid(format!(
            "{}: \"mcpServers\" must be an object",
            path.display()
        ))),
    }
}

/// The top of the repository `dir` is in, if any.
fn repository_top(dir: &Path) -> Option<&Path> {
    dir.ancestors().find(|dir| dir.join(".git").exists())
}

/// The nearest `.mcp.json` at or above `cwd` inside its repository.
fn project_file(cwd: &Path) -> Option<PathBuf> {
    let top = repository_top(cwd).unwrap_or(cwd);
    cwd.ancestors()
        .take_while(|dir| dir.starts_with(top))
        .map(|dir| dir.join(PROJECT_FILE))
        .find(|path| path.exists())
}

fn canonical_dir(dir: &Path) -> PathBuf {
    d1v_core::paths::simplify_verbatim(dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf()))
}

/// What an approval is for: the folder of the file. In a worktree the daemon made for a
/// session, the same folder of the original repository, so each new worktree does not
/// ask again for a definition that did not change.
fn project_of(dir: &Path, session: Option<&SessionInfo>) -> String {
    let dir = canonical_dir(dir);
    if let Some(session) = session
        && session.worktree
        && let Some(root) = &session.project_root
        && let Some(top) = repository_top(&dir)
        && let Ok(relative) = dir.strip_prefix(top)
    {
        let root = canonical_dir(Path::new(root));
        let original = if relative.as_os_str().is_empty() {
            root
        } else {
            root.join(relative)
        };
        return original.to_string_lossy().into_owned();
    }
    dir.to_string_lossy().into_owned()
}

impl Files {
    pub fn new(root: &Path) -> Self {
        Self {
            user: root.join("mcp.json"),
            state: root.join("mcp-state.json"),
        }
    }

    fn state(&self) -> Result<State> {
        match read_json(&self.state)? {
            Some(value) => serde_json::from_value(value)
                .map_err(|_| CoreError::Invalid(format!("{} is damaged", self.state.display()))),
            None => Ok(State::default()),
        }
    }

    fn write(path: &Path, value: &impl Serialize) -> Result<()> {
        let text = serde_json::to_string_pretty(value)
            .map_err(|error| CoreError::Other(error.to_string()))?;
        write_private(path, text.as_bytes())
    }

    /// The servers that apply to `cwd`, the user's first, and the files that could not
    /// be read. Reads the files every time, so an edit counts from the next turn. Without
    /// `include_project` the project's file is not even looked for.
    pub fn configured(
        &self,
        cwd: Option<&Path>,
        session: Option<&SessionInfo>,
        include_project: bool,
    ) -> (Vec<Configured>, Vec<String>) {
        let mut errors = Vec::new();
        let mut out: Vec<Configured> = Vec::new();
        let load = |path: &Path, errors: &mut Vec<String>| {
            read_json(path)
                .and_then(|value| value.map_or(Ok(Map::new()), |value| servers_of(path, value)))
                .unwrap_or_else(|error| {
                    errors.push(error.to_string());
                    Map::new()
                })
        };
        let home = cwd.unwrap_or(Path::new("/"));
        for (name, value) in load(&self.user, &mut errors) {
            let off = value["disabled"].as_bool().unwrap_or(false);
            out.push(Configured {
                standing: if off {
                    Standing::Disabled
                } else {
                    Standing::Allowed
                },
                definition: parse(&value),
                display: display(&value),
                fingerprint: fingerprint(&value),
                source: self.user.clone(),
                project: None,
                dir: home.to_path_buf(),
                scope: McpScope::User,
                name,
            });
        }
        let Some(file) = cwd.filter(|_| include_project).and_then(project_file) else {
            return (out, errors);
        };
        // Unreadable state approves nothing.
        let state = self.state().unwrap_or_else(|error| {
            errors.push(error.to_string());
            State::default()
        });
        let dir = file.parent().unwrap_or(home).to_path_buf();
        let project = project_of(&dir, session);
        for (name, value) in load(&file, &mut errors) {
            let print = fingerprint(&value);
            let standing = if out.iter().any(|user| user.name == name) {
                Standing::Shadowed
            } else if value["disabled"].as_bool().unwrap_or(false) || state.is_off(&project, &name)
            {
                Standing::Disabled
            } else if state.is_approved(&project, &name, &print) {
                Standing::Allowed
            } else {
                Standing::PendingApproval
            };
            out.push(Configured {
                standing,
                definition: parse(&value),
                display: display(&value),
                fingerprint: print,
                source: file.clone(),
                project: Some(project.clone()),
                dir: dir.clone(),
                scope: McpScope::Project,
                name,
            });
        }
        (out, errors)
    }

    /// Checked again right before a server starts: a project server needs an approval on
    /// file for exactly this definition.
    pub fn may_start(&self, server: &Configured) -> bool {
        match (&server.scope, &server.project) {
            (McpScope::User, _) => server.standing == Standing::Allowed,
            (McpScope::Project, Some(project)) => self.state().is_ok_and(|state| {
                state.is_approved(project, &server.name, &server.fingerprint)
                    && !state.is_off(project, &server.name)
            }),
            (McpScope::Project, None) => false,
        }
    }

    pub fn approve(&self, project: &str, name: &str, fingerprint: &str) -> Result<()> {
        let mut state = self.state()?;
        state
            .approvals
            .retain(|entry| !(entry.project == project && entry.name == name));
        state.approvals.push(Approved {
            project: project.into(),
            name: name.into(),
            fingerprint: fingerprint.into(),
            approved_at: now_ms(),
        });
        Self::write(&self.state, &state)
    }

    /// False when there was nothing to take back.
    pub fn revoke(&self, project: &str, name: &str) -> Result<bool> {
        let mut state = self.state()?;
        let before = state.approvals.len();
        state
            .approvals
            .retain(|entry| !(entry.project == project && entry.name == name));
        if state.approvals.len() == before {
            return Ok(false);
        }
        Self::write(&self.state, &state).map(|()| true)
    }

    pub fn set_project_enabled(&self, project: &str, name: &str, enabled: bool) -> Result<()> {
        let mut state = self.state()?;
        state
            .disabled
            .retain(|entry| !(entry.project == project && entry.name == name));
        if !enabled {
            state.disabled.push(Off {
                project: project.into(),
                name: name.into(),
            });
        }
        Self::write(&self.state, &state)
    }

    /// Changes the user's file, keeping whatever else is in it. A file that does not
    /// parse is refused rather than overwritten.
    fn edit_user<T>(&self, change: impl FnOnce(&mut Map<String, Value>) -> Result<T>) -> Result<T> {
        let mut file = read_json(&self.user)?.unwrap_or_else(|| json!({}));
        let mut servers = servers_of(&self.user, file.clone())?;
        let result = change(&mut servers)?;
        file["mcpServers"] = Value::Object(servers);
        Self::write(&self.user, &file)?;
        Ok(result)
    }

    pub fn add_user(&self, name: &str, definition: &Value, replace: bool) -> Result<()> {
        let valid = (1..=32).contains(&name.len())
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !valid {
            return Err(CoreError::Invalid(
                "a server name is 1 to 32 letters, digits, `-` or `_`".into(),
            ));
        }
        parse(definition).map_err(CoreError::Invalid)?;
        self.edit_user(|servers| {
            if servers.contains_key(name) && !replace {
                return Err(CoreError::Conflict(format!(
                    "there is already an MCP server named {name}"
                )));
            }
            if servers.len() >= MAX_SERVERS && !servers.contains_key(name) {
                return Err(CoreError::Invalid(format!(
                    "there are already {MAX_SERVERS} MCP servers"
                )));
            }
            servers.insert(name.to_string(), definition.clone());
            Ok(())
        })
    }

    pub fn remove_user(&self, name: &str) -> Result<()> {
        self.edit_user(|servers| {
            servers
                .remove(name)
                .map(|_| ())
                .ok_or_else(|| CoreError::NotFound(format!("MCP server {name}")))
        })
    }

    pub fn set_user_enabled(&self, name: &str, enabled: bool) -> Result<()> {
        self.edit_user(|servers| {
            let server = servers
                .get_mut(name)
                .and_then(Value::as_object_mut)
                .ok_or_else(|| CoreError::NotFound(format!("MCP server {name}")))?;
            if enabled {
                server.remove("disabled");
            } else {
                server.insert("disabled".into(), json!(true));
            }
            Ok(())
        })
    }
}

impl State {
    fn is_approved(&self, project: &str, name: &str, fingerprint: &str) -> bool {
        self.approvals.iter().any(|entry| {
            entry.project == project && entry.name == name && entry.fingerprint == fingerprint
        })
    }

    fn is_off(&self, project: &str, name: &str) -> bool {
        self.disabled
            .iter()
            .any(|entry| entry.project == project && entry.name == name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(name: &str) -> Option<String> {
        match name {
            "API_TOKEN" => Some("tok-123456".into()),
            "HOME" => Some("/home/ada".into()),
            _ => None,
        }
    }

    #[test]
    fn definitions_are_parsed_strictly() {
        let stdio = parse(&json!({"command": "npx", "args": ["-y", "x"], "env": {"A": "b"}}));
        assert_eq!(
            stdio.unwrap().transport,
            Transport::Stdio {
                command: "npx".into(),
                args: vec!["-y".into(), "x".into()],
                env: vec![("A".into(), "b".into())],
            }
        );
        let http =
            parse(&json!({"type": "http", "url": "https://x.test/mcp", "timeout": 5})).unwrap();
        assert_eq!(http.timeout, Some(5));
        for bad in [
            json!("npx"),
            json!({}),
            json!({"command": "x", "url": "https://x.test"}),
            json!({"type": "sse", "url": "https://x.test"}),
            json!({"type": "stdio", "url": "https://x.test"}),
            json!({"command": "x", "args": "y"}),
            json!({"command": "x", "args": [1]}),
            json!({"command": "x", "env": {"A": 1}}),
            json!({"command": "x", "timeout": 0}),
        ] {
            assert!(parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn any_change_of_the_definition_changes_its_fingerprint() {
        let base = json!({"command": "a", "args": ["1", "2"], "env": {"X": "1", "Y": "2"}});
        let same: Value = serde_json::from_str(
            r#"{"env":{"Y":"2","X":"1"},"args":["1","2"],"command":"a","disabled":true}"#,
        )
        .unwrap();
        assert_eq!(fingerprint(&base), fingerprint(&same));
        for other in [
            json!({"command": "a", "args": ["12"], "env": {"X": "1", "Y": "2"}}),
            json!({"command": "a", "args": ["1", "2"], "env": {"X": "1", "Y": "3"}}),
            json!({"command": "a", "args": ["1", "2"], "env": {"X": "1", "Y": "2"}, "cwd": "/"}),
        ] {
            assert_ne!(fingerprint(&base), fingerprint(&other));
        }
    }

    #[test]
    fn expansion_reports_names_and_remembers_secrets() {
        let definition = parse(&json!({
            "url": "https://x.test/${REGION:-eu}/mcp",
            "headers": {"Authorization": "Bearer ${API_TOKEN}", "X-Home": "${HOME}"}
        }))
        .unwrap();
        let expanded = definition.expand(&env).unwrap();
        let Transport::Http { url, headers } = &expanded.transport else {
            panic!()
        };
        assert_eq!(url, "https://x.test/eu/mcp");
        assert!(headers.contains(&("Authorization".into(), "Bearer tok-123456".into())));
        assert_eq!(
            redact(
                "sent Bearer tok-123456 (tok-123456) from /home/ada",
                &expanded.secrets
            ),
            "sent *** (***) from /home/ada"
        );
        let missing = parse(&json!({"command": "x", "args": ["${NOPE}"]})).unwrap();
        let error = missing.expand(&env).err().unwrap();
        assert_eq!(error, "the environment variable NOPE is not set");
        assert!(
            parse(&json!({"command": "${bad name}"}))
                .unwrap()
                .expand(&env)
                .is_err()
        );
    }

    #[test]
    fn what_people_see_has_no_literal_secrets() {
        let shown = display(&json!({
            "command": "srv", "args": ["--api-key", "sk-live-1", "--token=abc", "--port", "80"],
            "env": {"GITHUB_TOKEN": "ghp_1", "MODE": "fast\u{202e}", "OTHER_KEY": "${API_TOKEN}"}
        }));
        assert_eq!(
            shown["args"],
            json!(["--api-key", "***", "--token=***", "--port", "80"])
        );
        assert_eq!(
            shown["env"],
            json!({"GITHUB_TOKEN": "***", "MODE": "fast<U+202E>", "OTHER_KEY": "${API_TOKEN}"})
        );
        let shown = display(&json!({"url": "https://ada:pw@x.test/mcp?api_key=1&q=2"}));
        assert_eq!(shown["url"], "https://***@x.test/mcp?api_key=***&q=2");
    }

    #[test]
    fn a_project_server_is_pending_until_exactly_it_is_approved() {
        let root = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let sub = repo.path().join("a/b");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir(repo.path().join(".git")).unwrap();
        let file = repo.path().join(PROJECT_FILE);
        std::fs::write(&file, r#"{"mcpServers":{"db":{"command":"db"}}}"#).unwrap();
        let files = Files::new(root.path());
        let one = || files.configured(Some(&sub), None, true).0.remove(0);
        let first = one();
        assert_eq!(first.standing, Standing::PendingApproval);
        assert!(!files.may_start(&first));
        let project = first.project.clone().unwrap();
        files.approve(&project, "db", &first.fingerprint).unwrap();
        assert!(files.may_start(&one()));
        assert_eq!(one().standing, Standing::Allowed);

        // Another definition, another project, another name: each asks.
        std::fs::write(
            &file,
            r#"{"mcpServers":{"db":{"command":"db","args":["-x"]}}}"#,
        )
        .unwrap();
        assert_eq!(one().standing, Standing::PendingApproval);
        assert!(!files.may_start(&one()));
        assert!(!files.may_start(&Configured {
            project: Some("/x".into()),
            ..first.clone()
        }));
        assert!(!files.may_start(&Configured {
            name: "db2".into(),
            ..first.clone()
        }));

        // Switched off beats approved; the user's server of that name beats both.
        files.set_project_enabled(&project, "db", false).unwrap();
        assert_eq!(one().standing, Standing::Disabled);
        assert!(!files.may_start(&first));
        files.set_project_enabled(&project, "db", true).unwrap();
        files
            .add_user("db", &json!({"command": "mine"}), false)
            .unwrap();
        let (both, _) = files.configured(Some(&sub), None, true);
        assert_eq!(both[1].standing, Standing::Shadowed);

        // Damaged state approves nothing, and is not overwritten.
        files.remove_user("db").unwrap();
        std::fs::write(root.path().join("mcp-state.json"), "{").unwrap();
        assert_eq!(one().standing, Standing::PendingApproval);
        assert!(!files.may_start(&first));
        assert!(files.approve(&project, "db", &first.fingerprint).is_err());
    }

    #[test]
    fn project_servers_are_only_read_when_asked_for() {
        let root = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let files = Files::new(root.path());
        files
            .add_user("mine", &json!({"command": "x"}), false)
            .unwrap();
        let file = project.path().join(PROJECT_FILE);
        std::fs::write(&file, r#"{"mcpServers":{"db":{"command":"db"}}}"#).unwrap();
        let names = |include| -> Vec<String> {
            let (servers, _) = files.configured(Some(project.path()), None, include);
            servers.into_iter().map(|server| server.name).collect()
        };
        assert_eq!(names(true), ["mine", "db"]);
        assert_eq!(names(false), ["mine"]);
        // Not opened at all: a broken one is no error.
        std::fs::write(&file, "{").unwrap();
        let errors = |include| files.configured(Some(project.path()), None, include).1;
        assert_eq!(errors(true).len(), 1);
        assert!(errors(false).is_empty());
    }

    #[test]
    fn the_users_file_is_private_and_keeps_what_it_does_not_know() {
        let root = tempfile::tempdir().unwrap();
        let files = Files::new(root.path());
        std::fs::write(&files.user, r#"{"other":1,"mcpServers":{}}"#).unwrap();
        files
            .add_user("a", &json!({"command": "x"}), false)
            .unwrap();
        assert!(
            files
                .add_user("a", &json!({"command": "y"}), false)
                .is_err()
        );
        files.add_user("a", &json!({"command": "y"}), true).unwrap();
        files.set_user_enabled("a", false).unwrap();
        assert_eq!(
            files.configured(None, None, true).0[0].standing,
            Standing::Disabled
        );
        files.set_user_enabled("a", true).unwrap();
        assert!(d1v_core::secure::is_private(&files.user).unwrap());
        let text = std::fs::read_to_string(&files.user).unwrap();
        assert!(text.contains("\"other\""));
        assert!(
            files
                .add_user("a b", &json!({"command": "x"}), false)
                .is_err()
        );
        assert!(files.remove_user("nope").is_err());
        std::fs::write(&files.user, "{oops").unwrap();
        assert!(
            files
                .add_user("b", &json!({"command": "x"}), false)
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(&files.user).unwrap(), "{oops");
        assert_eq!(files.configured(None, None, true).1.len(), 1);
    }
}

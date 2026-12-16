//! d1v Jobs (`https://jobs.d1v.ai`): delayed HTTP callbacks and project crons.
//!
//! The Worker speaks its own API (contract: `d1v-jobs/docs/CONTRACT.md`), authenticated with the
//! project's `D1V_JOBS_TOKEN` rather than the d1v account credential. `d1v cron` and `d1v jobs`
//! share the client, token resolution and error mapping in this module.

pub mod config;
pub mod cron;
pub mod job;

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::Args;
use reqwest::Method;
use serde_json::{Map, Value, json};
use url::Url;

use crate::text::{Field, Fields, Line, Render, RenderContext, Span, Table, TableRow};
use crate::token::TokenSource as _;
use crate::{Context, Result, theme, workspace};

pub const DEFAULT_API_URL: &str = "https://jobs.d1v.ai/v1";
pub const TOKEN_KEY: &str = "D1V_JOBS_TOKEN";
pub const API_URL_KEY: &str = "D1V_JOBS_API_URL";

const ENSURE_HINT: &str = "Log in (`d1v auth login`) and run inside the project directory (or pass \
     --project-id) so d1v can enable Jobs and read D1V_JOBS_TOKEN; or pass --token / set D1V_JOBS_TOKEN.";

/// Connection options shared by every `d1v cron` and `d1v jobs` subcommand.
#[derive(Args, Clone, Debug, Default)]
pub struct JobsConnArgs {
    /// Jobs API token [default: D1V_JOBS_TOKEN from the environment, .env.local, .env, or the project env]
    #[arg(long, global = true, value_name = "TOKEN")]
    pub token: Option<String>,
    /// Project directory holding .env, .env.local and d1v.json [default: current directory]
    #[arg(long, global = true, value_name = "DIR")]
    pub dir: Option<PathBuf>,
    /// Project ID used to fetch D1V_JOBS_TOKEN from the project env when it is not set locally
    #[arg(long, global = true, value_name = "ID")]
    pub project_id: Option<String>,
}

impl JobsConnArgs {
    pub fn dir(&self) -> Result<PathBuf> {
        match &self.dir {
            Some(dir) => Ok(dir.clone()),
            None => Ok(std::env::current_dir()?),
        }
    }
}

/// Errors from the d1v Jobs Worker or from local checks done before calling it.
#[derive(Debug, thiserror::Error)]
pub enum JobsError {
    /// The Worker answered with an error envelope or a non-2xx status.
    #[error("d1v Jobs: {message}")]
    Api {
        status: u16,
        code: Option<String>,
        message: String,
        details: Option<Value>,
        /// What to do about it, written by the Worker.
        hint: Option<String>,
        retry_after: Option<String>,
    },
    #[error("d1v Jobs request failed: {0}")]
    Network(#[source] reqwest::Error),
    #[error("{0}")]
    MissingToken(String),
    #[error("{}", .0.join("; "))]
    Validation(Vec<String>),
    #[error("invalid response from d1v Jobs: {0}")]
    InvalidResponse(String),
}

impl JobsError {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Api { .. } | Self::InvalidResponse(_) => "jobs_api",
            Self::Network(_) => "network",
            Self::MissingToken(_) => "config",
            Self::Validation(_) => "validation",
        }
    }

    pub fn is_network(&self) -> bool {
        matches!(self, Self::Network(_))
    }

    /// Worker error code (`HOST_NOT_ALLOWED`, `PLAN_LIMIT`, ...) or a local equivalent.
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Api { code, .. } => code.as_deref(),
            Self::MissingToken(_) => Some("JOBS_TOKEN_MISSING"),
            Self::Validation(_) => Some("VALIDATION_FAILED"),
            _ => None,
        }
    }

    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Api { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// Worker `details`, plus `retry_after` when the Worker sent that header.
    pub fn details(&self) -> Option<Value> {
        match self {
            Self::Api {
                details,
                retry_after,
                ..
            } => match (details.clone(), retry_after) {
                (details, None) => details,
                (Some(Value::Object(mut map)), Some(retry)) => {
                    map.insert("retry_after".into(), json!(retry));
                    Some(Value::Object(map))
                }
                (None, Some(retry)) => Some(json!({ "retry_after": retry })),
                (Some(other), Some(_)) => Some(other),
            },
            Self::Validation(errors) => Some(json!({ "errors": errors })),
            _ => None,
        }
    }

    pub fn hint(&self) -> Option<String> {
        match self {
            Self::MissingToken(_) => Some(ENSURE_HINT.to_string()),
            Self::Network(_) => {
                Some("Check D1V_JOBS_API_URL and your network connection.".to_string())
            }
            Self::Api {
                code,
                details,
                hint,
                retry_after,
                ..
            } => {
                // The Worker knows more about the failure than the per-code texts below.
                if let Some(hint) = hint {
                    return Some(hint.clone());
                }
                let detail = |key: &str| {
                    details
                        .as_ref()
                        .and_then(|value| value.get(key))
                        .map(display_value)
                };
                match code.as_deref()? {
                    "UNAUTHORIZED" => Some(
                        "D1V_JOBS_TOKEN was rejected. Run `d1v project ensure jobs` and refresh .env (`d1v pull`)."
                            .to_string(),
                    ),
                    "HOST_NOT_ALLOWED" => Some(format!(
                        "Allowed hosts: {}. Use --path, or a URL on one of these hosts.",
                        detail("allowedHosts").unwrap_or_else(|| "-".into())
                    )),
                    "PLAN_LIMIT" => Some(format!(
                        "Plan {} allows {}, got {}. See `d1v user plan`.",
                        detail("plan").unwrap_or_else(|| "?".into()),
                        detail("limit").unwrap_or_else(|| "?".into()),
                        detail("value").unwrap_or_else(|| "?".into()),
                    )),
                    "QUOTA_EXCEEDED" => Some(
                        "Included deliveries are used up and billing is blocked; top up the project's billing wallet."
                            .to_string(),
                    ),
                    "RATE_LIMITED" => Some(match retry_after {
                        Some(retry) => format!("Retry after {retry} seconds."),
                        None => "Retry later.".to_string(),
                    }),
                    "NOT_FOUND" => Some(
                        "A cron is addressed by its id or its name (`d1v cron ls`); a job by its id (`d1v jobs ls`)."
                            .to_string(),
                    ),
                    _ => None,
                }
            }
            _ => None,
        }
    }
}

fn display_value(value: &Value) -> String {
    match value {
        Value::Null => "-".to_string(),
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .map(display_value)
            .collect::<Vec<_>>()
            .join(", "),
        other => other.to_string(),
    }
}

/// Where the Jobs token came from (reported in debug logs and tests).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TokenOrigin {
    Flag,
    Env,
    DotEnvLocal,
    DotEnv,
    ProjectEnv,
}

/// Process environment plus the project directory's `.env.local` and `.env`, in that order of
/// precedence (`.env.local` overrides `.env`, as in Next.js and Vite).
pub struct LocalEnv {
    layers: Vec<(TokenOrigin, HashMap<String, String>)>,
}

impl LocalEnv {
    pub fn load(dir: &Path, env: impl Fn(&str) -> Option<String>) -> Self {
        let process = [TOKEN_KEY, API_URL_KEY]
            .into_iter()
            .filter_map(|key| env(key).map(|value| (key.to_string(), value)))
            .collect();
        let file = |name: &str| {
            std::fs::read_to_string(dir.join(name))
                .map(|content| workspace::parse_env_content(&content))
                .unwrap_or_default()
        };
        Self {
            layers: vec![
                (TokenOrigin::Env, process),
                (TokenOrigin::DotEnvLocal, file(".env.local")),
                (TokenOrigin::DotEnv, file(".env")),
            ],
        }
    }

    pub fn get(&self, key: &str) -> Option<(String, TokenOrigin)> {
        self.layers.iter().find_map(|(source, values)| {
            values
                .get(key)
                .map(|value| value.trim())
                .filter(|value| !value.is_empty())
                .map(|value| (value.to_string(), *source))
        })
    }
}

/// Token and API URL resolved from the flag and local sources only.
pub fn resolve_local(
    flag: Option<&str>,
    local: &LocalEnv,
) -> (Option<(String, TokenOrigin)>, Option<String>) {
    let token = flag
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| (value.to_string(), TokenOrigin::Flag))
        .or_else(|| local.get(TOKEN_KEY));
    let api_url = local.get(API_URL_KEY).map(|(value, _)| value);
    (token, api_url)
}

/// Resolves the Jobs token and API URL, then builds a client.
///
/// Order: `--token`, `D1V_JOBS_TOKEN` in the environment, `.env.local`, `.env`, then the project
/// env fetched through the d1v API (needs `d1v auth login` and a resolvable project id).
pub async fn connect(ctx: &Context, conn: &JobsConnArgs) -> Result<JobsClient> {
    let dir = conn.dir()?;
    let local = LocalEnv::load(&dir, |key| std::env::var(key).ok());
    let (mut token, mut api_url) = resolve_local(conn.token.as_deref(), &local);

    if token.is_none() {
        let project_id = resolve_project_id(conn, &dir).ok().flatten();
        match fetch_project_env(ctx, project_id.as_deref()).await {
            Ok(mut remote) => {
                if !has_value(&remote, TOKEN_KEY)
                    && let Some(project_id) = project_id.as_deref()
                {
                    // Jobs is free to turn on and only adds three variables, so enable it here
                    // instead of sending the agent off to run `d1v project ensure jobs` first.
                    remote = enable_jobs(ctx, project_id, &dir).await?;
                }
                token = remote
                    .get(TOKEN_KEY)
                    .filter(|value| !value.trim().is_empty())
                    .map(|value| (value.trim().to_string(), TokenOrigin::ProjectEnv));
                if api_url.is_none() {
                    api_url = remote
                        .get(API_URL_KEY)
                        .filter(|value| !value.trim().is_empty())
                        .cloned();
                }
                if token.is_none() {
                    return Err(JobsError::MissingToken(
                        "D1V_JOBS_TOKEN is not set for this project (d1v Jobs is not enabled yet)"
                            .to_string(),
                    )
                    .into());
                }
            }
            Err(reason) => {
                return Err(JobsError::MissingToken(format!(
                    "D1V_JOBS_TOKEN not found in --token, the environment, .env.local or .env ({reason})"
                ))
                .into());
            }
        }
    }

    let (token, source) = token.expect("token resolved above");
    tracing::debug!(?source, "resolved d1v Jobs token");
    JobsClient::new(api_url.as_deref().unwrap_or(DEFAULT_API_URL), &token)
}

fn has_value(vars: &HashMap<String, String>, key: &str) -> bool {
    vars.get(key).is_some_and(|value| !value.trim().is_empty())
}

/// Variables d1v Jobs provisions, with the comment written above each one in `.env`.
const JOBS_ENV: [(&str, &str); 3] = [
    (API_URL_KEY, "d1v Jobs API base URL (already ends in /v1)"),
    (
        TOKEN_KEY,
        "d1v Jobs token (live; used in every environment)",
    ),
    (
        "D1V_CRON_SECRET",
        "Signs every d1v Jobs delivery; verify it in your callback handlers",
    ),
];

/// Turns d1v Jobs on for the project, re-reads the project env, and writes the three Jobs
/// variables into `<dir>/.env` when the directory already has one.
async fn enable_jobs(
    ctx: &Context,
    project_id: &str,
    dir: &Path,
) -> Result<HashMap<String, String>> {
    ctx.output.hint(&format!(
        "d1v Jobs is not enabled for project {project_id} yet; enabling it (free, adds D1V_JOBS_API_URL, D1V_JOBS_TOKEN and D1V_CRON_SECRET)"
    ));
    let result = ctx
        .client
        .project(project_id)
        .integrations()
        .ensure()
        .newapi(false)
        .database(false)
        .pay(false)
        .storage(false)
        .resend(false)
        .analytics(false)
        .jobs(true)
        .call()
        .await?;
    if let Some(error) = result
        .jobs
        .error
        .as_deref()
        .filter(|e| !e.trim().is_empty())
    {
        return Err(JobsError::MissingToken(format!(
            "enabling d1v Jobs for project {project_id} failed: {error}"
        ))
        .into());
    }
    let remote = fetch_project_env(ctx, Some(project_id))
        .await
        .map_err(JobsError::MissingToken)?;
    if dir.join(".env").is_file() {
        let variables = JOBS_ENV
            .iter()
            .filter_map(|(key, description)| {
                remote
                    .get(*key)
                    .filter(|v| !v.trim().is_empty())
                    .map(
                        |value| d1v_api::api::projects::ProvisionedEnvironmentVariable {
                            key: (*key).to_string(),
                            value: value.trim().to_string(),
                            description: Some((*description).to_string()),
                            integration: "jobs".to_string(),
                            ..Default::default()
                        },
                    )
            })
            .collect::<Vec<_>>();
        let written = workspace::merge_provisioned_env(dir, &variables)?;
        ctx.output.hint(&format!(
            "Enabled d1v Jobs and wrote {written} variables to {}",
            dir.join(".env").display()
        ));
    } else {
        ctx.output.hint(&format!(
            "Enabled d1v Jobs for project {project_id}. Run `d1v pull` to add its variables to .env."
        ));
    }
    Ok(remote)
}

/// Reads the project env through the d1v API. Returns a short reason when that is not possible.
async fn fetch_project_env(
    ctx: &Context,
    project_id: Option<&str>,
) -> std::result::Result<HashMap<String, String>, String> {
    let Some(project_id) = project_id else {
        return Err("no project id: pass --project-id, set D1V_PROJECT_ID, or bind the directory with `d1v init`".into());
    };
    if !matches!(ctx.tokens.lookup(), Ok(Some(_))) {
        return Err(format!(
            "not logged in to d1v, so the env of project {project_id} could not be read"
        ));
    }
    let vars = ctx
        .client
        .project(project_id)
        .env()
        .vars(true)
        .await
        .map_err(|err| format!("reading the env of project {project_id} failed: {err}"))?;
    Ok(vars
        .into_iter()
        .filter_map(|var| var.value.map(|value| (var.key, value)))
        .collect())
}

fn resolve_project_id(conn: &JobsConnArgs, dir: &Path) -> Result<Option<String>> {
    if let Some(id) = conn
        .project_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        return Ok(Some(id.to_string()));
    }
    if let Some(id) = workspace::resolve_env_project_id(Some(dir))? {
        return Ok(Some(id));
    }
    if let Some(id) = std::env::var("D1V_PROJECT_ID")
        .ok()
        .filter(|id| !id.trim().is_empty())
    {
        return Ok(Some(id));
    }
    if dir.exists() {
        return workspace::resolve_bound_project_id(Some(dir));
    }
    Ok(None)
}

/// Minimal client for the d1v Jobs public API (`/v1`).
pub struct JobsClient {
    http: reqwest::Client,
    base: Url,
    token: String,
}

impl JobsClient {
    pub fn new(api_url: &str, token: &str) -> Result<Self> {
        let base = Url::parse(api_url.trim())
            .map_err(|err| anyhow::anyhow!("invalid {API_URL_KEY} {api_url:?}: {err}"))?;
        if base.cannot_be_a_base() {
            return Err(anyhow::anyhow!("invalid {API_URL_KEY} {api_url:?}").into());
        }
        let http = reqwest::Client::builder()
            .user_agent(concat!("d1v-cli/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(JobsError::Network)?;
        Ok(Self {
            http,
            base,
            token: token.to_string(),
        })
    }

    pub fn base_url(&self) -> &str {
        self.base.as_str()
    }

    /// `{base}/{segments...}`, each segment percent-encoded (ids and idempotency keys).
    pub fn url(&self, segments: &[&str]) -> Url {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .expect("base URL checked in new()")
            .pop_if_empty()
            .extend(segments);
        url
    }

    /// Sends one request and unwraps the `{ success, data }` envelope.
    pub async fn request(
        &self,
        method: Method,
        segments: &[&str],
        query: &[(&str, String)],
        body: Option<&Value>,
    ) -> std::result::Result<Value, JobsError> {
        let mut request = self
            .http
            .request(method, self.url(segments))
            .bearer_auth(&self.token)
            .header("accept", "application/json");
        if !query.is_empty() {
            request = request.query(query);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await.map_err(JobsError::Network)?;
        let status = response.status();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let text = response.text().await.map_err(JobsError::Network)?;
        parse_envelope(status.as_u16(), &text, retry_after)
    }
}

/// Turns a Worker response into `data` or a [`JobsError`].
pub fn parse_envelope(
    status: u16,
    text: &str,
    retry_after: Option<String>,
) -> std::result::Result<Value, JobsError> {
    let parsed: Option<Value> = serde_json::from_str(text).ok();
    let ok_status = (200..300).contains(&status);
    if let Some(Value::Object(map)) = &parsed {
        let success = map.get("success").and_then(Value::as_bool);
        if ok_status && success != Some(false) {
            return Ok(map.get("data").cloned().unwrap_or(Value::Null));
        }
        if success == Some(false) || !ok_status {
            let message = map
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| format!("HTTP {status}"));
            return Err(JobsError::Api {
                status,
                code: map.get("code").and_then(Value::as_str).map(str::to_string),
                message,
                details: map.get("details").cloned().filter(|value| !value.is_null()),
                hint: map
                    .get("hint")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|hint| !hint.is_empty())
                    .map(str::to_string),
                retry_after,
            });
        }
    }
    if ok_status {
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        return Err(JobsError::InvalidResponse(snippet(text)));
    }
    Err(JobsError::Api {
        status,
        code: None,
        message: format!("HTTP {status}: {}", snippet(text)),
        details: None,
        hint: None,
        retry_after,
    })
}

fn snippet(text: &str) -> String {
    let trimmed = text.trim();
    let mut out: String = trimmed.chars().take(200).collect();
    if trimmed.chars().count() > 200 {
        out.push('…');
    }
    out
}

/// Parses `10s`, `5m`, `1h`, `2d`, `1h30m` or plain seconds into seconds.
pub fn parse_duration_secs(input: &str) -> std::result::Result<u64, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("empty duration".into());
    }
    if let Ok(seconds) = input.parse::<u64>() {
        return Ok(seconds);
    }
    let mut total: u64 = 0;
    let mut number = String::new();
    for ch in input.chars() {
        if ch.is_ascii_digit() {
            number.push(ch);
            continue;
        }
        let unit = match ch {
            's' => 1,
            'm' => 60,
            'h' => 3_600,
            'd' => 86_400,
            'w' => 604_800,
            _ => return Err(format!("invalid duration {input:?}: unknown unit {ch:?}")),
        };
        let value: u64 = number
            .parse()
            .map_err(|_| format!("invalid duration {input:?}: expected a number before {ch:?}"))?;
        total = total.saturating_add(value.saturating_mul(unit));
        number.clear();
    }
    if !number.is_empty() {
        return Err(format!(
            "invalid duration {input:?}: missing unit after {number} (use s, m, h or d)"
        ));
    }
    Ok(total)
}

/// `--body` value: JSON when it parses, otherwise sent as a plain string.
pub fn parse_body(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_string()))
}

// ---------- rendering helpers ----------

pub(crate) fn field_str(value: &Value, key: &str) -> String {
    value
        .get(key)
        .map(display_value)
        .unwrap_or_else(|| "-".into())
}

/// Lists may come back as `T[]` or `{ items: T[], nextCursor }`.
pub(crate) fn list_items(data: &Value) -> (Vec<Value>, Option<String>) {
    match data {
        Value::Array(items) => (items.clone(), None),
        Value::Object(map) => (
            map.get("items")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            map.get("nextCursor")
                .and_then(Value::as_str)
                .map(str::to_string),
        ),
        _ => (Vec::new(), None),
    }
}

/// Key/value view of one object (a job, a cron) for text output.
pub(crate) struct ObjectView<'a> {
    pub title: Option<String>,
    pub value: &'a Value,
}

impl Render for ObjectView<'_> {
    fn render(&self, ctx: &mut RenderContext<'_>) -> io::Result<()> {
        if let Some(title) = &self.title {
            Line::styled(title.clone(), theme::ansi::success()).render(ctx)?;
            writeln!(ctx.writer)?;
        }
        let Some(map) = self.value.as_object() else {
            return writeln!(ctx.writer, "{}", display_value(self.value));
        };
        let fields = map.iter().map(|(key, value)| {
            let rendered = match value {
                Value::Object(_) => value.to_string(),
                other => display_value(other),
            };
            Field::new(
                Span::styled(key.clone(), theme::ansi::label()),
                Line::styled(rendered, theme::ansi::value()),
            )
        });
        Fields::new(fields.collect::<Vec<_>>())
            .indent(if self.title.is_some() { 2 } else { 0 })
            .render(ctx)
    }
}

/// Table of objects with the given `(header, key)` columns.
pub(crate) struct ListView<'a> {
    pub items: &'a [Value],
    pub columns: &'a [(&'static str, &'static str)],
    pub empty: &'static str,
    pub next_cursor: Option<&'a str>,
}

impl Render for ListView<'_> {
    fn render(&self, ctx: &mut RenderContext<'_>) -> io::Result<()> {
        if self.items.is_empty() {
            return writeln!(ctx.writer, "{}", self.empty);
        }
        let header_style = theme::ansi::label();
        let rows = self.items.iter().map(|item| {
            TableRow::new(
                self.columns
                    .iter()
                    .map(|(_, key)| field_str(item, key))
                    .collect::<Vec<_>>(),
            )
        });
        Table::new(rows)
            .header(TableRow::new(
                self.columns
                    .iter()
                    .map(|(header, _)| Line::styled(*header, header_style))
                    .collect::<Vec<_>>(),
            ))
            .border_style(theme::ansi::border())
            .render(ctx)?;
        if let Some(cursor) = self.next_cursor {
            writeln!(ctx.writer, "More: --cursor {cursor}")?;
        }
        Ok(())
    }
}

/// Plain one-line message for text output.
pub(crate) struct MessageView(pub String);

impl Render for MessageView {
    fn render(&self, ctx: &mut RenderContext<'_>) -> io::Result<()> {
        writeln!(ctx.writer, "{}", self.0)
    }
}

/// Builds a JSON object from `(key, Option<value>)` pairs, skipping `None`.
pub(crate) fn object<I>(pairs: I) -> Value
where
    I: IntoIterator<Item = (&'static str, Option<Value>)>,
{
    let map: Map<String, Value> = pairs
        .into_iter()
        .filter_map(|(key, value)| value.map(|value| (key.to_string(), value)))
        .collect();
    Value::Object(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;
    use httpmock::Method::{GET, POST};
    use httpmock::MockServer;

    fn write(dir: &Path, name: &str, content: &str) {
        std::fs::write(dir.join(name), content).unwrap();
    }

    #[test]
    fn token_resolution_order() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        write(
            dir,
            ".env",
            "D1V_JOBS_TOKEN=from_env_file\nD1V_JOBS_API_URL=https://dotenv/v1\n",
        );
        write(
            dir,
            ".env.local",
            "export D1V_JOBS_TOKEN=\"from_env_local\"\n",
        );

        let no_env = |_: &str| None;
        let with_env = |key: &str| (key == TOKEN_KEY).then(|| "from_process".to_string());

        // --token wins over everything.
        let local = LocalEnv::load(dir, with_env);
        let (token, url) = resolve_local(Some("from_flag"), &local);
        assert_eq!(token, Some(("from_flag".into(), TokenOrigin::Flag)));
        assert_eq!(url.as_deref(), Some("https://dotenv/v1"));

        // Process env beats files.
        let (token, _) = resolve_local(None, &local);
        assert_eq!(token, Some(("from_process".into(), TokenOrigin::Env)));

        // .env.local beats .env.
        let local = LocalEnv::load(dir, no_env);
        let (token, _) = resolve_local(Some("  "), &local);
        assert_eq!(
            token,
            Some(("from_env_local".into(), TokenOrigin::DotEnvLocal))
        );

        std::fs::remove_file(dir.join(".env.local")).unwrap();
        let local = LocalEnv::load(dir, no_env);
        let (token, _) = resolve_local(None, &local);
        assert_eq!(token, Some(("from_env_file".into(), TokenOrigin::DotEnv)));

        // Nothing local: the caller falls back to the project env.
        let empty = tempfile::tempdir().unwrap();
        let local = LocalEnv::load(empty.path(), no_env);
        assert_eq!(resolve_local(None, &local), (None, None));
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration_secs("10s"), Ok(10));
        assert_eq!(parse_duration_secs("90"), Ok(90));
        assert_eq!(parse_duration_secs("1h30m"), Ok(5_400));
        assert_eq!(parse_duration_secs("2d"), Ok(172_800));
        assert!(parse_duration_secs("10").is_ok());
        assert!(parse_duration_secs("10x").is_err());
        assert!(parse_duration_secs("1h30").is_err());
        assert!(parse_duration_secs("").is_err());
    }

    #[test]
    fn body_is_json_or_string() {
        assert_eq!(parse_body(r#"{"a":1}"#), json!({"a": 1}));
        assert_eq!(parse_body("hello"), json!("hello"));
    }

    #[test]
    fn url_encodes_segments() {
        let client = JobsClient::new("https://jobs.d1v.ai/v1/", "t").unwrap();
        assert_eq!(
            client.url(&["jobs", "by-key", "booking 1/2"]).as_str(),
            "https://jobs.d1v.ai/v1/jobs/by-key/booking%201%2F2"
        );
    }

    #[test]
    fn envelope_parsing() {
        assert_eq!(
            parse_envelope(200, r#"{"success":true,"data":{"id":"job_1"}}"#, None).unwrap(),
            json!({"id": "job_1"})
        );
        let err = parse_envelope(502, "<html>bad gateway</html>", None).unwrap_err();
        assert_eq!(err.status(), Some(502));
        assert_eq!(err.code(), None);
        assert!(err.to_string().contains("bad gateway"));
    }

    #[tokio::test]
    async fn worker_error_maps_into_json_error_contract() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/jobs")
                .header("authorization", "Bearer jobs_live_abc");
            then.status(400)
                .header("content-type", "application/json")
                .json_body(json!({
                    "success": false,
                    "error": "host evil.com is not allowed",
                    "code": "HOST_NOT_ALLOWED",
                    "details": {"allowedHosts": ["app.example.com", "xyz.vercel.app"]}
                }));
        });
        let client = JobsClient::new(&server.url("/v1"), "jobs_live_abc").unwrap();
        let err = client
            .request(
                Method::POST,
                &["jobs"],
                &[],
                Some(&json!({"url": "https://evil.com"})),
            )
            .await
            .unwrap_err();
        mock.assert();

        let json = Error::from(err).to_json();
        assert_eq!(json["kind"], "jobs_api");
        assert_eq!(json["code"], "HOST_NOT_ALLOWED");
        assert_eq!(json["status"], 400);
        assert_eq!(
            json["details"]["allowedHosts"],
            json!(["app.example.com", "xyz.vercel.app"])
        );
        assert_eq!(json["exit_code"], 1);
        assert!(json["error"].as_str().unwrap().contains("evil.com"));
        assert!(
            json["hint"]
                .as_str()
                .unwrap()
                .contains("app.example.com, xyz.vercel.app")
        );
    }

    #[tokio::test]
    async fn worker_hint_wins_over_the_built_in_text() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/v1/crons/publish");
            then.status(404).json_body(json!({
                "success": false,
                "error": "cron publish not found",
                "code": "NOT_FOUND",
                "hint": "This project has crons named cleanup, digest."
            }));
        });
        server.mock(|when, then| {
            when.method(GET).path("/v1/jobs/job_1");
            then.status(404).json_body(json!({
                "success": false, "error": "job not found", "code": "NOT_FOUND", "hint": " "
            }));
        });
        let client = JobsClient::new(&server.url("/v1"), "t").unwrap();
        let err = client
            .request(Method::GET, &["crons", "publish"], &[], None)
            .await
            .unwrap_err();
        let json = Error::from(err).to_json();
        assert_eq!(json["code"], "NOT_FOUND");
        assert_eq!(
            json["hint"],
            "This project has crons named cleanup, digest."
        );

        // No usable hint from the Worker: the built-in text for the code is the fallback.
        let err = client
            .request(Method::GET, &["jobs", "job_1"], &[], None)
            .await
            .unwrap_err();
        let hint = err.hint().unwrap();
        assert!(hint.contains("id or its name"), "{hint}");
    }

    #[tokio::test]
    async fn rate_limit_keeps_retry_after() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/v1/crons");
            then.status(429)
                .header("retry-after", "120")
                .json_body(json!({
                    "success": false, "error": "too many requests",
                    "code": "RATE_LIMITED"
                }));
        });
        let client = JobsClient::new(&server.url("/v1"), "t").unwrap();
        let err = client
            .request(Method::GET, &["crons"], &[], None)
            .await
            .unwrap_err();
        let json = Error::from(err).to_json();
        assert_eq!(json["code"], "RATE_LIMITED");
        assert_eq!(json["details"]["retry_after"], "120");
        assert!(json["hint"].as_str().unwrap().contains("120"));
    }

    #[test]
    fn missing_token_is_a_config_error_with_ensure_hint() {
        let json = Error::from(JobsError::MissingToken("no token".into())).to_json();
        assert_eq!(json["kind"], "config");
        assert_eq!(json["code"], "JOBS_TOKEN_MISSING");
        assert!(json["hint"].as_str().unwrap().contains("d1v auth login"));
    }
}

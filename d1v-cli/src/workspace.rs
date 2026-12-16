use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context as AnyhowContext, anyhow};
use clap::{Args, ValueEnum};
use d1v_api::api::projects::{CreateProjectResponse, LocalImportFile};
use d1v_api::{GitHubProjectCliAccess, GitHubProjectGitCredential, PullWorkspaceRequest};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::Context;
use crate::error::Result;
use crate::text::{Field, Fields, Line, Span, Text};
use crate::theme;
use crate::token::TokenSource;
use crate::ui::{Confirm, Select, SelectOption};

const WORKSPACE_DIR: &str = ".d1v";
const WORKSPACE_FILE: &str = "project.json";
const IGNORE_FILE: &str = ".d1vignore";
const IGNORE_PROFILE_VERSION: u32 = 1;
const COMMIT_SUMMARY_PROMPT_MAX_CHARS: usize = 24_000;

const DEFAULT_EXCLUDED_DIRS: &[&str] = &[
    ".git",
    ".next",
    ".d1v",
    ".venv",
    "__pycache__",
    "build",
    "coverage",
    "dist",
    "node_modules",
    "target",
    "venv",
];

const DEFAULT_EXCLUDED_FILES: &[&str] = &[".DS_Store"];

#[derive(Args)]
pub struct InitArgs {
    /// Local directory to initialize as a d1v workspace
    #[arg(default_value = ".")]
    pub path: PathBuf,
    /// Override the stored project name
    #[arg(long)]
    pub name: Option<String>,
    /// Bind an existing remote project id without validating it
    #[arg(long)]
    pub project_id: Option<String>,
    /// Overwrite an existing local workspace binding
    #[arg(long)]
    pub force: bool,
    /// Preview the scan and binding result without writing files
    #[arg(long)]
    pub dry_run: bool,
    /// Initialization mode (defaults to environment-only outside an interactive terminal)
    #[arg(long, value_enum, conflicts_with = "environment_only")]
    pub mode: Option<InitMode>,
    /// Create only a cloud development environment; do not upload local files
    #[arg(long, conflicts_with = "mode")]
    pub environment_only: bool,
    /// Disable the D1V PAI-compatible OpenAI API and project key
    #[arg(long)]
    pub no_pai: bool,
    /// Disable project file storage credentials and public URL
    #[arg(long)]
    pub no_storage: bool,
    /// Enable Pay checkout API and default product
    #[arg(long)]
    pub pay: bool,
    /// Enable the dedicated Postgres database and credentials
    #[arg(long)]
    pub database: bool,
    /// Disable Resend email login and transactional email credentials
    #[arg(long)]
    pub no_email: bool,
}

#[derive(Debug, Clone, Copy, Default, ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InitMode {
    #[default]
    EnvironmentOnly,
    ImportAutoDeploy,
    ImportNoDeploy,
}

/// Default template for `d1v create`.
pub const DEFAULT_CREATE_TEMPLATE: &str = "d1v-community/remix-neon-auth-pay";

#[derive(Args)]
pub struct CreateArgs {
    /// App name; also used as the new local directory name
    pub app_name: String,
    /// Template repo, short name or full name (see `d1v project templates`)
    #[arg(long, short = 't')]
    pub template: Option<String>,
    /// Parent directory for the new app directory
    #[arg(long, default_value = ".")]
    pub dir: PathBuf,
    /// Target organization ID; omit for a personal project
    #[arg(long)]
    pub organization_id: Option<u64>,
    /// Do not enable the dedicated Postgres database
    #[arg(long)]
    pub no_database: bool,
    /// Do not enable Pay checkout API
    #[arg(long)]
    pub no_pay: bool,
    /// Disable the D1V PAI-compatible OpenAI API and project key
    #[arg(long)]
    pub no_pai: bool,
    /// Disable project file storage credentials and public URL
    #[arg(long)]
    pub no_storage: bool,
    /// Disable Resend email login and transactional email credentials
    #[arg(long)]
    pub no_email: bool,
}

#[derive(Args)]
pub struct PullArgs {
    /// Resolve workspace metadata from this path instead of the current directory
    #[arg(long)]
    pub path: Option<PathBuf>,
    /// Preview pull readiness only; no files are written
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Args)]
pub struct PushArgs {
    /// Resolve workspace metadata from this path instead of the current directory
    #[arg(long)]
    pub path: Option<PathBuf>,
    /// Preview push readiness only; no network changes are made
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceMetadata {
    pub version: u32,
    pub project_id: Option<String>,
    pub workspace_id: Option<String>,
    pub project_name: String,
    pub root_path: String,
    pub framework: Option<String>,
    pub package_manager: Option<String>,
    pub remote_revision: Option<String>,
    pub last_pull_revision: Option<String>,
    pub last_push_revision: Option<String>,
    pub created_by_cli_version: String,
    pub ignore_profile_version: u32,
    pub bound_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize)]
struct InitResultJson<'a> {
    metadata: &'a WorkspaceMetadata,
    scan: &'a ScanSummary,
    wrote_binding: bool,
    mode: InitMode,
    enabled_integrations: &'a [String],
    environment_variables_written: usize,
}

#[derive(Debug, Clone, Serialize)]
struct SyncResultJson<'a> {
    operation: &'a str,
    metadata: &'a WorkspaceMetadata,
    repository_full_name: Option<&'a str>,
    local_branch: Option<&'a str>,
    remote_branch: Option<&'a str>,
    git_ready: bool,
    dirty: bool,
    can_sync: bool,
    status: &'a str,
}

#[derive(Debug, Clone)]
struct CommitSummaryInput {
    status: String,
    unstaged_stat: String,
    staged_stat: String,
    unstaged_patch: String,
    staged_patch: String,
    raw_diff: String,
}

#[derive(Debug, Clone, Default, Serialize)]
struct ScanSummary {
    included_files: usize,
    excluded_files: usize,
    included_bytes: u64,
    excluded_bytes: u64,
    framework: Option<String>,
    package_manager: Option<String>,
    risky_files: Vec<String>,
    included_samples: Vec<String>,
    excluded_samples: Vec<String>,
}

struct InitResultView<'a> {
    metadata: &'a WorkspaceMetadata,
    scan: &'a ScanSummary,
    wrote_binding: bool,
    mode: InitMode,
    enabled_integrations: &'a [String],
    environment_variables_written: usize,
}

impl crate::text::Render for InitResultView<'_> {
    fn render(&self, ctx: &mut crate::text::RenderContext<'_>) -> std::io::Result<()> {
        let title = if self.wrote_binding {
            "Initialized local workspace"
        } else {
            "Scanned local workspace"
        };

        Text::new()
            .line(Line::styled(title.to_string(), theme::ansi::success()))
            .render(ctx)?;

        Fields::new([
            field("Project", &self.metadata.project_name),
            field("Path", &self.metadata.root_path),
            field_opt("Project ID", self.metadata.project_id.as_deref()),
            field_opt("Framework", self.metadata.framework.as_deref()),
            field_opt("Package manager", self.metadata.package_manager.as_deref()),
            field("Included files", &self.scan.included_files.to_string()),
            field("Excluded files", &self.scan.excluded_files.to_string()),
            field("Included bytes", &self.scan.included_bytes.to_string()),
            field(
                "Mode",
                match self.mode {
                    InitMode::EnvironmentOnly => "environment_only",
                    InitMode::ImportAutoDeploy => "import_auto_deploy",
                    InitMode::ImportNoDeploy => "import_no_deploy",
                },
            ),
            field(
                "Cloud variables written",
                &self.environment_variables_written.to_string(),
            ),
        ])
        .indent(2)
        .render(ctx)?;

        if !self.enabled_integrations.is_empty() {
            writeln!(ctx.writer)?;
            Fields::new([field(
                "Enabled integrations",
                &self.enabled_integrations.join(", "),
            )])
            .indent(2)
            .render(ctx)?;
        }

        if !self.scan.risky_files.is_empty() {
            writeln!(ctx.writer)?;
            Text::new()
                .line(Line::styled("Warnings".to_string(), theme::ansi::warning()))
                .render(ctx)?;
            Fields::new(self.scan.risky_files.iter().map(|path| {
                Field::new(
                    Span::styled("Risk", theme::ansi::label()),
                    Line::styled(path.clone(), theme::ansi::value()),
                )
            }))
            .indent(2)
            .render(ctx)?;
        }

        Ok(())
    }
}

struct SyncResultView<'a> {
    operation: &'a str,
    metadata: &'a WorkspaceMetadata,
    repository_full_name: Option<&'a str>,
    local_branch: Option<&'a str>,
    remote_branch: Option<&'a str>,
    git_ready: bool,
    dirty: bool,
    can_sync: bool,
    status: &'a str,
}

#[derive(Debug, Clone)]
struct PaiConfig {
    base_url: String,
    api_key: String,
    model: Option<String>,
}

#[derive(Debug, Serialize)]
struct ChatCompletionsRequest<'a> {
    model: &'a str,
    messages: Vec<ChatMessage<'a>>,
    max_tokens: u32,
    stream: bool,
}

#[derive(Debug, Serialize)]
struct ChatMessage<'a> {
    role: &'a str,
    content: &'a str,
}

#[derive(Debug, Deserialize)]
struct ChatCompletionsResponse {
    choices: Vec<ChatChoice>,
}

#[derive(Debug, Deserialize)]
struct ChatChoice {
    message: ChatChoiceMessage,
}

#[derive(Debug, Deserialize)]
struct ChatChoiceMessage {
    content: String,
}

#[derive(Debug, Deserialize)]
struct ModelsResponse {
    data: Vec<ModelItem>,
}

#[derive(Debug, Deserialize)]
struct ModelItem {
    id: String,
}

impl crate::text::Render for SyncResultView<'_> {
    fn render(&self, ctx: &mut crate::text::RenderContext<'_>) -> std::io::Result<()> {
        let style = if self.can_sync {
            theme::ansi::success()
        } else {
            theme::ansi::warning()
        };

        Text::new()
            .line(Line::styled(self.status.to_string(), style))
            .render(ctx)?;

        Fields::new([
            field("Operation", self.operation),
            field("Project", &self.metadata.project_name),
            field("Path", &self.metadata.root_path),
            field_opt("Project ID", self.metadata.project_id.as_deref()),
            field_opt("Repository", self.repository_full_name),
            field_opt("Local branch", self.local_branch),
            field_opt("Remote branch", self.remote_branch),
            field("Git ready", if self.git_ready { "true" } else { "false" }),
            field("Dirty", if self.dirty { "true" } else { "false" }),
            field("Sync ready", if self.can_sync { "true" } else { "false" }),
        ])
        .indent(2)
        .render(ctx)
    }
}

fn field(label: &'static str, value: &str) -> Field {
    Field::new(
        Span::styled(label, theme::ansi::label()),
        Line::styled(value.to_string(), theme::ansi::value()),
    )
}

fn field_opt(label: &'static str, value: Option<&str>) -> Field {
    field(label, value.unwrap_or("-"))
}

pub async fn init(ctx: &Context, args: InitArgs) -> Result<()> {
    let root = fs::canonicalize(&args.path)
        .with_context(|| format!("failed to resolve {}", args.path.display()))?;

    if !root.is_dir() {
        return Err(anyhow!("{} is not a directory", root.display()).into());
    }

    let metadata_path = workspace_file_path(&root);
    let existing_metadata = (!args.force && metadata_path.exists())
        .then(|| read_workspace_metadata(&root))
        .transpose()?;

    let scan = scan_workspace(&root)?;
    let now = Timestamp::now().to_string();
    let project_name = args.name.clone().unwrap_or_else(|| {
        root.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    });

    let existing_project_id = args
        .project_id
        .clone()
        .or(resolve_env_project_id(Some(&root))?)
        .or_else(|| {
            existing_metadata
                .as_ref()
                .and_then(|metadata| metadata.project_id.clone())
        });
    let mut metadata = existing_metadata.unwrap_or_else(|| WorkspaceMetadata {
        version: 1,
        project_id: existing_project_id.clone(),
        workspace_id: None,
        project_name,
        root_path: root.display().to_string(),
        framework: scan.framework.clone(),
        package_manager: scan.package_manager.clone(),
        remote_revision: None,
        last_pull_revision: None,
        last_push_revision: None,
        created_by_cli_version: env!("CARGO_PKG_VERSION").to_string(),
        ignore_profile_version: IGNORE_PROFILE_VERSION,
        bound_at: now.clone(),
        updated_at: now.clone(),
    });
    metadata.project_id = existing_project_id;
    metadata.project_name = args.name.clone().unwrap_or(metadata.project_name);
    metadata.root_path = root.display().to_string();
    metadata.framework = scan.framework.clone();
    metadata.package_manager = scan.package_manager.clone();
    metadata.updated_at = now;

    let mut enabled_integrations = Vec::new();
    let mut environment_variables_written = 0;
    let mode = if metadata.project_id.is_some() {
        InitMode::EnvironmentOnly
    } else {
        resolve_init_mode(&args)?
    };

    if !args.dry_run {
        let has_token = ctx.tokens.lookup()?.is_some();
        let needs_cloud =
            metadata.project_id.is_some() || has_token || matches!(mode, InitMode::EnvironmentOnly);
        if needs_cloud && metadata.project_id.is_none() && !has_token {
            return Err(anyhow!("`d1v init` requires authentication to create a cloud environment; run `d1v auth login` first").into());
        }
        if needs_cloud {
            crate::auth::ensure_authenticated(ctx).await?;
        }

        if let Some(project_id) = metadata.project_id.clone() {
            let cloud_keys = ctx
                .client
                .project(&project_id)
                .env()
                .vars(false)
                .await?
                .into_iter()
                .map(|variable| variable.key)
                .collect::<BTreeSet<_>>();
            let selections = EnvironmentSelection::from_args(&args, Some(&cloud_keys))?;
            let result = ctx
                .client
                .project(&project_id)
                .integrations()
                .ensure()
                .newapi(selections.pai)
                .storage(selections.storage)
                .pay(selections.pay)
                .database(selections.database)
                .resend(selections.email)
                .analytics(false)
                .call()
                .await?;
            enabled_integrations = enabled_service_names(&selections);
            if !result.errors.is_empty() {
                return Err(anyhow!(
                    "environment provisioning failed: {}",
                    result.errors.join("; ")
                )
                .into());
            }
            environment_variables_written = sync_cloud_env(ctx, &root, &project_id).await?;
        } else {
            let selections = EnvironmentSelection::from_args(&args, None)?;
            let result: CreateProjectResponse;
            if matches!(mode, InitMode::EnvironmentOnly) {
                ctx.info("Creating cloud development environment without uploading local files");
                result = ctx
                    .client
                    .projects()
                    .create_with_integrations(format!(
                        "Create a development environment for {}",
                        metadata.project_name
                    ))
                    .project_kind("dev_environment")
                    .project_name(&metadata.project_name)
                    .template_repo("auto")
                    .enable_newapi(selections.pai)
                    .enable_storage(selections.storage)
                    .enable_pay(selections.pay)
                    .enable_database(selections.database)
                    .enable_resend(selections.email)
                    .wait_for_integrations(false)
                    .call()
                    .await?;
            } else {
                let upload_files = collect_upload_files(&root)?;
                ctx.info(format!(
                    "Uploading {} filtered files to /api/projects/cli-import-local",
                    upload_files.len()
                ));
                result = ctx
                    .client
                    .projects()
                    .cli_import_local()
                    .project_name(metadata.project_name.clone())
                    .files(upload_files)
                    .enable_newapi(selections.pai)
                    .enable_storage(selections.storage)
                    .enable_pay(selections.pay)
                    .enable_database(selections.database)
                    .enable_resend(selections.email)
                    .wait_for_integrations(false)
                    .auto_deploy(matches!(mode, InitMode::ImportAutoDeploy))
                    .call()
                    .await?;
            }
            metadata.project_id = Some(result.project.id.clone());
            metadata.project_name = result.project.project_name;
            // Persist the binding before slower provider setup so retrying init never re-imports files.
            write_workspace_metadata(&root, &metadata)?;
            let project_id = metadata.project_id.as_deref().expect("project id set");
            let provisioned = ctx
                .client
                .project(project_id)
                .integrations()
                .ensure()
                .newapi(selections.pai)
                .storage(selections.storage)
                .pay(selections.pay)
                .database(selections.database)
                .resend(selections.email)
                .analytics(false)
                .call()
                .await?;
            if !provisioned.errors.is_empty() {
                return Err(anyhow!("project bound but environment provisioning failed: {}. Re-run `d1v init` to resume.", provisioned.errors.join("; ")).into());
            }
            enabled_integrations = enabled_service_names(&selections);
            environment_variables_written = sync_cloud_env(ctx, &root, project_id).await?;
        }
        write_workspace_metadata(&root, &metadata)?;
        ctx.success(format!("Initialized {}", root.display()));
    } else {
        ctx.info(format!("Dry run for {}", root.display()));
    }

    ctx.present(
        InitResultView {
            metadata: &metadata,
            scan: &scan,
            wrote_binding: !args.dry_run,
            mode,
            enabled_integrations: &enabled_integrations,
            environment_variables_written,
        },
        &InitResultJson {
            metadata: &metadata,
            scan: &scan,
            wrote_binding: !args.dry_run,
            mode,
            enabled_integrations: &enabled_integrations,
            environment_variables_written,
        },
    )
}

struct EnvironmentSelection {
    pai: bool,
    storage: bool,
    pay: bool,
    database: bool,
    email: bool,
}

impl EnvironmentSelection {
    fn from_args(args: &InitArgs, existing_keys: Option<&BTreeSet<String>>) -> Result<Self> {
        let missing = |keys: &[&str]| {
            existing_keys.is_none_or(|present| !keys.iter().all(|key| present.contains(*key)))
        };
        let mut result = Self {
            pai: missing(&["D1V_PAI_API_KEY"]) && !args.no_pai,
            storage: missing(&["STORAGE_API_KEY"]) && !args.no_storage,
            pay: missing(&["PAY_API_TOKEN"]) && (existing_keys.is_some() || args.pay),
            database: missing(&["DATABASE_URL"]) && (existing_keys.is_some() || args.database),
            email: missing(&["RESEND_API_KEY"]) && !args.no_email,
        };
        if std::io::stdin().is_terminal() && !args.dry_run {
            if missing(&["D1V_PAI_API_KEY"]) {
                result.pai =
                    Confirm::new("Enable D1V PAI (OpenAI-compatible API and project key)?")
                        .default(result.pai)
                        .prompt()?;
            }
            if missing(&["STORAGE_API_KEY"]) {
                result.storage = Confirm::new("Enable file storage (credentials and public URL)?")
                    .default(result.storage)
                    .prompt()?;
            }
            if missing(&["PAY_API_TOKEN"]) {
                result.pay = Confirm::new("Enable Pay (checkout API and default product)?")
                    .default(result.pay)
                    .prompt()?;
            }
            if missing(&["DATABASE_URL"]) {
                result.database =
                    Confirm::new("Enable database (dedicated Postgres and credentials)?")
                        .default(result.database)
                        .prompt()?;
            }
            if missing(&["RESEND_API_KEY"]) {
                result.email = Confirm::new("Enable email login (Resend API key)?")
                    .default(result.email)
                    .prompt()?;
            }
        }
        if existing_keys.is_none()
            && !(result.pai || result.storage || result.pay || result.database || result.email)
        {
            return Err(anyhow!("at least one environment integration must be enabled").into());
        }
        Ok(result)
    }
}

fn resolve_init_mode(args: &InitArgs) -> Result<InitMode> {
    if args.environment_only {
        return Ok(InitMode::EnvironmentOnly);
    }
    if let Some(mode) = args.mode {
        return Ok(mode);
    }
    if !std::io::stdin().is_terminal() {
        return Ok(InitMode::EnvironmentOnly);
    }
    Select::new("How should d1v initialize this directory?")
        .option(
            SelectOption::new(
                InitMode::EnvironmentOnly,
                "Only initialize development environment",
            )
            .description("Create cloud credentials without uploading local files"),
        )
        .option(
            SelectOption::new(
                InitMode::ImportAutoDeploy,
                "Import from local and auto-deploy",
            )
            .description("Upload files and schedule a background deployment"),
        )
        .option(
            SelectOption::new(
                InitMode::ImportNoDeploy,
                "Import from local without deployment",
            )
            .description("Upload files without scheduling deployment"),
        )
        .default_index(0)
        .prompt()
        .map_err(Into::into)
}

fn enabled_service_names(selection: &EnvironmentSelection) -> Vec<String> {
    [
        (selection.pai, "newapi"),
        (selection.storage, "storage"),
        (selection.pay, "pay"),
        (selection.database, "database"),
        (selection.email, "resend"),
    ]
    .into_iter()
    .filter_map(|(enabled, name)| enabled.then(|| name.to_string()))
    .collect()
}

async fn sync_cloud_env(ctx: &Context, root: &Path, project_id: &str) -> Result<usize> {
    let exported = ctx.client.project(project_id).env().export_vars().await?;
    let mut variables = parse_env_content(&exported.content);
    variables.insert("D1V_PROJECT_ID".to_string(), project_id.to_string());
    let variables = variables
        .into_iter()
        .map(
            |(key, value)| d1v_api::api::projects::ProvisionedEnvironmentVariable {
                key,
                value,
                ..Default::default()
            },
        )
        .collect::<Vec<_>>();
    merge_provisioned_env(root, &variables)
}

pub(crate) fn parse_env_content(content: &str) -> HashMap<String, String> {
    content
        .lines()
        .filter_map(|raw_line| {
            let line = raw_line
                .trim()
                .strip_prefix("export ")
                .unwrap_or(raw_line.trim());
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let (key, value) = line.split_once('=')?;
            Some((
                key.trim().to_string(),
                value.trim().trim_matches(['\'', '"']).to_string(),
            ))
        })
        .collect()
}

/// Reference page for every variable d1v provisions.
const ENV_REFERENCE_URL: &str = "https://www.d1v.ai/docs/environment";

pub(crate) fn merge_provisioned_env(
    root: &Path,
    variables: &[d1v_api::api::projects::ProvisionedEnvironmentVariable],
) -> Result<usize> {
    if variables.is_empty() {
        return Ok(0);
    }
    let env_path = root.join(".env");
    let existing = fs::read_to_string(&env_path).unwrap_or_default();
    let mut replacements = variables
        .iter()
        .map(|item| (item.key.as_str(), item.value.as_str()))
        .collect::<HashMap<_, _>>();
    let mut written = BTreeSet::new();
    let mut output = String::new();
    for line in existing.lines() {
        let trimmed = line
            .trim_start()
            .strip_prefix("export ")
            .unwrap_or(line.trim_start());
        if let Some((key, _)) = trimmed.split_once('=')
            && let Some(value) = replacements.remove(key.trim())
        {
            output.push_str(key.trim());
            output.push('=');
            output.push_str(value);
            output.push('\n');
            written.insert(key.trim().to_string());
            continue;
        }
        output.push_str(line);
        output.push('\n');
    }
    let has_new = variables
        .iter()
        .any(|variable| !written.contains(&variable.key));
    if has_new && !existing.contains(ENV_REFERENCE_URL) {
        if !output.is_empty() && !output.ends_with("\n\n") {
            output.push('\n');
        }
        output.push_str("# Provisioned by d1v. What each variable means: ");
        output.push_str(ENV_REFERENCE_URL);
        output.push('\n');
    }
    for variable in variables {
        if written.insert(variable.key.clone()) {
            // 新增变量带上平台给的说明，agent 打开 .env 就知道用途
            if let Some(description) = variable
                .description
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                output.push_str("# ");
                output.push_str(&description.replace('\n', " "));
                output.push('\n');
            }
            output.push_str(&variable.key);
            output.push('=');
            output.push_str(&variable.value);
            output.push('\n');
        }
    }
    let temp = env_path.with_extension("env.d1v.tmp");
    fs::write(&temp, output)?;
    fs::rename(temp, env_path)?;
    Ok(variables.len())
}

#[derive(Debug, Clone, Serialize)]
struct CreateResultJson<'a> {
    metadata: &'a WorkspaceMetadata,
    template_repo: &'a str,
    repository_full_name: Option<&'a str>,
    branch: &'a str,
    enabled_integrations: &'a [String],
    environment_variables_written: usize,
}

struct CreateResultView<'a> {
    json: &'a CreateResultJson<'a>,
}

impl crate::text::Render for CreateResultView<'_> {
    fn render(&self, ctx: &mut crate::text::RenderContext<'_>) -> std::io::Result<()> {
        let json = self.json;
        Text::new()
            .line(Line::styled(
                "Created development environment".to_string(),
                theme::ansi::success(),
            ))
            .render(ctx)?;
        Fields::new([
            field("Local directory", &json.metadata.root_path),
            field_opt("Cloud project ID", json.metadata.project_id.as_deref()),
            field("Template", json.template_repo),
            field_opt("Repository", json.repository_full_name),
            field("Branch", json.branch),
            field(
                "Enabled integrations",
                &json.enabled_integrations.join(", "),
            ),
            field(
                "Cloud variables written",
                &json.environment_variables_written.to_string(),
            ),
        ])
        .indent(2)
        .render(ctx)?;
        writeln!(ctx.writer)?;
        let dir_name = Path::new(&json.metadata.root_path)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| json.metadata.root_path.clone());
        Text::new()
            .line(Line::styled("Next steps".to_string(), theme::ansi::label()))
            .line(Line::styled(
                format!("  cd {dir_name}"),
                theme::ansi::value(),
            ))
            .line(Line::styled(
                "  install dependencies and start the dev server locally".to_string(),
                theme::ansi::value(),
            ))
            .line(Line::styled(
                "  d1v push              # sync commits to the cloud repository".to_string(),
                theme::ansi::value(),
            ))
            .line(Line::styled(
                "  d1v deploy preview    # deploy a preview".to_string(),
                theme::ansi::value(),
            ))
            .render(ctx)
    }
}

/// Validates an app name that doubles as a directory name.
fn validate_app_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && !name.starts_with('-')
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'));
    if valid {
        Ok(())
    } else {
        Err(anyhow!(
            "invalid app name `{name}`: use 1-64 letters, digits, `-`, `_` or `.`, not starting with `.` or `-`"
        )
        .into())
    }
}

/// Resolves a short or full template name against the server catalog.
fn resolve_template(
    requested: &str,
    templates: &[d1v_api::api::projects::Template],
) -> Result<String> {
    let requested = requested.trim();
    let found = templates.iter().find(|template| {
        template.template_repo == requested
            || template
                .template_repo
                .rsplit_once('/')
                .is_some_and(|(_, short)| short == requested)
    });
    match found {
        Some(template) => Ok(template.template_repo.clone()),
        None => {
            let names = templates
                .iter()
                .map(|template| {
                    template
                        .template_repo
                        .rsplit_once('/')
                        .map_or(template.template_repo.as_str(), |(_, short)| short)
                })
                .collect::<Vec<_>>()
                .join(", ");
            Err(anyhow!("unknown template `{requested}`. Available: {names}").into())
        }
    }
}

/// Creates a cloud development environment from a template (no cloud
/// container is started), clones the template code into `./<app_name>`,
/// and binds the directory with `.d1v/project.json` and `.env`.
pub async fn create(ctx: &Context, args: CreateArgs) -> Result<()> {
    validate_app_name(&args.app_name)?;
    ensure_git_available()?;
    let parent = fs::canonicalize(&args.dir)
        .with_context(|| format!("failed to resolve {}", args.dir.display()))?;
    let root = parent.join(&args.app_name);
    if root.exists() {
        return Err(anyhow!(
            "{} already exists; choose another app name or --dir",
            root.display()
        )
        .into());
    }

    let templates = ctx.client.projects().templates().await?;
    let template_repo = match args.template.as_deref() {
        Some(requested) => resolve_template(requested, &templates)?,
        None if std::io::stdin().is_terminal() => {
            let default_index = templates
                .iter()
                .position(|template| template.template_repo == DEFAULT_CREATE_TEMPLATE)
                .unwrap_or(0);
            let mut select = Select::new("Choose a template");
            for template in &templates {
                select = select.option(
                    SelectOption::new(template.template_repo.clone(), template.name.clone())
                        .description(template.template_repo.clone()),
                );
            }
            select.default_index(default_index).prompt()?
        }
        None => resolve_template(DEFAULT_CREATE_TEMPLATE, &templates)?,
    };

    let selections = EnvironmentSelection {
        pai: !args.no_pai,
        storage: !args.no_storage,
        pay: !args.no_pay,
        database: !args.no_database,
        email: !args.no_email,
    };
    if !(selections.pai
        || selections.storage
        || selections.pay
        || selections.database
        || selections.email)
    {
        return Err(anyhow!("at least one environment integration must be enabled").into());
    }

    ctx.info(format!(
        "Creating cloud development environment {} from {} (no cloud container is started)",
        args.app_name, template_repo
    ));
    let result = ctx
        .client
        .projects()
        .create_with_integrations(format!(
            "Create a development environment for {}",
            args.app_name
        ))
        .project_kind("dev_environment")
        .project_name(&args.app_name)
        .template_repo(&template_repo)
        .enable_newapi(selections.pai)
        .enable_storage(selections.storage)
        .enable_pay(selections.pay)
        .enable_database(selections.database)
        .enable_resend(selections.email)
        .wait_for_integrations(false)
        .maybe_organization_id(args.organization_id)
        .call()
        .await?;
    let project_id = result.project.id.clone();

    // Bind the directory first so any later failure can be resumed with `d1v pull` / `d1v init`.
    fs::create_dir_all(&root)?;
    let now = Timestamp::now().to_string();
    let mut metadata = WorkspaceMetadata {
        version: 1,
        project_id: Some(project_id.clone()),
        workspace_id: None,
        project_name: result.project.project_name.clone(),
        root_path: root.display().to_string(),
        framework: None,
        package_manager: None,
        remote_revision: None,
        last_pull_revision: None,
        last_push_revision: None,
        created_by_cli_version: env!("CARGO_PKG_VERSION").to_string(),
        ignore_profile_version: IGNORE_PROFILE_VERSION,
        bound_at: now.clone(),
        updated_at: now,
    };
    write_workspace_metadata(&root, &metadata)?;

    let access = ctx
        .client
        .github_app()
        .project_cli_access(&project_id)
        .await?;
    let repo_url = access.repository_url.clone().ok_or_else(|| {
        anyhow!("project {project_id} was created but its repository URL is missing")
    })?;
    let branch = access
        .current_branch
        .clone()
        .or_else(|| access.default_branch.clone())
        .unwrap_or_else(|| "main".to_string());

    run_git(&root, &["init", "--quiet", "-b", &branch], None, None)?;
    // Local-only ignores: keep the binding and secrets out of `d1v push` commits.
    let exclude_path = root.join(".git").join("info").join("exclude");
    let mut exclude = fs::read_to_string(&exclude_path).unwrap_or_default();
    exclude.push_str("\n# d1v\n.d1v/\n.env\n");
    fs::write(&exclude_path, exclude)?;
    run_git(&root, &["remote", "add", "origin", &repo_url], None, None)?;

    ctx.info(format!("Fetching template code into {}", root.display()));
    let credential = ctx
        .client
        .github_app()
        .project_git_credential(&project_id)
        .await?;
    // A repository generated from a template may need a few seconds before its branch exists.
    let mut last_error = None;
    for attempt in 0..10 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        }
        match with_temp_git_credentials(&root, &repo_url, &credential, |config| {
            git_fetch_branch(&root, &repo_url, &branch, Some(config))
        }) {
            Ok(()) => {
                last_error = None;
                break;
            }
            Err(error) => last_error = Some(error),
        }
    }
    if let Some(error) = last_error {
        return Err(anyhow!(
            "project {project_id} was created and bound to {}, but fetching the template failed: {error}. Run `d1v pull` in that directory to retry.",
            root.display()
        )
        .into());
    }
    git_merge_fetch_head(&root)?;
    let head = git_head_revision(&root)?;

    let scan = scan_workspace(&root)?;
    metadata.framework = scan.framework;
    metadata.package_manager = scan.package_manager;
    metadata.remote_revision = Some(head.clone());
    metadata.last_pull_revision = Some(head);
    metadata.updated_at = Timestamp::now().to_string();
    write_workspace_metadata(&root, &metadata)?;

    let provisioned = ctx
        .client
        .project(&project_id)
        .integrations()
        .ensure()
        .newapi(selections.pai)
        .storage(selections.storage)
        .pay(selections.pay)
        .database(selections.database)
        .resend(selections.email)
        .analytics(false)
        .call()
        .await?;
    if !provisioned.errors.is_empty() {
        return Err(anyhow!(
            "project {project_id} was created but environment provisioning failed: {}. Run `d1v init {}` to resume.",
            provisioned.errors.join("; "),
            root.display()
        )
        .into());
    }
    let environment_variables_written = sync_cloud_env(ctx, &root, &project_id).await?;
    let enabled_integrations = enabled_service_names(&selections);

    let json = CreateResultJson {
        metadata: &metadata,
        template_repo: &template_repo,
        repository_full_name: access.repository_full_name.as_deref(),
        branch: &branch,
        enabled_integrations: &enabled_integrations,
        environment_variables_written,
    };
    ctx.present(CreateResultView { json: &json }, &json)
}

pub async fn pull(ctx: &Context, args: PullArgs) -> Result<()> {
    sync_workspace(ctx, args.path, args.dry_run, "pull").await
}

pub async fn push(ctx: &Context, args: PushArgs) -> Result<()> {
    sync_workspace(ctx, args.path, args.dry_run, "push").await
}

pub fn resolve_bound_project_id(path: Option<&Path>) -> Result<Option<String>> {
    let target = match path {
        Some(path) => fs::canonicalize(path)?,
        None => std::env::current_dir()?,
    };

    let Some(workspace_root) = find_workspace_root(&target)? else {
        return Ok(None);
    };

    let metadata = read_workspace_metadata(&workspace_root)?;
    Ok(metadata.project_id.filter(|value| !value.trim().is_empty()))
}

/// Reads a project ID from the exact execution directory's `.env` file.
pub fn resolve_env_project_id(path: Option<&Path>) -> Result<Option<String>> {
    let directory = match path {
        Some(path) => path.to_path_buf(),
        None => std::env::current_dir()?,
    };
    let content = match fs::read_to_string(directory.join(".env")) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    for line in content.lines() {
        let line = line.trim();
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != "D1V_PROJECT_ID" {
            continue;
        }
        let value = value.trim().trim_matches(['"', '\'']);
        if !value.is_empty() {
            return Ok(Some(value.to_string()));
        }
    }
    Ok(None)
}

fn write_workspace_metadata(root: &Path, metadata: &WorkspaceMetadata) -> Result<()> {
    let dir = root.join(WORKSPACE_DIR);
    fs::create_dir_all(&dir)?;
    let path = workspace_file_path(root);
    let json = serde_json::to_string_pretty(metadata).map_err(anyhow::Error::from)?;
    fs::write(path, json)?;
    Ok(())
}

fn read_workspace_metadata(root: &Path) -> Result<WorkspaceMetadata> {
    let path = workspace_file_path(root);
    let content = fs::read_to_string(&path)?;
    serde_json::from_str(&content)
        .map_err(anyhow::Error::from)
        .map_err(Into::into)
}

async fn sync_workspace(
    ctx: &Context,
    path: Option<PathBuf>,
    dry_run: bool,
    operation: &'static str,
) -> Result<()> {
    ensure_git_available()?;
    let target = match path {
        Some(path) => fs::canonicalize(path)?,
        None => std::env::current_dir()?,
    };

    let workspace_root = find_workspace_root(&target)?.ok_or_else(|| {
        anyhow!(
            "no .d1v/project.json found from {} upward. Run `d1v init .` first.",
            target.display()
        )
    })?;

    let mut metadata = read_workspace_metadata(&workspace_root)?;
    let project_id = metadata
        .project_id
        .clone()
        .ok_or_else(|| anyhow!("local workspace is not bound to a remote project yet"))?;
    let access = ctx
        .client
        .github_app()
        .project_cli_access(&project_id)
        .await?;
    let repository_full_name = access.repository_full_name.as_deref();
    let remote_branch = access
        .current_branch
        .as_deref()
        .or(access.default_branch.as_deref());
    let git_ready = is_git_repository(&workspace_root)?;
    let local_branch = if git_ready {
        git_current_branch(&workspace_root)?
    } else {
        None
    };
    let dirty = if git_ready {
        git_is_dirty(&workspace_root)?
    } else {
        false
    };
    let can_sync = if operation == "pull" {
        access.can_pull
    } else {
        access.can_push
    };

    let status = sync_status_message(operation, &access, git_ready, dirty);

    let should_block_for_dirty = operation == "pull" && dirty;

    if dry_run || !can_sync || !git_ready || should_block_for_dirty {
        return ctx.present(
            SyncResultView {
                operation,
                metadata: &metadata,
                repository_full_name,
                local_branch: local_branch.as_deref(),
                remote_branch,
                git_ready,
                dirty,
                can_sync,
                status: &status,
            },
            &SyncResultJson {
                operation,
                metadata: &metadata,
                repository_full_name,
                local_branch: local_branch.as_deref(),
                remote_branch,
                git_ready,
                dirty,
                can_sync,
                status: &status,
            },
        );
    }

    let repo_url = access
        .repository_url
        .as_deref()
        .ok_or_else(|| anyhow!("project repository URL is missing"))?;
    let branch = remote_branch.ok_or_else(|| anyhow!("project branch metadata is missing"))?;
    let credential = ctx
        .client
        .github_app()
        .project_git_credential(&project_id)
        .await?;

    if operation == "pull" {
        with_temp_git_credentials(&workspace_root, repo_url, &credential, |config| {
            git_fetch_branch(&workspace_root, repo_url, branch, Some(config))?;
            git_merge_fetch_head(&workspace_root)?;
            Ok(())
        })?;
        let head = git_head_revision(&workspace_root)?;
        metadata.remote_revision = Some(head.clone());
        metadata.last_pull_revision = Some(head);
    } else {
        let head = commit_and_push(
            ctx,
            &workspace_root,
            &project_id,
            repo_url,
            branch,
            &credential,
            dirty,
        )
        .await?;
        metadata.remote_revision = Some(head.clone());
        metadata.last_push_revision = Some(head);
    }
    metadata.updated_at = Timestamp::now().to_string();
    write_workspace_metadata(&workspace_root, &metadata)?;

    let done_status = format!(
        "{} completed against {}:{}",
        operation,
        repository_full_name.unwrap_or(repo_url),
        branch
    );
    ctx.present(
        SyncResultView {
            operation,
            metadata: &metadata,
            repository_full_name,
            local_branch: local_branch.as_deref(),
            remote_branch: Some(branch),
            git_ready,
            dirty: false,
            can_sync: true,
            status: &done_status,
        },
        &SyncResultJson {
            operation,
            metadata: &metadata,
            repository_full_name,
            local_branch: local_branch.as_deref(),
            remote_branch: Some(branch),
            git_ready,
            dirty: false,
            can_sync: true,
            status: &done_status,
        },
    )
}

/// Commits pending changes (when `dirty`), pushes HEAD to the project branch,
/// and asks the server to sync the cloud workspace only if its container is
/// already running. Returns the pushed HEAD revision.
async fn commit_and_push(
    ctx: &Context,
    root: &Path,
    project_id: &str,
    repo_url: &str,
    branch: &str,
    credential: &GitHubProjectGitCredential,
    dirty: bool,
) -> Result<String> {
    if dirty {
        let commit_message = generate_commit_message(root).await?;
        git_stage_all(root)?;
        git_commit_all(root, &commit_message)?;
    }
    with_temp_git_credentials(root, repo_url, credential, |config| {
        git_push_head(root, repo_url, branch, Some(config))
    })
    .map_err(|error| {
        anyhow!(
            "{error}\nThe remote branch `{branch}` may have newer commits (for example from the cloud workspace). Run `d1v pull` first, then retry."
        )
    })?;
    if let Err(error) = ctx
        .client
        .github_ops()
        .pull_workspace(
            project_id,
            &PullWorkspaceRequest {
                branch: Some(branch.to_string()),
                only_if_running: Some(true),
            },
        )
        .await
    {
        ctx.message(format!(
            "Pushed, but syncing the running cloud workspace failed: {error}"
        ));
    }
    git_head_revision(root)
}

/// Fails with install instructions when git is not available.
pub fn ensure_git_available() -> Result<()> {
    let available = Command::new("git")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if available {
        return Ok(());
    }
    let hint = if cfg!(target_os = "macos") {
        "Install it with `xcode-select --install` or `brew install git`."
    } else if cfg!(target_os = "windows") {
        "Install it with `winget install --id Git.Git -e` or from https://git-scm.com/download/win."
    } else {
        "Install it with your package manager, e.g. `sudo apt install git` or `sudo dnf install git`."
    };
    Err(anyhow!("git is required for this command but was not found. {hint}").into())
}

/// Code that was pushed to the project repository and is ready to deploy.
pub struct GitHubDeploySource {
    pub project_id: String,
    pub commit: String,
    pub branch: String,
    pub root: PathBuf,
}

/// When the current directory is a bound git workspace (for `expected_project_id`
/// if given), commits and pushes local changes so the server can deploy them from
/// GitHub without the cloud container. Returns `None` when the directory is not
/// a bound git workspace, so callers can fall back to the cloud workspace.
pub async fn push_for_deploy(
    ctx: &Context,
    expected_project_id: Option<&str>,
) -> Result<Option<GitHubDeploySource>> {
    let cwd = std::env::current_dir()?;
    let Some(root) = find_workspace_root(&cwd)? else {
        return Ok(None);
    };
    let mut metadata = read_workspace_metadata(&root)?;
    let Some(project_id) = metadata
        .project_id
        .clone()
        .filter(|id| !id.trim().is_empty())
    else {
        return Ok(None);
    };
    if expected_project_id.is_some_and(|expected| expected != project_id) {
        return Ok(None);
    }
    ensure_git_available()?;
    if !is_git_repository(&root)? {
        return Ok(None);
    }

    let access = ctx
        .client
        .github_app()
        .project_cli_access(&project_id)
        .await?;
    if !access.can_push {
        return Err(anyhow!("{}", sync_status_message("push", &access, true, false)).into());
    }
    let repo_url = access
        .repository_url
        .clone()
        .ok_or_else(|| anyhow!("project repository URL is missing"))?;
    let branch = access
        .current_branch
        .clone()
        .or_else(|| access.default_branch.clone())
        .ok_or_else(|| anyhow!("project branch metadata is missing"))?;
    let credential = ctx
        .client
        .github_app()
        .project_git_credential(&project_id)
        .await?;
    let dirty = git_is_dirty(&root)?;
    ctx.info(format!("Pushing local commits to {branch}"));
    let commit = commit_and_push(
        ctx,
        &root,
        &project_id,
        &repo_url,
        &branch,
        &credential,
        dirty,
    )
    .await?;
    metadata.remote_revision = Some(commit.clone());
    metadata.last_push_revision = Some(commit.clone());
    metadata.updated_at = Timestamp::now().to_string();
    write_workspace_metadata(&root, &metadata)?;
    Ok(Some(GitHubDeploySource {
        project_id,
        commit,
        branch,
        root,
    }))
}

/// Keys provisioned and owned by the platform; local values never overwrite them.
fn is_platform_managed_env_key(key: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "D1V_",
        "DATABASE_",
        "PAY_",
        "STORAGE_",
        "RESEND_",
        "NEON_",
        "PG",
    ];
    key == "DATABASE_URL" || PREFIXES.iter().any(|prefix| key.starts_with(prefix))
}

/// Which local `.env` entries should be uploaded to the cloud project.
#[derive(Debug, Default, PartialEq, Eq)]
struct EnvUploadPlan {
    added: Vec<(String, String)>,
    changed: Vec<(String, String)>,
}

fn plan_env_upload(
    local: &HashMap<String, String>,
    cloud: &HashMap<String, String>,
) -> EnvUploadPlan {
    let mut plan = EnvUploadPlan::default();
    let mut keys = local.keys().collect::<Vec<_>>();
    keys.sort();
    for key in keys {
        let value = &local[key];
        if value.is_empty() || is_platform_managed_env_key(key) {
            continue;
        }
        match cloud.get(key) {
            None => plan.added.push((key.clone(), value.clone())),
            Some(existing) if existing != value => plan.changed.push((key.clone(), value.clone())),
            Some(_) => {}
        }
    }
    plan
}

fn env_line(key: &str, value: &str) -> String {
    let needs_quotes = value
        .chars()
        .any(|ch| ch.is_whitespace() || ch == '#' || ch == '"');
    if needs_quotes {
        format!(
            "{key}=\"{}\"\n",
            value.replace('\\', "\\\\").replace('"', "\\\"")
        )
    } else {
        format!("{key}={value}\n")
    }
}

/// Uploads variables the user added to the local `.env` so the deployment sees
/// them. New keys are uploaded; changed keys are uploaded only after an
/// interactive confirmation. Platform-managed keys are never uploaded.
/// Returns the number of variables uploaded.
pub async fn sync_local_env_to_cloud(
    ctx: &Context,
    root: &Path,
    project_id: &str,
) -> Result<usize> {
    let content = match fs::read_to_string(root.join(".env")) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error.into()),
    };
    let local = parse_env_content(&content);
    let cloud = ctx
        .client
        .project(project_id)
        .env()
        .vars(true)
        .await?
        .into_iter()
        .map(|variable| (variable.key, variable.value.unwrap_or_default()))
        .collect::<HashMap<_, _>>();
    let plan = plan_env_upload(&local, &cloud);

    let mut upload = plan.added;
    if !plan.changed.is_empty() {
        if std::io::stdin().is_terminal() {
            for (key, value) in plan.changed {
                let replace = Confirm::new(format!(
                    "{key} differs from the cloud value. Upload the local value?"
                ))
                .default(false)
                .prompt()?;
                if replace {
                    upload.push((key, value));
                }
            }
        } else {
            let keys = plan
                .changed
                .iter()
                .map(|(key, _)| key.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            ctx.message(format!(
                "Kept cloud values for {keys}; update them with `d1v env set` if the local value should be deployed."
            ));
        }
    }
    if upload.is_empty() {
        return Ok(0);
    }
    let body = upload
        .iter()
        .map(|(key, value)| env_line(key, value))
        .collect::<String>();
    ctx.client
        .project(project_id)
        .env()
        .import_vars(body, true)
        .await?;
    let keys = upload
        .iter()
        .map(|(key, _)| key.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    ctx.info(format!("Uploaded environment variables: {keys}"));
    Ok(upload.len())
}

fn workspace_file_path(root: &Path) -> PathBuf {
    root.join(WORKSPACE_DIR).join(WORKSPACE_FILE)
}

fn find_workspace_root(start: &Path) -> Result<Option<PathBuf>> {
    let mut current = if start.is_dir() {
        start.to_path_buf()
    } else {
        start
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| anyhow!("unable to resolve parent directory"))?
    };

    loop {
        if workspace_file_path(&current).exists() {
            return Ok(Some(current));
        }
        if !current.pop() {
            return Ok(None);
        }
    }
}

fn scan_workspace(root: &Path) -> Result<ScanSummary> {
    let extra_ignores = load_ignore_patterns(root)?;
    let mut summary = ScanSummary {
        framework: detect_framework(root),
        package_manager: detect_package_manager(root),
        ..ScanSummary::default()
    };

    visit_dir(root, root, &extra_ignores, &mut summary)?;
    Ok(summary)
}

fn collect_upload_files(root: &Path) -> Result<Vec<LocalImportFile>> {
    let extra_ignores = load_ignore_patterns(root)?;
    let mut files = Vec::new();
    collect_files_recursive(root, root, &extra_ignores, &mut files)?;
    Ok(files)
}

fn load_ignore_patterns(root: &Path) -> Result<BTreeSet<String>> {
    let path = root.join(IGNORE_FILE);
    if !path.exists() {
        return Ok(BTreeSet::new());
    }

    let content = fs::read_to_string(path)?;
    Ok(content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(ToOwned::to_owned)
        .collect())
}

fn visit_dir(
    root: &Path,
    dir: &Path,
    extra_ignores: &BTreeSet<String>,
    summary: &mut ScanSummary,
) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let file_type = entry.file_type()?;

        if should_ignore(&rel, file_type.is_dir(), extra_ignores) {
            let size = file_size(&path);
            summary.excluded_files += 1;
            summary.excluded_bytes += size;
            push_sample(&mut summary.excluded_samples, rel);
            continue;
        }

        if file_type.is_dir() {
            visit_dir(root, &path, extra_ignores, summary)?;
            continue;
        }

        let size = file_size(&path);
        summary.included_files += 1;
        summary.included_bytes += size;
        push_sample(&mut summary.included_samples, rel.clone());

        if is_risky_file(&rel) {
            summary.risky_files.push(rel);
        }
    }

    Ok(())
}

fn collect_files_recursive(
    root: &Path,
    dir: &Path,
    extra_ignores: &BTreeSet<String>,
    files: &mut Vec<LocalImportFile>,
) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let file_type = entry.file_type()?;

        if should_ignore(&rel, file_type.is_dir(), extra_ignores) {
            continue;
        }

        if file_type.is_dir() {
            collect_files_recursive(root, &path, extra_ignores, files)?;
            continue;
        }

        files.push(LocalImportFile {
            path: rel,
            bytes: fs::read(&path)?,
        });
    }

    Ok(())
}

fn sync_status_message(
    operation: &str,
    access: &GitHubProjectCliAccess,
    git_ready: bool,
    dirty: bool,
) -> String {
    if access.binding_required {
        return access.reason.clone().unwrap_or_else(|| {
            "GitHub binding is required before CLI sync can continue.".to_string()
        });
    }
    let can_sync = if operation == "pull" {
        access.can_pull
    } else {
        access.can_push
    };
    if !can_sync {
        return access
            .reason
            .clone()
            .unwrap_or_else(|| format!("{operation} is not ready for this project."));
    }
    if !git_ready {
        return "Current workspace is not a git repository. Initialize or clone the repository first."
            .to_string();
    }
    if dirty {
        if operation == "push" {
            return "Working tree has uncommitted changes. `d1v push` will auto-stage, auto-commit, and then sync."
                .to_string();
        }
        return format!(
            "Working tree has uncommitted changes. Commit or stash them before `d1v {operation}`."
        );
    }
    format!("{operation} is ready.")
}

async fn generate_commit_message(root: &Path) -> Result<String> {
    let input = collect_commit_summary_input(root)?;
    if input.raw_diff.trim().is_empty() {
        return Ok("chore: sync local changes".to_string());
    }

    if let Some(config) = load_pai_config(root)?
        && let Ok(summary) = summarize_diff_with_pai(&config, &input).await
        && !summary.trim().is_empty()
    {
        return Ok(summary.trim().to_string());
    }

    Ok(fallback_commit_message(&input.raw_diff))
}

fn load_pai_config(root: &Path) -> Result<Option<PaiConfig>> {
    let env_path = root.join(".env");
    let mut merged = HashMap::new();
    if env_path.exists() {
        merged.extend(parse_env_file(&env_path)?);
    }
    for key in ["D1V_PAI_BASE_URL", "D1V_PAI_API_KEY", "D1V_PAI_MODEL"] {
        if let Ok(value) = std::env::var(key)
            && !value.trim().is_empty()
        {
            merged.insert(key.to_string(), value);
        }
    }

    let base_url =
        normalize_pai_base_url(&merged.get("D1V_PAI_BASE_URL").cloned().unwrap_or_default());
    let api_key = merged
        .get("D1V_PAI_API_KEY")
        .cloned()
        .unwrap_or_default()
        .trim()
        .to_string();
    let model = merged
        .get("D1V_PAI_MODEL")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());

    if base_url.is_empty() || api_key.is_empty() {
        return Ok(None);
    }

    Ok(Some(PaiConfig {
        base_url,
        api_key,
        model,
    }))
}

fn parse_env_file(path: &Path) -> Result<HashMap<String, String>> {
    let mut env = HashMap::new();
    let content = fs::read_to_string(path)?;
    for raw_line in content.lines() {
        let mut line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || !line.contains('=') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("export ") {
            line = rest.trim();
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim().trim_matches('"').trim_matches('\'');
        if !key.is_empty() {
            env.insert(key.to_string(), value.to_string());
        }
    }
    Ok(env)
}

async fn summarize_diff_with_pai(config: &PaiConfig, input: &CommitSummaryInput) -> Result<String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(anyhow::Error::from)?;
    let model = if let Some(model) = config.model.as_deref() {
        model.to_string()
    } else {
        select_pai_model(&client, config).await?
    };
    let prompts = build_commit_summary_prompt_variants(input);
    let mut last_error: Option<crate::error::Error> = None;
    for prompt in prompts {
        match request_commit_summary_with_pai(&client, config, &model, &prompt).await {
            Ok(message) if !message.trim().is_empty() => return Ok(message),
            Ok(_) => last_error = Some(anyhow!("PAI returned an empty commit summary").into()),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow!("PAI did not return a commit summary").into()))
}

async fn request_commit_summary_with_pai(
    client: &reqwest::Client,
    config: &PaiConfig,
    model: &str,
    prompt: &str,
) -> Result<String> {
    let response = client
        .post(format!("{}/chat/completions", config.base_url))
        .bearer_auth(&config.api_key)
        .json(&ChatCompletionsRequest {
            model,
            messages: vec![
                ChatMessage {
                    role: "system",
                    content: "You write concise conventional git commit messages.",
                },
                ChatMessage {
                    role: "user",
                    content: &prompt,
                },
            ],
            max_tokens: 60,
            stream: false,
        })
        .send()
        .await
        .map_err(anyhow::Error::from)?;
    let response = response.error_for_status().map_err(anyhow::Error::from)?;
    let payload: ChatCompletionsResponse = response.json().await.map_err(anyhow::Error::from)?;
    payload
        .choices
        .into_iter()
        .next()
        .map(|choice| sanitize_commit_message(&choice.message.content))
        .filter(|message| !message.is_empty())
        .ok_or_else(|| anyhow!("PAI did not return a commit summary").into())
}

async fn select_pai_model(client: &reqwest::Client, config: &PaiConfig) -> Result<String> {
    let response = client
        .get(format!("{}/models", config.base_url))
        .bearer_auth(&config.api_key)
        .send()
        .await
        .map_err(anyhow::Error::from)?;
    let response = response.error_for_status().map_err(anyhow::Error::from)?;
    let payload: ModelsResponse = response.json().await.map_err(anyhow::Error::from)?;
    let preferred = [
        "gpt-4.1-mini",
        "gpt-4o-mini",
        "claude-3-5-haiku",
        "gemini-2.0-flash",
    ];
    for preferred_model in preferred {
        if payload.data.iter().any(|item| item.id == preferred_model) {
            return Ok(preferred_model.to_string());
        }
    }
    payload
        .data
        .into_iter()
        .map(|item| item.id)
        .find(|id| !id.trim().is_empty())
        .ok_or_else(|| anyhow!("No models available from D1V_PAI_BASE_URL").into())
}

fn build_commit_summary_prompt_variants(input: &CommitSummaryInput) -> Vec<String> {
    let status = truncate_for_prompt(&input.status, 2_000);
    let diff_stats = render_commit_diff_stats(input);
    let detailed_patch = render_commit_patch_sections(input, 8, 4, 1_600, 12_000);
    let compact_patch = render_commit_patch_sections(input, 4, 2, 800, 4_000);

    let variants = vec![
        build_commit_summary_prompt(&status, &diff_stats, Some(&detailed_patch)),
        build_commit_summary_prompt(&status, &diff_stats, Some(&compact_patch)),
        build_commit_summary_prompt(&status, &diff_stats, None),
    ];

    let mut seen = BTreeSet::new();
    variants
        .into_iter()
        .filter(|prompt| seen.insert(prompt.clone()))
        .collect()
}

fn build_commit_summary_prompt(
    status: &str,
    diff_stats: &str,
    patch_excerpt: Option<&str>,
) -> String {
    let mut prompt = String::from(
        "Write one concise git commit message under 72 characters.\n\
Use conventional-commit style when appropriate.\n\
Return only the commit message.\n\n",
    );
    prompt.push_str("Status:\n");
    prompt.push_str(status);
    prompt.push_str("\n\nDiff stats:\n");
    prompt.push_str(diff_stats);
    if let Some(patch_excerpt) = patch_excerpt
        && !patch_excerpt.trim().is_empty()
    {
        prompt.push_str("\n\nPatch excerpts:\n");
        prompt.push_str(patch_excerpt);
    }
    truncate_for_prompt(&prompt, COMMIT_SUMMARY_PROMPT_MAX_CHARS)
}

fn truncate_for_prompt(text: &str, max_chars: usize) -> String {
    let mut iter = text.chars();
    let truncated: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{truncated}\n...[truncated]")
    } else {
        truncated
    }
}

fn render_commit_diff_stats(input: &CommitSummaryInput) -> String {
    let mut sections = Vec::new();
    if !input.unstaged_stat.trim().is_empty() {
        sections.push(format!("Unstaged:\n{}", input.unstaged_stat.trim()));
    }
    if !input.staged_stat.trim().is_empty() {
        sections.push(format!("Staged:\n{}", input.staged_stat.trim()));
    }
    if sections.is_empty() {
        sections.push("No diff stats available".to_string());
    }
    sections.join("\n\n")
}

fn render_commit_patch_sections(
    input: &CommitSummaryInput,
    max_files: usize,
    max_hunks_per_file: usize,
    max_chars_per_file: usize,
    max_total_chars: usize,
) -> String {
    let mut sections = Vec::new();
    let unstaged = compact_patch_for_prompt(
        &input.unstaged_patch,
        max_files,
        max_hunks_per_file,
        max_chars_per_file,
        max_total_chars / 2,
    );
    if !unstaged.trim().is_empty() {
        sections.push(format!("Unstaged:\n{unstaged}"));
    }

    let staged = compact_patch_for_prompt(
        &input.staged_patch,
        max_files,
        max_hunks_per_file,
        max_chars_per_file,
        max_total_chars / 2,
    );
    if !staged.trim().is_empty() {
        sections.push(format!("Staged:\n{staged}"));
    }

    let joined = sections.join("\n\n");
    truncate_for_prompt(&joined, max_total_chars)
}

fn compact_patch_for_prompt(
    diff: &str,
    max_files: usize,
    max_hunks_per_file: usize,
    max_chars_per_file: usize,
    max_total_chars: usize,
) -> String {
    let mut output = String::new();
    let mut files_seen = 0usize;
    let mut chars_in_file = 0usize;
    let mut hunks_in_file = 0usize;
    let mut file_truncated = false;

    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            if files_seen >= max_files {
                if !output.contains("\n...[additional files truncated]") {
                    output.push_str("\n...[additional files truncated]");
                }
                break;
            }
            files_seen += 1;
            chars_in_file = 0;
            hunks_in_file = 0;
            file_truncated = false;
        } else if files_seen == 0 {
            continue;
        }

        if line.starts_with("@@") {
            if hunks_in_file >= max_hunks_per_file {
                if !file_truncated {
                    append_compact_line(
                        &mut output,
                        "...[additional hunks truncated]",
                        max_total_chars,
                    );
                    file_truncated = true;
                }
                continue;
            }
            hunks_in_file += 1;
        }

        let line_len = line.chars().count() + 1;
        let is_metadata = line.starts_with("diff --git ")
            || line.starts_with("index ")
            || line.starts_with("--- ")
            || line.starts_with("+++ ")
            || line.starts_with("@@");
        if !is_metadata && chars_in_file + line_len > max_chars_per_file {
            if !file_truncated {
                append_compact_line(&mut output, "...[file excerpt truncated]", max_total_chars);
                file_truncated = true;
            }
            continue;
        }

        if !append_compact_line(&mut output, line, max_total_chars) {
            break;
        }
        chars_in_file += line_len;
    }

    output.trim().to_string()
}

fn append_compact_line(output: &mut String, line: &str, max_total_chars: usize) -> bool {
    let candidate_len = output.chars().count() + line.chars().count() + 1;
    if candidate_len > max_total_chars {
        if !output.contains("\n...[patch truncated]") {
            if !output.is_empty() {
                output.push('\n');
            }
            output.push_str("...[patch truncated]");
        }
        return false;
    }
    if !output.is_empty() {
        output.push('\n');
    }
    output.push_str(line);
    true
}

fn sanitize_commit_message(message: &str) -> String {
    message
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .trim_matches('`')
        .trim()
        .to_string()
}

fn fallback_commit_message(diff: &str) -> String {
    let mut kinds = Vec::new();
    if diff.contains("new file mode") || diff.contains("+++ b/") {
        kinds.push("add");
    }
    if diff.contains("--- a/") && diff.contains("+++ /dev/null") {
        kinds.push("remove");
    }
    if diff.contains("@@") {
        kinds.push("update");
    }
    let verb = kinds.first().copied().unwrap_or("sync");
    format!("chore: {verb} local changes")
}

fn collect_commit_summary_input(root: &Path) -> Result<CommitSummaryInput> {
    let status = run_git(
        root,
        &["status", "--short", "--untracked-files=all"],
        None,
        None,
    )?;
    let unstaged_stat = run_git(
        root,
        &[
            "diff",
            "--no-ext-diff",
            "--minimal",
            "--stat=160,120",
            "--compact-summary",
        ],
        None,
        None,
    )?;
    let staged_stat = run_git(
        root,
        &[
            "diff",
            "--no-ext-diff",
            "--minimal",
            "--cached",
            "--stat=160,120",
            "--compact-summary",
        ],
        None,
        None,
    )?;
    let unstaged_patch = run_git(
        root,
        &["diff", "--no-ext-diff", "--minimal", "--unified=0"],
        None,
        None,
    )?;
    let staged_patch = run_git(
        root,
        &[
            "diff",
            "--no-ext-diff",
            "--minimal",
            "--cached",
            "--unified=0",
        ],
        None,
        None,
    )?;
    let raw_diff = format!(
        "Status:\n{status}\n\nUnstaged diff:\n{unstaged_patch}\n\nStaged diff:\n{staged_patch}"
    );
    Ok(CommitSummaryInput {
        status,
        unstaged_stat,
        staged_stat,
        unstaged_patch,
        staged_patch,
        raw_diff,
    })
}

fn git_stage_all(root: &Path) -> Result<()> {
    run_git(root, &["add", "-A"], None, None).map(|_| ())
}

fn git_has_staged_changes(root: &Path) -> Result<bool> {
    let output = run_git(root, &["diff", "--cached", "--name-only"], None, None)?;
    Ok(!output.trim().is_empty())
}

fn git_commit_all(root: &Path, message: &str) -> Result<()> {
    if !git_has_staged_changes(root)? {
        return Ok(());
    }
    let mut args = vec!["commit", "-m", message];
    let has_name = run_git(root, &["config", "--get", "user.name"], None, None).is_ok();
    let has_email = run_git(root, &["config", "--get", "user.email"], None, None).is_ok();
    let mut prefixed: Vec<&str> = Vec::new();
    if !has_name {
        prefixed.extend(["-c", "user.name=d1v-cli"]);
    }
    if !has_email {
        prefixed.extend(["-c", "user.email=noreply@d1v.ai"]);
    }
    prefixed.append(&mut args);
    run_git(root, &prefixed, None, None).map(|_| ())
}

fn is_git_repository(root: &Path) -> Result<bool> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .with_context(|| format!("failed to run git in {}", root.display()))?;
    Ok(output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == "true")
}

fn git_current_branch(root: &Path) -> Result<Option<String>> {
    let branch = run_git(root, &["rev-parse", "--abbrev-ref", "HEAD"], None, None)?;
    let trimmed = branch.trim();
    if trimmed.is_empty() || trimmed == "HEAD" {
        Ok(None)
    } else {
        Ok(Some(trimmed.to_string()))
    }
}

fn git_is_dirty(root: &Path) -> Result<bool> {
    let output = run_git(root, &["status", "--porcelain"], None, None)?;
    Ok(!output.trim().is_empty())
}

fn git_head_revision(root: &Path) -> Result<String> {
    Ok(run_git(root, &["rev-parse", "HEAD"], None, None)?
        .trim()
        .to_string())
}

fn git_fetch_branch(
    root: &Path,
    repo_url: &str,
    branch: &str,
    credential_config: Option<&str>,
) -> Result<()> {
    let mut args = Vec::new();
    if let Some(config) = credential_config {
        args.push("-c");
        args.push(config);
    }
    args.extend(["fetch", "--quiet", repo_url, branch]);
    run_git(root, &args, None, None).map(|_| ())
}

fn git_merge_fetch_head(root: &Path) -> Result<()> {
    run_git(root, &["merge", "--ff-only", "FETCH_HEAD"], None, None).map(|_| ())
}

fn git_push_head(
    root: &Path,
    repo_url: &str,
    branch: &str,
    credential_config: Option<&str>,
) -> Result<()> {
    let refspec = format!("HEAD:{branch}");
    let mut args = Vec::new();
    if let Some(config) = credential_config {
        args.push("-c");
        args.push(config);
    }
    args.extend(["push", "--quiet", repo_url, refspec.as_str()]);
    run_git(root, &args, None, None).map(|_| ())
}

fn with_temp_git_credentials<T>(
    root: &Path,
    repo_url: &str,
    credential: &GitHubProjectGitCredential,
    op: impl FnOnce(&str) -> Result<T>,
) -> Result<T> {
    let host = repository_host(repo_url);
    let credential_path = std::env::temp_dir().join(format!(
        "d1v-git-credential-{}-{}.txt",
        std::process::id(),
        Timestamp::now().as_second()
    ));
    fs::write(&credential_path, "")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&credential_path, fs::Permissions::from_mode(0o600))?;
    }

    let helper_value = format!(
        "credential.helper=store --file={}",
        credential_path.display()
    );
    let approve_input = format!(
        "protocol=https\nhost={host}\nusername={}\npassword={}\n\n",
        credential.username, credential.password
    );
    let approve_args = ["-c", helper_value.as_str(), "credential", "approve"];
    run_git(root, &approve_args, None, Some(&approve_input))?;

    let result = op(helper_value.as_str());
    let _ = fs::remove_file(&credential_path);
    result
}

fn repository_host(repo_url: &str) -> &str {
    repo_url
        .strip_prefix("https://")
        .and_then(|value| value.split('/').next())
        .filter(|value| !value.is_empty())
        .unwrap_or("github.com")
}

fn run_git(
    root: &Path,
    args: &[&str],
    envs: Option<&[(&str, &str)]>,
    stdin_input: Option<&str>,
) -> Result<String> {
    let mut command = Command::new("git");
    command.arg("-C").arg(root).args(args);
    if let Some(envs) = envs {
        command.envs(envs.iter().copied());
    }
    if stdin_input.is_some() {
        command.stdin(Stdio::piped());
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .with_context(|| format!("failed to spawn git in {}", root.display()))?;
    if let Some(input) = stdin_input
        && let Some(stdin) = child.stdin.as_mut()
    {
        stdin.write_all(input.as_bytes())?;
    }
    let output = child.wait_with_output()?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).to_string());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let detail = if stderr.is_empty() { stdout } else { stderr };
    Err(anyhow!("git {} failed: {}", args.join(" "), detail).into())
}

fn file_size(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn push_sample(samples: &mut Vec<String>, value: String) {
    if samples.len() < 8 {
        samples.push(value);
    }
}

fn should_ignore(rel: &str, is_dir: bool, extra_ignores: &BTreeSet<String>) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel);

    if extra_ignores.contains(rel) || extra_ignores.contains(name) {
        return true;
    }

    if is_dir {
        DEFAULT_EXCLUDED_DIRS.contains(&name)
    } else {
        DEFAULT_EXCLUDED_FILES.contains(&name)
            || name.ends_with(".log")
            || name.ends_with(".zip")
            || name.ends_with(".tar")
            || name.ends_with(".gz")
    }
}

fn is_risky_file(rel: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel).to_ascii_lowercase();
    name == ".env"
        || name.ends_with(".pem")
        || name.ends_with(".key")
        || name.contains("secret")
        || name.contains("credential")
}

fn detect_framework(root: &Path) -> Option<String> {
    let has = |name: &str| root.join(name).exists();

    if has("remix.config.js") || has("remix.config.mjs") || has("remix.config.ts") {
        Some("remix".to_string())
    } else if has("next.config.js") || has("next.config.mjs") || has("next.config.ts") {
        Some("nextjs".to_string())
    } else if has("vite.config.js") || has("vite.config.ts") || has("vite.config.mjs") {
        Some("vite".to_string())
    } else if has("Cargo.toml") {
        Some("rust".to_string())
    } else if has("pyproject.toml") || has("requirements.txt") {
        Some("python".to_string())
    } else if has("package.json") {
        Some("node".to_string())
    } else if has("Dockerfile") {
        Some("docker".to_string())
    } else {
        None
    }
}

fn detect_package_manager(root: &Path) -> Option<String> {
    let has = |name: &str| root.join(name).exists();

    if has("pnpm-lock.yaml") {
        Some("pnpm".to_string())
    } else if has("bun.lockb") || has("bun.lock") {
        Some("bun".to_string())
    } else if has("yarn.lock") {
        Some("yarn".to_string())
    } else if has("package-lock.json") {
        Some("npm".to_string())
    } else if has("Cargo.lock") || has("Cargo.toml") {
        Some("cargo".to_string())
    } else if has("uv.lock") {
        Some("uv".to_string())
    } else if has("poetry.lock") {
        Some("poetry".to_string())
    } else if has("requirements.txt") {
        Some("pip".to_string())
    } else {
        None
    }
}

/// Returns the PAI base URL ending in exactly one `/v1`.
/// The platform injects `https://pai.d1v.ai/v1`; hand-written values may omit `/v1`.
fn normalize_pai_base_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.ends_with("/v1") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/v1")
    }
}

#[cfg(test)]
mod tests {
    fn env_map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn env_upload_plan_skips_platform_keys_and_splits_new_and_changed() {
        let local = env_map(&[
            ("DATABASE_URL", "postgres://local"),
            ("D1V_PAI_API_KEY", "local"),
            ("PAY_API_TOKEN", "local"),
            ("MY_FLAG", "on"),
            ("THEME", "dark"),
            ("SAME", "1"),
            ("EMPTY", ""),
        ]);
        let cloud = env_map(&[
            ("DATABASE_URL", "postgres://cloud"),
            ("THEME", "light"),
            ("SAME", "1"),
        ]);
        let plan = plan_env_upload(&local, &cloud);
        assert_eq!(plan.added, vec![("MY_FLAG".to_string(), "on".to_string())]);
        assert_eq!(
            plan.changed,
            vec![("THEME".to_string(), "dark".to_string())]
        );
    }

    #[test]
    fn env_line_quotes_values_that_need_it() {
        assert_eq!(env_line("A", "plain"), "A=plain\n");
        assert_eq!(env_line("B", "has space"), "B=\"has space\"\n");
        assert_eq!(env_line("C", "say \"hi\""), "C=\"say \\\"hi\\\"\"\n");
    }

    fn template(repo: &str) -> d1v_api::api::projects::Template {
        d1v_api::api::projects::Template {
            template_repo: repo.to_string(),
            name: repo.to_string(),
            description: String::new(),
            category: None,
            kind: None,
            featured: None,
            rank: None,
        }
    }

    #[test]
    fn create_resolves_short_and_full_template_names() {
        let templates = vec![
            template("d1v-community/remix-neon-auth-pay"),
            template("d1v-community/html-template"),
        ];
        assert_eq!(
            resolve_template("remix-neon-auth-pay", &templates).unwrap(),
            "d1v-community/remix-neon-auth-pay"
        );
        assert_eq!(
            resolve_template("d1v-community/html-template", &templates).unwrap(),
            "d1v-community/html-template"
        );
        let error = resolve_template("nope", &templates)
            .unwrap_err()
            .to_string();
        assert!(error.contains("remix-neon-auth-pay"));
    }

    #[test]
    fn create_validates_app_names() {
        assert!(validate_app_name("my-app").is_ok());
        assert!(validate_app_name("my_app.v2").is_ok());
        assert!(validate_app_name("").is_err());
        assert!(validate_app_name(".hidden").is_err());
        assert!(validate_app_name("-x").is_err());
        assert!(validate_app_name("a/b").is_err());
        assert!(validate_app_name("中文").is_err());
    }

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let unique = format!(
            "d1v-cli-workspace-test-{name}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let path = std::env::temp_dir().join(unique);
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn detects_framework_and_package_manager() {
        let dir = temp_dir("detect");
        fs::write(dir.join("package.json"), "{}").unwrap();
        fs::write(dir.join("remix.config.ts"), "export default {}").unwrap();
        fs::write(dir.join("pnpm-lock.yaml"), "lockfileVersion: 9").unwrap();

        let scan = scan_workspace(&dir).unwrap();
        assert_eq!(scan.framework.as_deref(), Some("remix"));
        assert_eq!(scan.package_manager.as_deref(), Some("pnpm"));

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn respects_default_and_custom_ignores() {
        let dir = temp_dir("ignore");
        fs::create_dir_all(dir.join("node_modules/pkg")).unwrap();
        fs::write(dir.join("node_modules/pkg/index.js"), "ignored").unwrap();
        fs::write(dir.join(".d1vignore"), "tmp.txt\n").unwrap();
        fs::write(dir.join("tmp.txt"), "ignored").unwrap();
        fs::write(dir.join("app.ts"), "included").unwrap();

        let scan = scan_workspace(&dir).unwrap();
        assert_eq!(scan.included_files, 2);
        assert!(scan.excluded_files >= 2);
        assert!(
            scan.excluded_samples
                .iter()
                .any(|item| item == "node_modules")
        );
        assert!(scan.excluded_samples.iter().any(|item| item == "tmp.txt"));

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn writes_and_finds_workspace_metadata() {
        let dir = temp_dir("metadata");
        let nested = dir.join("src/routes");
        fs::create_dir_all(&nested).unwrap();

        let metadata = WorkspaceMetadata {
            version: 1,
            project_id: Some("proj_123".to_string()),
            workspace_id: None,
            project_name: "sample".to_string(),
            root_path: dir.display().to_string(),
            framework: Some("remix".to_string()),
            package_manager: Some("pnpm".to_string()),
            remote_revision: None,
            last_pull_revision: None,
            last_push_revision: None,
            created_by_cli_version: "0.1.0".to_string(),
            ignore_profile_version: IGNORE_PROFILE_VERSION,
            bound_at: Timestamp::now().to_string(),
            updated_at: Timestamp::now().to_string(),
        };

        write_workspace_metadata(&dir, &metadata).unwrap();
        let root = find_workspace_root(&nested).unwrap().unwrap();
        let loaded = read_workspace_metadata(&root).unwrap();

        assert_eq!(loaded.project_id.as_deref(), Some("proj_123"));
        assert_eq!(loaded.project_name, "sample");

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn resolves_bound_project_id_from_nested_workspace_path() {
        let dir = temp_dir("resolve-project-id");
        let nested = dir.join("app/pages");
        fs::create_dir_all(&nested).unwrap();

        let metadata = WorkspaceMetadata {
            version: 1,
            project_id: Some("proj_nested".to_string()),
            workspace_id: None,
            project_name: "sample".to_string(),
            root_path: dir.display().to_string(),
            framework: None,
            package_manager: None,
            remote_revision: None,
            last_pull_revision: None,
            last_push_revision: None,
            created_by_cli_version: "0.1.0".to_string(),
            ignore_profile_version: IGNORE_PROFILE_VERSION,
            bound_at: Timestamp::now().to_string(),
            updated_at: Timestamp::now().to_string(),
        };

        write_workspace_metadata(&dir, &metadata).unwrap();

        let resolved = resolve_bound_project_id(Some(&nested)).unwrap();
        assert_eq!(resolved.as_deref(), Some("proj_nested"));

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn resolves_project_id_from_env_file() {
        let dir = temp_dir("resolve-env-project-id");
        fs::write(
            dir.join(".env"),
            "OTHER=value\nexport D1V_PROJECT_ID=project_from_env\n",
        )
        .unwrap();
        assert_eq!(
            resolve_env_project_id(Some(&dir)).unwrap().as_deref(),
            Some("project_from_env")
        );
    }

    #[test]
    fn collect_upload_files_keeps_root_env_and_ignores_build_outputs() {
        let dir = temp_dir("upload-files");
        fs::create_dir_all(dir.join("target/debug")).unwrap();
        fs::write(dir.join(".env"), "SECRET=1\n").unwrap();
        fs::write(dir.join("package.json"), "{}").unwrap();
        fs::write(dir.join("target/debug/app"), "ignored").unwrap();

        let files = collect_upload_files(&dir).unwrap();
        let paths = files
            .iter()
            .map(|item| item.path.as_str())
            .collect::<Vec<_>>();

        assert!(paths.contains(&".env"));
        assert!(paths.contains(&"package.json"));
        assert!(!paths.iter().any(|path| path.starts_with("target/")));

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn normalize_pai_base_url_appends_v1_once() {
        assert_eq!(
            normalize_pai_base_url("https://pai.d1v.ai/v1"),
            "https://pai.d1v.ai/v1"
        );
        assert_eq!(
            normalize_pai_base_url("https://pai.d1v.ai/v1/"),
            "https://pai.d1v.ai/v1"
        );
        assert_eq!(
            normalize_pai_base_url(" https://pai.d1v.ai "),
            "https://pai.d1v.ai/v1"
        );
        assert_eq!(normalize_pai_base_url(""), "");
    }

    #[test]
    fn parse_env_file_reads_pai_keys() {
        let dir = temp_dir("pai-env");
        let env_path = dir.join(".env");
        fs::write(
            &env_path,
            "D1V_PAI_BASE_URL=https://pai.d1v.ai\nexport D1V_PAI_API_KEY=test-key\nD1V_PAI_MODEL=gpt-4.1-mini\n",
        )
        .unwrap();

        let parsed = parse_env_file(&env_path).unwrap();
        assert_eq!(
            parsed.get("D1V_PAI_BASE_URL").map(String::as_str),
            Some("https://pai.d1v.ai")
        );
        assert_eq!(
            parsed.get("D1V_PAI_API_KEY").map(String::as_str),
            Some("test-key")
        );
        assert_eq!(
            parsed.get("D1V_PAI_MODEL").map(String::as_str),
            Some("gpt-4.1-mini")
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn merge_provisioned_env_updates_cloud_keys_and_keeps_local_entries() {
        let dir = temp_dir("provisioned-env");
        fs::write(dir.join(".env"), "LOCAL_ONLY=yes\nD1V_PAI_API_KEY=old\n").unwrap();
        let variables = vec![
            d1v_api::api::projects::ProvisionedEnvironmentVariable {
                key: "D1V_PAI_API_KEY".to_string(),
                value: "new".to_string(),
                ..Default::default()
            },
            d1v_api::api::projects::ProvisionedEnvironmentVariable {
                key: "DATABASE_URL".to_string(),
                value: "postgres://example".to_string(),
                description: Some("Neon Postgres connection string".to_string()),
                ..Default::default()
            },
        ];

        assert_eq!(merge_provisioned_env(&dir, &variables).unwrap(), 2);
        let expected = format!(
            "LOCAL_ONLY=yes\nD1V_PAI_API_KEY=new\n\n# Provisioned by d1v. What each variable means: {ENV_REFERENCE_URL}\n# Neon Postgres connection string\nDATABASE_URL=postgres://example\n"
        );
        assert_eq!(fs::read_to_string(dir.join(".env")).unwrap(), expected);

        // 再次合并只更新值，不重复写说明
        assert_eq!(merge_provisioned_env(&dir, &variables).unwrap(), 2);
        assert_eq!(fs::read_to_string(dir.join(".env")).unwrap(), expected);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn parses_exported_env_and_ignores_comments() {
        let parsed = parse_env_content(
            "# Generated by D1V\nD1V_PAI_API_KEY=secret\nDATABASE_URL=\"postgres://db\"\n",
        );
        assert_eq!(
            parsed.get("D1V_PAI_API_KEY").map(String::as_str),
            Some("secret")
        );
        assert_eq!(
            parsed.get("DATABASE_URL").map(String::as_str),
            Some("postgres://db")
        );
    }

    #[test]
    fn existing_project_selection_only_requests_missing_services() {
        let keys = BTreeSet::from([
            "D1V_PAI_API_KEY".to_string(),
            "STORAGE_API_KEY".to_string(),
            "PAY_API_TOKEN".to_string(),
            "DATABASE_URL".to_string(),
        ]);
        let args = InitArgs {
            path: PathBuf::from("."),
            name: None,
            project_id: None,
            force: false,
            dry_run: true,
            mode: None,
            environment_only: false,
            no_pai: false,
            no_storage: false,
            pay: false,
            database: false,
            no_email: false,
        };
        let selection = EnvironmentSelection::from_args(&args, Some(&keys)).unwrap();
        assert!(!selection.pai && !selection.storage && !selection.pay && !selection.database);
        assert!(selection.email);
    }

    #[test]
    fn fallback_commit_message_is_stable() {
        let diff = "Status:\n M src/main.rs\n\nUnstaged diff:\n@@\n+hello\n";
        assert_eq!(fallback_commit_message(diff), "chore: update local changes");
        assert_eq!(
            sanitize_commit_message("`feat: add auth flow`\nbody"),
            "feat: add auth flow"
        );
    }

    fn run_git_ok(root: &Path, args: &[&str]) {
        run_git(root, args, None, None).unwrap();
    }

    fn normalize_text(value: String) -> String {
        value.replace("\r\n", "\n")
    }

    #[test]
    fn git_helpers_report_repo_state() {
        let dir = temp_dir("git-state");
        run_git_ok(&dir, &["init", "-b", "main"]);
        fs::write(dir.join("README.md"), "hello\n").unwrap();
        run_git_ok(&dir, &["add", "README.md"]);
        run_git_ok(
            &dir,
            &[
                "-c",
                "user.name=D1V Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );

        assert!(is_git_repository(&dir).unwrap());
        assert_eq!(git_current_branch(&dir).unwrap().as_deref(), Some("main"));
        assert!(!git_is_dirty(&dir).unwrap());

        fs::write(dir.join("README.md"), "changed\n").unwrap();
        assert!(git_is_dirty(&dir).unwrap());

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn git_helpers_pull_fast_forward_syncs_changes() {
        let remote = temp_dir("remote-bare");
        run_git_ok(&remote, &["init", "--bare"]);

        let seed = temp_dir("seed");
        run_git_ok(&seed, &["init", "-b", "dev"]);
        run_git_ok(
            &seed,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        fs::write(seed.join("app.txt"), "v1\n").unwrap();
        run_git_ok(&seed, &["add", "app.txt"]);
        run_git_ok(
            &seed,
            &[
                "-c",
                "user.name=D1V Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "seed",
            ],
        );
        run_git_ok(&seed, &["push", "-u", "origin", "dev"]);

        let workspace = temp_dir("pull-workspace");
        run_git_ok(
            Path::new(std::env::temp_dir().as_path()),
            &[
                "clone",
                "--branch",
                "dev",
                remote.to_str().unwrap(),
                workspace.to_str().unwrap(),
            ],
        );

        fs::write(seed.join("app.txt"), "v2\n").unwrap();
        run_git_ok(&seed, &["add", "app.txt"]);
        run_git_ok(
            &seed,
            &[
                "-c",
                "user.name=D1V Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "update",
            ],
        );
        run_git_ok(&seed, &["push", "origin", "dev"]);

        git_fetch_branch(&workspace, remote.to_str().unwrap(), "dev", None).unwrap();
        git_merge_fetch_head(&workspace).unwrap();
        assert_eq!(
            normalize_text(fs::read_to_string(workspace.join("app.txt")).unwrap()),
            "v2\n"
        );

        fs::remove_dir_all(seed).unwrap();
        fs::remove_dir_all(workspace).unwrap();
        fs::remove_dir_all(remote).unwrap();
    }

    #[test]
    fn git_helpers_push_head_to_remote_branch() {
        let remote = temp_dir("push-remote");
        run_git_ok(&remote, &["init", "--bare"]);

        let seed = temp_dir("push-seed");
        run_git_ok(&seed, &["init", "-b", "dev"]);
        run_git_ok(
            &seed,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        fs::write(seed.join("app.txt"), "v1\n").unwrap();
        run_git_ok(&seed, &["add", "app.txt"]);
        run_git_ok(
            &seed,
            &[
                "-c",
                "user.name=D1V Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "seed",
            ],
        );
        run_git_ok(&seed, &["push", "-u", "origin", "dev"]);

        let workspace = temp_dir("push-workspace");
        run_git_ok(
            Path::new(std::env::temp_dir().as_path()),
            &[
                "clone",
                "--branch",
                "dev",
                remote.to_str().unwrap(),
                workspace.to_str().unwrap(),
            ],
        );
        fs::write(workspace.join("app.txt"), "v2\n").unwrap();
        run_git_ok(&workspace, &["add", "app.txt"]);
        run_git_ok(
            &workspace,
            &[
                "-c",
                "user.name=D1V Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "local update",
            ],
        );

        git_push_head(&workspace, remote.to_str().unwrap(), "dev", None).unwrap();

        let verify = temp_dir("push-verify");
        run_git_ok(
            Path::new(std::env::temp_dir().as_path()),
            &[
                "clone",
                "--branch",
                "dev",
                remote.to_str().unwrap(),
                verify.to_str().unwrap(),
            ],
        );
        assert_eq!(
            normalize_text(fs::read_to_string(verify.join("app.txt")).unwrap()),
            "v2\n"
        );

        fs::remove_dir_all(seed).unwrap();
        fs::remove_dir_all(workspace).unwrap();
        fs::remove_dir_all(verify).unwrap();
        fs::remove_dir_all(remote).unwrap();
    }

    #[test]
    fn compact_patch_for_prompt_truncates_large_patch_gracefully() {
        let diff = [
            "diff --git a/a.txt b/a.txt",
            "index 1111111..2222222 100644",
            "--- a/a.txt",
            "+++ b/a.txt",
            "@@ -1 +1 @@",
            "-old line",
            "+new line",
            "@@ -10 +10 @@",
            "-another old line",
            "+another new line",
            "@@ -20 +20 @@",
            "-third old line",
            "+third new line",
            "diff --git a/b.txt b/b.txt",
            "index 3333333..4444444 100644",
            "--- a/b.txt",
            "+++ b/b.txt",
            "@@ -1 +1 @@",
            "-before",
            "+after",
        ]
        .join("\n");

        let compact = compact_patch_for_prompt(&diff, 1, 2, 200, 600);
        assert!(compact.contains("diff --git a/a.txt b/a.txt"));
        assert!(compact.contains("...[additional hunks truncated]"));
        assert!(!compact.contains("diff --git a/b.txt b/b.txt"));
        assert!(compact.contains("...[additional files truncated]"));
    }

    #[test]
    fn build_commit_summary_prompt_variants_shrink_context_progressively() {
        let input = CommitSummaryInput {
            status: " M src/main.rs\n?? src/new.rs".to_string(),
            unstaged_stat: " src/main.rs | 12 ++++++------".to_string(),
            staged_stat: " src/new.rs | 30 ++++++++++++++++++++++++++++++".to_string(),
            unstaged_patch: [
                "diff --git a/src/main.rs b/src/main.rs",
                "@@ -1 +1 @@",
                "-old",
                "+new",
            ]
            .join("\n"),
            staged_patch: [
                "diff --git a/src/new.rs b/src/new.rs",
                "@@ -0,0 +1,3 @@",
                "+one",
                "+two",
                "+three",
            ]
            .join("\n"),
            raw_diff: "placeholder".to_string(),
        };

        let prompts = build_commit_summary_prompt_variants(&input);
        assert!(prompts.len() >= 2);
        assert!(prompts[0].len() >= prompts[1].len());
        assert!(prompts.last().unwrap().contains("Diff stats:"));
        assert!(!prompts.last().unwrap().contains("Patch excerpts:"));
    }
}

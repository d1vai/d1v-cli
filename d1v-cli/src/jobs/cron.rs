//! `d1v cron`: project crons on d1v Jobs.

use std::path::{Path, PathBuf};

use clap::{Args, Subcommand, ValueEnum};
use reqwest::Method;
use serde_json::{Value, json};

use super::config::{self, CronSpec};
use super::{
    JobsClient, JobsConnArgs, JobsError, ListView, MessageView, ObjectView, connect, field_str,
    list_items, object, parse_body,
};
use crate::{Context, Result};

#[derive(Args)]
pub struct CronArgs {
    #[command(flatten)]
    pub conn: JobsConnArgs,
    #[command(subcommand)]
    pub command: CronCommand,
}

#[derive(Subcommand)]
pub enum CronCommand {
    /// List the project's crons
    #[command(alias = "list")]
    Ls,
    /// Create a cron that calls a path of the project on a schedule
    Add(CronAddArgs),
    /// Change a cron
    Update(CronUpdateArgs),
    /// Delete a cron
    #[command(alias = "delete", alias = "remove")]
    Rm {
        /// Cron ID (cron_…)
        id: String,
    },
    /// Trigger a cron now; prints the job it created
    Run {
        /// Cron ID (cron_…)
        id: String,
    },
    /// Replace the crons declared in d1v.json (PUT /v1/crons); dashboard/API crons are kept
    Sync(CronSyncArgs),
    /// Show the project's delivery log (jobs and cron runs), newest first
    Logs(CronLogsArgs),
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum CronTarget {
    Production,
    Development,
}

impl CronTarget {
    fn as_str(self) -> &'static str {
        match self {
            Self::Production => "production",
            Self::Development => "development",
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
#[value(rename_all = "UPPER")]
pub enum CronMethod {
    #[value(alias = "get")]
    Get,
    #[value(alias = "post")]
    Post,
}

impl CronMethod {
    fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
        }
    }
}

/// Optional cron fields shared by `add` and `update`.
#[derive(Args, Debug, Default)]
pub struct CronOptions {
    /// IANA timezone for the schedule [server default: UTC]
    #[arg(long)]
    pub timezone: Option<String>,
    /// Which deployment the path is appended to [server default: production]
    #[arg(long, value_enum)]
    pub target: Option<CronTarget>,
    /// HTTP method [server default: POST]
    #[arg(long, value_enum)]
    pub method: Option<CronMethod>,
    /// Retry failed runs with backoff, up to 3 attempts (`--retry` or `--retry=false`)
    #[arg(long, num_args = 0..=1, default_missing_value = "true", value_name = "BOOL")]
    pub retry: Option<bool>,
    /// Request body: JSON, or sent as a plain string
    #[arg(long)]
    pub body: Option<String>,
    /// Enable or pause the cron (`--enabled=false` pauses)
    #[arg(long, num_args = 0..=1, default_missing_value = "true", value_name = "BOOL")]
    pub enabled: Option<bool>,
}

#[derive(Args, Debug)]
pub struct CronAddArgs {
    /// Unique cron name
    #[arg(long)]
    pub name: String,
    /// Path on the project's deployment, e.g. /api/cron/cleanup
    #[arg(long)]
    pub path: String,
    /// `*/5 * * * *`, `@daily`, or `every 5m`
    #[arg(long)]
    pub schedule: String,
    #[command(flatten)]
    pub options: CronOptions,
}

#[derive(Args, Debug)]
pub struct CronUpdateArgs {
    /// Cron ID (cron_…)
    pub id: String,
    /// New name
    #[arg(long)]
    pub name: Option<String>,
    /// New path
    #[arg(long)]
    pub path: Option<String>,
    /// New schedule
    #[arg(long)]
    pub schedule: Option<String>,
    #[command(flatten)]
    pub options: CronOptions,
}

#[derive(Args, Debug)]
pub struct CronSyncArgs {
    /// Config file [default: d1v.json in --dir or the current directory]
    #[arg(long)]
    pub file: Option<PathBuf>,
    /// Validate and show what would change without changing anything
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum DeliveryStatus {
    Failed,
    Succeeded,
}

#[derive(Args, Debug)]
pub struct CronLogsArgs {
    /// Only failed or succeeded deliveries
    #[arg(long, value_enum)]
    pub status: Option<DeliveryStatus>,
    /// Maximum number of deliveries
    #[arg(long, default_value_t = 50)]
    pub limit: u32,
    /// Page cursor from a previous call
    #[arg(long)]
    pub cursor: Option<String>,
}

const CRON_COLUMNS: &[(&str, &str)] = &[
    ("ID", "id"),
    ("Name", "name"),
    ("Schedule", "schedule"),
    ("TZ", "timezone"),
    ("Target", "target"),
    ("Path", "path"),
    ("Enabled", "enabled"),
    ("Source", "source"),
    ("Next run", "nextRunAt"),
    ("Last", "lastStatus"),
];

const DELIVERY_COLUMNS: &[(&str, &str)] = &[
    ("Started", "startedAt"),
    ("Status", "status"),
    ("OK", "ok"),
    ("Attempt", "attempt"),
    ("Job", "jobId"),
    ("Cron", "cronId"),
    ("URL", "url"),
    ("ms", "durationMs"),
    ("Error", "error"),
];

fn validate_path(path: &str) -> std::result::Result<(), JobsError> {
    if path.starts_with('/') {
        Ok(())
    } else {
        Err(JobsError::Validation(vec![format!(
            "--path must start with / (got {path:?})"
        )]))
    }
}

fn options_body(options: &CronOptions) -> Vec<(&'static str, Option<Value>)> {
    vec![
        ("timezone", options.timezone.clone().map(Value::String)),
        ("target", options.target.map(|t| json!(t.as_str()))),
        ("method", options.method.map(|m| json!(m.as_str()))),
        ("body", options.body.as_deref().map(parse_body)),
        ("enabled", options.enabled.map(Value::Bool)),
        ("retry", options.retry.map(Value::Bool)),
    ]
}

/// `POST /v1/crons` body.
pub fn add_body(args: &CronAddArgs) -> std::result::Result<Value, JobsError> {
    validate_path(&args.path)?;
    if !config::schedule_looks_valid(&args.schedule) {
        return Err(JobsError::Validation(vec![format!(
            "--schedule {:?} is not a 5-field cron expression, @hourly/@daily/@weekly/@monthly, or \"every 5m\"",
            args.schedule
        )]));
    }
    let mut pairs = vec![
        ("name", Some(json!(args.name))),
        ("path", Some(json!(args.path))),
        ("schedule", Some(json!(args.schedule))),
    ];
    pairs.extend(options_body(&args.options));
    Ok(object(pairs))
}

/// `PATCH /v1/crons/{id}` body; only the flags given.
pub fn update_body(args: &CronUpdateArgs) -> std::result::Result<Value, JobsError> {
    if let Some(path) = &args.path {
        validate_path(path)?;
    }
    let mut pairs = vec![
        ("name", args.name.clone().map(Value::String)),
        ("path", args.path.clone().map(Value::String)),
        ("schedule", args.schedule.clone().map(Value::String)),
    ];
    pairs.extend(options_body(&args.options));
    let body = object(pairs);
    if body.as_object().is_some_and(|map| map.is_empty()) {
        return Err(JobsError::Validation(vec![
            "nothing to update: pass at least one of --name, --path, --schedule, --timezone, --target, --method, --retry, --body, --enabled".into(),
        ]));
    }
    Ok(body)
}

pub fn logs_query(args: &CronLogsArgs) -> Vec<(&'static str, String)> {
    let mut query = vec![("limit", args.limit.to_string())];
    if let Some(status) = args.status {
        query.push((
            "status",
            match status {
                DeliveryStatus::Failed => "failed",
                DeliveryStatus::Succeeded => "succeeded",
            }
            .to_string(),
        ));
    }
    if let Some(cursor) = &args.cursor {
        query.push(("cursor", cursor.clone()));
    }
    query
}

/// `created`/`updated`/`deleted` may be counts or arrays; show a count either way.
fn count(value: Option<&Value>) -> u64 {
    match value {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(Value::Array(items)) => items.len() as u64,
        _ => 0,
    }
}

pub async fn sync(
    client: &JobsClient,
    specs: &[CronSpec],
) -> std::result::Result<Value, JobsError> {
    client
        .request(
            Method::PUT,
            &["crons"],
            &[],
            Some(&json!({ "crons": specs })),
        )
        .await
}

/// True when `d1v.json` has a top-level `"crons"` key (an empty list counts: it removes the
/// crons the file used to manage).
pub fn declares_crons(content: &str) -> bool {
    serde_json::from_str::<Value>(content)
        .ok()
        .and_then(|value| value.get("crons").cloned())
        .is_some()
}

/// Called after a successful `d1v deploy`: applies the crons declared in `<dir>/d1v.json`, so
/// crons ship with the code that serves them. Problems are reported as hints and never fail
/// the deploy, which already succeeded.
pub async fn sync_after_deploy(ctx: &Context, dir: &Path, project_id: &str) {
    let file = dir.join("d1v.json");
    let Ok(content) = std::fs::read_to_string(&file) else {
        return;
    };
    if !declares_crons(&content) {
        return;
    }
    let result = async {
        let specs = config::parse(&content)?;
        let conn = JobsConnArgs {
            token: None,
            dir: Some(dir.to_path_buf()),
            project_id: Some(project_id.to_string()),
        };
        let client = connect(ctx, &conn).await?;
        let data = sync(&client, &specs).await?;
        Ok::<_, crate::error::Error>((specs.len(), data))
    }
    .await;
    match result {
        Ok((total, data)) => ctx.output.hint(&format!(
            "Synced {total} crons from d1v.json: {} created, {} updated, {} deleted",
            count(data.get("created")),
            count(data.get("updated")),
            count(data.get("deleted")),
        )),
        Err(err) => ctx.output.hint(&format!(
            "The deploy succeeded, but syncing crons from d1v.json failed: {err}. Fix d1v.json and run `d1v cron sync`."
        )),
    }
}

pub async fn run(ctx: &Context, args: CronArgs) -> Result<()> {
    let CronArgs { conn, command } = args;

    if let CronCommand::Sync(sync_args) = &command {
        return run_sync(ctx, &conn, sync_args).await;
    }
    // Validate flags before resolving a token, so typos fail fast and offline.
    let body = match &command {
        CronCommand::Add(add) => Some(add_body(add)?),
        CronCommand::Update(update) => Some(update_body(update)?),
        _ => None,
    };

    let client = connect(ctx, &conn).await?;
    match command {
        CronCommand::Ls => {
            let data = client.request(Method::GET, &["crons"], &[], None).await?;
            let (items, next) = list_items(&data);
            ctx.present(
                ListView {
                    items: &items,
                    columns: CRON_COLUMNS,
                    empty: "No crons. Add one with `d1v cron add` or declare them in d1v.json and run `d1v cron sync`.",
                    next_cursor: next.as_deref(),
                },
                &data,
            )
        }
        CronCommand::Add(_) => {
            let data = client
                .request(Method::POST, &["crons"], &[], body.as_ref())
                .await?;
            ctx.present(
                ObjectView {
                    title: Some(format!("Created cron {}", field_str(&data, "id"))),
                    value: &data,
                },
                &data,
            )
        }
        CronCommand::Update(update) => {
            let data = client
                .request(Method::PATCH, &["crons", &update.id], &[], body.as_ref())
                .await?;
            ctx.present(
                ObjectView {
                    title: Some(format!("Updated cron {}", update.id)),
                    value: &data,
                },
                &data,
            )
        }
        CronCommand::Rm { id } => {
            let data = client
                .request(Method::DELETE, &["crons", &id], &[], None)
                .await?;
            let json = if data.is_null() {
                json!({ "id": id, "deleted": true })
            } else {
                data
            };
            ctx.present(MessageView(format!("Deleted cron {id}")), &json)
        }
        CronCommand::Run { id } => {
            let data = client
                .request(Method::POST, &["crons", &id, "run"], &[], None)
                .await?;
            ctx.present(
                ObjectView {
                    title: Some(format!(
                        "Triggered cron {id}: job {} ({}). Check `d1v cron logs`.",
                        field_str(&data, "id"),
                        field_str(&data, "status")
                    )),
                    value: &data,
                },
                &data,
            )
        }
        CronCommand::Logs(logs) => {
            let data = client
                .request(Method::GET, &["deliveries"], &logs_query(&logs), None)
                .await?;
            let (items, next) = list_items(&data);
            ctx.present(
                ListView {
                    items: &items,
                    columns: DELIVERY_COLUMNS,
                    empty: "No deliveries yet.",
                    next_cursor: next.as_deref(),
                },
                &data,
            )
        }
        CronCommand::Sync(_) => unreachable!("handled above"),
    }
}

async fn run_sync(ctx: &Context, conn: &JobsConnArgs, args: &CronSyncArgs) -> Result<()> {
    let file = match &args.file {
        Some(file) => file.clone(),
        None => conn.dir()?.join("d1v.json"),
    };
    let specs = config::load(&file)?;
    let file_display = file.display().to_string();

    if args.dry_run {
        let remote = match connect(ctx, conn).await {
            Ok(client) => Some(client.request(Method::GET, &["crons"], &[], None).await?),
            Err(crate::error::Error::Jobs(JobsError::MissingToken(reason))) => {
                ctx.output.hint(&format!(
                    "{reason}. Showing validation only; the remote diff needs D1V_JOBS_TOKEN."
                ));
                None
            }
            Err(err) => return Err(err),
        };
        let plan = remote
            .as_ref()
            .map(|data| config::plan(&specs, &list_items(data).0));
        let json = json!({
            "dry_run": true,
            "file": file_display,
            "valid": true,
            "crons": specs,
            "plan": plan,
        });
        let text = match &plan {
            Some(plan) => format!(
                "{file_display} is valid ({} crons). Would create {:?}, update {:?}, delete {:?}; unchanged {:?}.",
                specs.len(),
                plan.create,
                plan.update,
                plan.delete,
                plan.unchanged
            ),
            None => format!("{file_display} is valid ({} crons).", specs.len()),
        };
        return ctx.present(MessageView(text), &json);
    }

    let client = connect(ctx, conn).await?;
    let data = sync(&client, &specs).await?;
    let (created, updated, deleted) = (
        count(data.get("created")),
        count(data.get("updated")),
        count(data.get("deleted")),
    );
    if matches!(ctx.output.format, crate::output::Format::Text) {
        ctx.success(format!(
            "Synced {} crons from {file_display}: {created} created, {updated} updated, {deleted} deleted",
            specs.len()
        ));
    }
    let crons = data
        .get("crons")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    ctx.present(
        ListView {
            items: &crons,
            columns: CRON_COLUMNS,
            empty: "No crons.",
            next_cursor: None,
        },
        &data,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use httpmock::Method::{DELETE, POST, PUT};
    use httpmock::MockServer;

    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        args: CronArgs,
    }

    fn parse(args: &[&str]) -> CronArgs {
        TestCli::try_parse_from(std::iter::once("cron").chain(args.iter().copied()))
            .unwrap()
            .args
    }

    #[test]
    fn add_flags_build_the_post_body() {
        let args = parse(&[
            "add",
            "--name",
            "cleanup",
            "--path",
            "/api/cron/cleanup",
            "--schedule",
            "*/5 * * * *",
            "--timezone",
            "Asia/Shanghai",
            "--target",
            "development",
            "--method",
            "get",
            "--retry",
            "--token",
            "jobs_live_x",
        ]);
        assert_eq!(args.conn.token.as_deref(), Some("jobs_live_x"));
        let CronCommand::Add(add) = args.command else {
            panic!("expected add");
        };
        assert_eq!(
            add_body(&add).unwrap(),
            json!({
                "name": "cleanup", "path": "/api/cron/cleanup", "schedule": "*/5 * * * *",
                "timezone": "Asia/Shanghai", "target": "development", "method": "GET", "retry": true
            })
        );
    }

    #[test]
    fn add_rejects_relative_path_and_bad_schedule() {
        let CronCommand::Add(add) = parse(&[
            "add",
            "--name",
            "a",
            "--path",
            "api",
            "--schedule",
            "@daily",
        ])
        .command
        else {
            panic!()
        };
        assert!(matches!(add_body(&add), Err(JobsError::Validation(_))));
        let CronCommand::Add(add) =
            parse(&["add", "--name", "a", "--path", "/a", "--schedule", "* *"]).command
        else {
            panic!()
        };
        assert!(matches!(add_body(&add), Err(JobsError::Validation(_))));
    }

    #[test]
    fn update_sends_only_given_fields() {
        let CronCommand::Update(update) = parse(&[
            "update",
            "cron_1",
            "--schedule",
            "@hourly",
            "--retry=false",
            "--enabled=false",
        ])
        .command
        else {
            panic!()
        };
        assert_eq!(
            update_body(&update).unwrap(),
            json!({"schedule": "@hourly", "retry": false, "enabled": false})
        );
        let CronCommand::Update(empty) = parse(&["update", "cron_1"]).command else {
            panic!()
        };
        assert!(update_body(&empty).is_err());
    }

    #[test]
    fn logs_query_params() {
        let CronCommand::Logs(logs) =
            parse(&["logs", "--status", "failed", "--limit", "5"]).command
        else {
            panic!()
        };
        assert_eq!(
            logs_query(&logs),
            vec![("limit", "5".to_string()), ("status", "failed".to_string())]
        );
    }

    #[test]
    fn declares_crons_only_with_a_crons_key() {
        assert!(declares_crons(r#"{"crons": []}"#));
        assert!(declares_crons(
            r#"{"name": "app", "crons": [{"name": "a"}]}"#
        ));
        assert!(!declares_crons(r#"{"name": "app"}"#));
        assert!(!declares_crons("not json"));
    }

    fn test_ctx() -> Context {
        Context::new_without_token_lookup(
            crate::output::Format::Json,
            anstream::ColorChoice::Never,
            crate::base_url::from_cli(Some("http://127.0.0.1:9".to_string())),
        )
        .unwrap()
    }

    fn temp_project(env: &str, d1v_json: Option<&str>) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "d1v-cron-deploy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".env"), env).unwrap();
        if let Some(content) = d1v_json {
            std::fs::write(dir.join("d1v.json"), content).unwrap();
        }
        dir
    }

    #[tokio::test]
    async fn deploy_syncs_crons_declared_in_d1v_json() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(PUT)
                .path("/v1/crons")
                .header("authorization", "Bearer jobs_live_abc")
                .json_body(json!({"crons": [
                    {"name": "cleanup", "path": "/api/cron/cleanup", "schedule": "*/5 * * * *"}
                ]}));
            then.status(200).json_body(json!({
                "success": true,
                "data": {"created": 1, "updated": 0, "deleted": 0, "crons": []}
            }));
        });
        let dir = temp_project(
            &format!(
                "D1V_JOBS_TOKEN=jobs_live_abc\nD1V_JOBS_API_URL={}\n",
                server.url("/v1")
            ),
            Some(
                r#"{"crons": [{"name": "cleanup", "path": "/api/cron/cleanup", "schedule": "*/5 * * * *"}]}"#,
            ),
        );
        sync_after_deploy(&test_ctx(), &dir, "proj_1").await;
        mock.assert();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn deploy_skips_projects_without_crons_and_survives_bad_config() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(PUT).path("/v1/crons");
            then.status(200)
                .json_body(json!({"success": true, "data": {}}));
        });
        let env = format!(
            "D1V_JOBS_TOKEN=jobs_live_abc\nD1V_JOBS_API_URL={}\n",
            server.url("/v1")
        );
        for d1v_json in [
            None,
            Some(r#"{"name": "no crons here"}"#),
            Some(r#"{"crons": [{"name": "x"}]}"#),
        ] {
            let dir = temp_project(&env, d1v_json);
            sync_after_deploy(&test_ctx(), &dir, "proj_1").await; // must not panic or error
            std::fs::remove_dir_all(dir).unwrap();
        }
        mock.assert_hits(0);
    }

    #[tokio::test]
    async fn sync_puts_the_config_crons() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(PUT)
                .path("/v1/crons")
                .header("authorization", "Bearer jobs_live_abc")
                .json_body(json!({"crons": [
                    {"name": "cleanup", "path": "/api/cron/cleanup", "schedule": "*/5 * * * *"},
                    {"name": "digest", "path": "/api/cron/digest", "schedule": "0 9 * * 1", "timezone": "Asia/Shanghai"}
                ]}));
            then.status(200).json_body(json!({
                "success": true,
                "data": {"created": 1, "updated": 1, "deleted": 0, "crons": []}
            }));
        });
        let specs = config::parse(
            r#"{"crons": [
                { "name": "cleanup", "path": "/api/cron/cleanup", "schedule": "*/5 * * * *" },
                { "name": "digest", "path": "/api/cron/digest", "schedule": "0 9 * * 1", "timezone": "Asia/Shanghai" }
            ]}"#,
        )
        .unwrap();
        let client = JobsClient::new(&server.url("/v1"), "jobs_live_abc").unwrap();
        let data = sync(&client, &specs).await.unwrap();
        mock.assert();
        assert_eq!(count(data.get("created")), 1);
        assert_eq!(count(Some(&json!(["a", "b"]))), 2);
    }

    #[tokio::test]
    async fn run_and_rm_hit_cron_routes() {
        let server = MockServer::start();
        let run = server.mock(|when, then| {
            when.method(POST).path("/v1/crons/cron_1/run");
            then.status(201)
                .json_body(json!({"success": true, "data": {"id": "job_9", "source": "cron"}}));
        });
        let rm = server.mock(|when, then| {
            when.method(DELETE).path("/v1/crons/cron_1");
            then.status(200)
                .json_body(json!({"success": true, "data": null}));
        });
        let client = JobsClient::new(&server.url("/v1"), "t").unwrap();
        let job = client
            .request(Method::POST, &["crons", "cron_1", "run"], &[], None)
            .await
            .unwrap();
        assert_eq!(job["id"], "job_9");
        assert!(
            client
                .request(Method::DELETE, &["crons", "cron_1"], &[], None)
                .await
                .unwrap()
                .is_null()
        );
        run.assert();
        rm.assert();
    }
}

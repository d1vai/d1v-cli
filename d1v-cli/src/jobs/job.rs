//! `d1v jobs`: delayed one-off HTTP callbacks on d1v Jobs.

use clap::{ArgGroup, Args, Subcommand, ValueEnum};
use reqwest::Method;
use serde_json::{Map, Value, json};

use super::{
    JobsConnArgs, JobsError, ListView, ObjectView, connect, field_str, list_items, object,
    parse_body, parse_duration_secs,
};
use crate::{Context, Result};

#[derive(Args)]
pub struct JobsArgs {
    #[command(flatten)]
    pub conn: JobsConnArgs,
    #[command(subcommand)]
    pub command: JobsCommand,
}

#[derive(Subcommand)]
pub enum JobsCommand {
    /// List jobs, newest first
    #[command(alias = "list")]
    Ls(JobsLsArgs),
    /// Show one job, including its body and headers
    Get(JobRef),
    /// Cancel a scheduled or retrying job
    Cancel(JobRef),
    /// Send a job again now as a new job
    Replay {
        /// Job ID (job_…)
        id: String,
    },
    /// Schedule a one-off callback (handy for testing a handler)
    Schedule(ScheduleArgs),
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum JobStatus {
    Scheduled,
    Running,
    Retrying,
    Succeeded,
    Failed,
    Canceled,
}

impl JobStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Scheduled => "scheduled",
            Self::Running => "running",
            Self::Retrying => "retrying",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
        }
    }
}

#[derive(Args, Debug)]
pub struct JobsLsArgs {
    /// Only jobs in this status
    #[arg(long, value_enum)]
    pub status: Option<JobStatus>,
    /// Maximum number of jobs
    #[arg(long, default_value_t = 50)]
    pub limit: u32,
    /// Page cursor from a previous call
    #[arg(long)]
    pub cursor: Option<String>,
}

/// A job addressed by id or by idempotency key.
#[derive(Args, Debug)]
#[command(group(ArgGroup::new("job").required(true).args(["id", "key"])))]
pub struct JobRef {
    /// Job ID (job_…)
    pub id: Option<String>,
    /// Idempotency key given when the job was scheduled
    #[arg(long)]
    pub key: Option<String>,
}

impl JobRef {
    fn segments(&self) -> Vec<&str> {
        match (&self.id, &self.key) {
            (_, Some(key)) => vec!["jobs", "by-key", key.as_str()],
            (Some(id), None) => vec!["jobs", id.as_str()],
            (None, None) => unreachable!("clap requires id or --key"),
        }
    }

    fn label(&self) -> String {
        match (&self.id, &self.key) {
            (_, Some(key)) => format!("key {key}"),
            (Some(id), None) => id.clone(),
            (None, None) => String::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
#[value(rename_all = "UPPER")]
pub enum JobMethod {
    #[value(alias = "get")]
    Get,
    #[value(alias = "post")]
    Post,
    #[value(alias = "put")]
    Put,
    #[value(alias = "patch")]
    Patch,
    #[value(alias = "delete")]
    Delete,
}

impl JobMethod {
    fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
        }
    }
}

#[derive(Args, Debug)]
#[command(group(ArgGroup::new("target").required(true).args(["path", "url"])))]
pub struct ScheduleArgs {
    /// Path on the project's deployment (test token: development URL; live token: production URL)
    #[arg(long)]
    pub path: Option<String>,
    /// Full https URL on one of the project's allowed hosts
    #[arg(long)]
    pub url: Option<String>,
    /// Run after this delay: 10s, 5m, 1h, 2d, 1h30m [default: now]
    #[arg(long, conflicts_with = "at")]
    pub delay: Option<String>,
    /// Run at this time: ISO-8601 (2026-12-20T09:00:00Z) or unix seconds
    #[arg(long)]
    pub at: Option<String>,
    /// Request body: JSON, or sent as a plain string
    #[arg(long)]
    pub body: Option<String>,
    /// Idempotency key; scheduling the same key again returns the existing job
    #[arg(long)]
    pub key: Option<String>,
    /// HTTP method [server default: POST]
    #[arg(long, value_enum)]
    pub method: Option<JobMethod>,
    /// Extra request header, repeatable: --header 'x-tenant: a'
    #[arg(long = "header", value_name = "NAME: VALUE")]
    pub headers: Vec<String>,
    /// Maximum delivery attempts [server default: min(8, plan maximum)]
    #[arg(long)]
    pub max_attempts: Option<u32>,
    /// Per-attempt timeout in seconds, 1-30 [server default: 30]
    #[arg(long)]
    pub timeout: Option<u32>,
}

/// `POST /v1/jobs` body.
pub fn schedule_body(args: &ScheduleArgs) -> std::result::Result<Value, JobsError> {
    let mut errors = Vec::new();
    if let Some(path) = &args.path
        && !path.starts_with('/')
    {
        errors.push(format!("--path must start with / (got {path:?})"));
    }
    if let Some(url) = &args.url
        && !(url.starts_with("https://") || url.starts_with("http://"))
    {
        errors.push(format!("--url must be an https:// URL (got {url:?})"));
    }
    let delay_seconds = match args.delay.as_deref().map(parse_duration_secs) {
        Some(Ok(secs)) => Some(secs),
        Some(Err(err)) => {
            errors.push(format!("--delay: {err}"));
            None
        }
        None => None,
    };
    let run_at = match args.at.as_deref().map(str::trim) {
        Some(at) if at.chars().all(|ch| ch.is_ascii_digit()) && !at.is_empty() => {
            Some(json!(at.parse::<u64>().unwrap_or_default()))
        }
        Some(at) => match at.parse::<jiff::Timestamp>() {
            Ok(_) => Some(json!(at)),
            Err(err) => {
                errors.push(format!("--at {at:?} is not an ISO-8601 timestamp: {err}"));
                None
            }
        },
        None => None,
    };
    let mut headers = Map::new();
    for header in &args.headers {
        match header.split_once(':') {
            Some((name, value)) if !name.trim().is_empty() => {
                headers.insert(name.trim().to_string(), json!(value.trim()));
            }
            _ => errors.push(format!("--header {header:?} must look like 'name: value'")),
        }
    }
    if let Some(timeout) = args.timeout
        && !(1..=30).contains(&timeout)
    {
        errors.push(format!("--timeout must be 1-30 seconds (got {timeout})"));
    }
    if !errors.is_empty() {
        return Err(JobsError::Validation(errors));
    }

    Ok(object([
        ("path", args.path.clone().map(Value::String)),
        ("url", args.url.clone().map(Value::String)),
        ("delay_seconds", delay_seconds.map(|secs| json!(secs))),
        ("run_at", run_at),
        ("method", args.method.map(|m| json!(m.as_str()))),
        (
            "headers",
            (!headers.is_empty()).then_some(Value::Object(headers)),
        ),
        ("body", args.body.as_deref().map(parse_body)),
        ("idempotency_key", args.key.clone().map(Value::String)),
        ("max_attempts", args.max_attempts.map(|n| json!(n))),
        ("timeout_seconds", args.timeout.map(|n| json!(n))),
    ]))
}

pub fn ls_query(args: &JobsLsArgs) -> Vec<(&'static str, String)> {
    let mut query = vec![("limit", args.limit.to_string())];
    if let Some(status) = args.status {
        query.push(("status", status.as_str().to_string()));
    }
    if let Some(cursor) = &args.cursor {
        query.push(("cursor", cursor.clone()));
    }
    query
}

const JOB_COLUMNS: &[(&str, &str)] = &[
    ("ID", "id"),
    ("Status", "status"),
    ("Source", "source"),
    ("Run at", "runAt"),
    ("Attempts", "attempts"),
    ("Method", "method"),
    ("URL", "url"),
    ("Last", "lastStatus"),
    ("Error", "lastError"),
];

pub async fn run(ctx: &Context, args: JobsArgs) -> Result<()> {
    let JobsArgs { conn, command } = args;
    let body = match &command {
        JobsCommand::Schedule(schedule) => Some(schedule_body(schedule)?),
        _ => None,
    };
    let client = connect(ctx, &conn).await?;

    match command {
        JobsCommand::Ls(ls) => {
            let data = client
                .request(Method::GET, &["jobs"], &ls_query(&ls), None)
                .await?;
            let (items, next) = list_items(&data);
            ctx.present(
                ListView {
                    items: &items,
                    columns: JOB_COLUMNS,
                    empty: "No jobs.",
                    next_cursor: next.as_deref(),
                },
                &data,
            )
        }
        JobsCommand::Get(job) => {
            let data = client
                .request(Method::GET, &job.segments(), &[], None)
                .await?;
            ctx.present(
                ObjectView {
                    title: None,
                    value: &data,
                },
                &data,
            )
        }
        JobsCommand::Cancel(job) => {
            let data = client
                .request(Method::DELETE, &job.segments(), &[], None)
                .await?;
            ctx.present(
                ObjectView {
                    title: Some(format!(
                        "Canceled job {} ({})",
                        job.label(),
                        field_str(&data, "status")
                    )),
                    value: &data,
                },
                &data,
            )
        }
        JobsCommand::Replay { id } => {
            let data = client
                .request(Method::POST, &["jobs", &id, "replay"], &[], None)
                .await?;
            ctx.present(
                ObjectView {
                    title: Some(format!("Replayed {id} as job {}", field_str(&data, "id"))),
                    value: &data,
                },
                &data,
            )
        }
        JobsCommand::Schedule(_) => {
            let data = client
                .request(Method::POST, &["jobs"], &[], body.as_ref())
                .await?;
            let title = if data.get("existing").and_then(Value::as_bool) == Some(true) {
                format!(
                    "Job {} already exists for this key ({})",
                    field_str(&data, "id"),
                    field_str(&data, "status")
                )
            } else {
                format!(
                    "Scheduled job {} at {} -> {}. Check `d1v cron logs` after it runs.",
                    field_str(&data, "id"),
                    field_str(&data, "runAt"),
                    field_str(&data, "url")
                )
            };
            ctx.present(
                ObjectView {
                    title: Some(title),
                    value: &data,
                },
                &data,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::JobsClient;
    use clap::Parser;
    use httpmock::Method::{DELETE, POST};
    use httpmock::MockServer;

    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        args: JobsArgs,
    }

    fn parse(args: &[&str]) -> std::result::Result<JobsArgs, clap::Error> {
        TestCli::try_parse_from(std::iter::once("jobs").chain(args.iter().copied()))
            .map(|cli| cli.args)
    }

    fn schedule(args: &[&str]) -> ScheduleArgs {
        match parse(args).unwrap().command {
            JobsCommand::Schedule(schedule) => schedule,
            _ => panic!("expected schedule"),
        }
    }

    #[test]
    fn schedule_with_delay_body_and_key() {
        let args = schedule(&[
            "schedule",
            "--path",
            "/api/jobs/remind",
            "--delay",
            "1h",
            "--body",
            r#"{"bookingId":123}"#,
            "--key",
            "booking-123",
            "--header",
            "x-tenant: a",
        ]);
        assert_eq!(
            schedule_body(&args).unwrap(),
            json!({
                "path": "/api/jobs/remind", "delay_seconds": 3600,
                "body": {"bookingId": 123}, "idempotency_key": "booking-123",
                "headers": {"x-tenant": "a"}
            })
        );
    }

    #[test]
    fn schedule_at_iso_or_unix() {
        let args = schedule(&["schedule", "--path", "/x", "--at", "2026-12-20T09:00:00Z"]);
        assert_eq!(
            schedule_body(&args).unwrap()["run_at"],
            "2026-12-20T09:00:00Z"
        );
        let args = schedule(&["schedule", "--path", "/x", "--at", "1797238800"]);
        assert_eq!(schedule_body(&args).unwrap()["run_at"], 1797238800);
        let args = schedule(&["schedule", "--path", "/x", "--at", "tomorrow"]);
        assert!(schedule_body(&args).is_err());
    }

    #[test]
    fn schedule_needs_one_target_and_one_time() {
        assert!(parse(&["schedule"]).is_err());
        assert!(parse(&["schedule", "--path", "/x", "--url", "https://a"]).is_err());
        assert!(parse(&["schedule", "--path", "/x", "--delay", "1m", "--at", "1"]).is_err());
        let args = schedule(&[
            "schedule",
            "--path",
            "x",
            "--delay",
            "1y",
            "--timeout",
            "60",
        ]);
        let Err(JobsError::Validation(errors)) = schedule_body(&args) else {
            panic!("expected validation error");
        };
        assert_eq!(errors.len(), 3, "{errors:?}");
    }

    #[test]
    fn job_ref_by_id_or_key() {
        let JobsCommand::Get(job) = parse(&["get", "job_1"]).unwrap().command else {
            panic!()
        };
        assert_eq!(job.segments(), ["jobs", "job_1"]);
        let JobsCommand::Cancel(job) = parse(&["cancel", "--key", "k 1"]).unwrap().command else {
            panic!()
        };
        assert_eq!(job.segments(), ["jobs", "by-key", "k 1"]);
        assert!(parse(&["get"]).is_err());
    }

    #[test]
    fn ls_query_params() {
        let JobsCommand::Ls(ls) = parse(&["ls", "--status", "retrying"]).unwrap().command else {
            panic!()
        };
        assert_eq!(
            ls_query(&ls),
            vec![
                ("limit", "50".to_string()),
                ("status", "retrying".to_string())
            ]
        );
    }

    #[tokio::test]
    async fn schedule_and_cancel_by_key_requests() {
        let server = MockServer::start();
        let create = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/jobs")
                .header("authorization", "Bearer jobs_test_abc")
                .header("content-type", "application/json")
                .json_body(json!({"path": "/api/cb", "delay_seconds": 10}));
            then.status(201).json_body(json!({
                "success": true,
                "data": {"id": "job_1", "status": "scheduled", "runAt": "2026-12-16T00:00:10Z"}
            }));
        });
        let cancel = server.mock(|when, then| {
            when.method(DELETE).path("/v1/jobs/by-key/booking-1");
            then.status(200).json_body(json!({
                "success": true, "data": {"id": "job_1", "status": "canceled"}
            }));
        });
        let client = JobsClient::new(&server.url("/v1"), "jobs_test_abc").unwrap();
        let body = schedule_body(&schedule(&[
            "schedule", "--path", "/api/cb", "--delay", "10s",
        ]))
        .unwrap();
        let job = client
            .request(Method::POST, &["jobs"], &[], Some(&body))
            .await
            .unwrap();
        assert_eq!(job["id"], "job_1");
        let canceled = client
            .request(Method::DELETE, &["jobs", "by-key", "booking-1"], &[], None)
            .await
            .unwrap();
        assert_eq!(canceled["status"], "canceled");
        create.assert();
        cancel.assert();
    }
}

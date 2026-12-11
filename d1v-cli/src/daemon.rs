//! `d1v daemon`: the local daemon that runs coding-agent sessions for the D1V Mac app.

use std::time::Duration;

use clap::Subcommand;
use d1v_daemon::DaemonConfig;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
};

use crate::{
    Context,
    error::Result,
    text::{Line, Text},
};

/// Plain text, one line per line.
fn lines(text: &str) -> Text {
    text.lines().fold(Text::new(), |out, line| {
        out.line(Line::raw(line.to_string()))
    })
}

#[derive(Subcommand)]
pub enum DaemonCommand {
    /// Run the daemon in the foreground until interrupted
    Run,
    /// Show whether the daemon is running, and its sessions and background tasks
    Status,
    /// List background tasks of every session, with the session that started each
    Tasks {
        /// Include tasks that have already finished
        #[arg(long)]
        all: bool,
    },
}

pub async fn run(ctx: &Context, command: DaemonCommand) -> Result {
    match command {
        DaemonCommand::Run => {
            d1v_daemon::run(DaemonConfig::default())
                .await
                .map_err(|e| anyhow::anyhow!(e))?;
            Ok(())
        }
        DaemonCommand::Status => status(ctx).await,
        DaemonCommand::Tasks { all } => tasks(ctx, all).await,
    }
}

/// One request over a fresh connection, after the `hello` exchange.
async fn call(method: &str, params: Value) -> anyhow::Result<Option<(Value, Value)>> {
    let socket = DaemonConfig::default().paths.socket();
    let Ok(stream) = UnixStream::connect(&socket).await else {
        return Ok(None);
    };
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    let mut results = Vec::new();
    let requests = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "hello", "params": {
            "protocol": d1v_proto::PROTOCOL_VERSION, "client": "cli",
            "client_version": env!("CARGO_PKG_VERSION")}}),
        json!({"jsonrpc": "2.0", "id": 2, "method": method, "params": params}),
    ];
    for request in requests {
        write.write_all(format!("{request}\n").as_bytes()).await?;
        let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
            .await
            .map_err(|_| anyhow::anyhow!("the daemon did not answer"))??
            .ok_or_else(|| anyhow::anyhow!("the daemon closed the connection"))?;
        let frame: Value = serde_json::from_str(&line)?;
        if let Some(error) = frame.get("error").filter(|error| !error.is_null()) {
            anyhow::bail!("{}", error["message"].as_str().unwrap_or("request failed"));
        }
        results.push(frame["result"].clone());
    }
    let result = results.pop().unwrap_or_default();
    Ok(Some((results.pop().unwrap_or_default(), result)))
}

async fn status(ctx: &Context) -> Result {
    let socket = DaemonConfig::default().paths.socket();
    let Some((hello, sessions)) = call("sessions.list", json!({})).await? else {
        return ctx.present(
            lines(&format!("d1v daemon is not running ({})", socket.display())),
            &json!({"running": false, "socket": socket}),
        );
    };
    let (_, tasks) = call("tasks.list", json!({})).await?.unwrap_or_default();
    let sessions = sessions["sessions"].as_array().cloned().unwrap_or_default();
    let tasks = tasks["tasks"].as_array().cloned().unwrap_or_default();
    let text = format!(
        "d1v daemon {} is running (pid {})\nsocket: {}\nsessions: {}\nrunning tasks: {}",
        hello["daemon_version"].as_str().unwrap_or("?"),
        hello["pid"],
        socket.display(),
        sessions.len(),
        tasks.len(),
    );
    ctx.present(
        lines(&text),
        &json!({"running": true, "socket": socket, "daemon": hello,
                "sessions": sessions, "tasks": tasks}),
    )
}

async fn tasks(ctx: &Context, all: bool) -> Result {
    let Some((_, sessions)) = call("sessions.list", json!({"include_archived": true})).await?
    else {
        return ctx.present(
            lines("d1v daemon is not running"),
            &json!({"running": false}),
        );
    };
    let (_, tasks) = call("tasks.list", json!({"include_finished": all}))
        .await?
        .unwrap_or_default();
    let tasks = tasks["tasks"].as_array().cloned().unwrap_or_default();
    let title_of = |session_id: &str| {
        sessions["sessions"]
            .as_array()
            .and_then(|list| list.iter().find(|session| session["id"] == session_id))
            .and_then(|session| session["title"].as_str())
            .unwrap_or(session_id)
            .to_string()
    };
    let mut text = String::new();
    for task in &tasks {
        let origin = &task["origin"];
        let agent = origin["agent_path"]
            .as_array()
            .map(|path| {
                path.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("/")
            })
            .unwrap_or_default();
        let ports = task["ports"]
            .as_array()
            .filter(|ports| !ports.is_empty())
            .map(|ports| {
                let list: Vec<String> = ports.iter().map(|port| format!(":{port}")).collect();
                format!("  {}", list.join(" "))
            })
            .unwrap_or_default();
        text.push_str(&format!(
            "{:<10} {:<10} [{}] [{}]  {}{}\n",
            task["state"].as_str().unwrap_or("?"),
            task["kind"].as_str().unwrap_or("?"),
            title_of(origin["session_id"].as_str().unwrap_or("")),
            agent,
            task["title"].as_str().unwrap_or(""),
            ports,
        ));
    }
    if text.is_empty() {
        text = "no background tasks\n".into();
    }
    ctx.present(
        lines(text.trim_end()),
        &json!({"running": true, "tasks": tasks}),
    )
}

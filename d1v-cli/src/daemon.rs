//! `d1v daemon`: the local daemon that runs coding-agent sessions for the D1V Mac app.

use std::{path::PathBuf, time::Duration};

use clap::Subcommand;
use d1v_chrome::manifest::{self, BrowserStatus, InstallOptions};
use d1v_daemon::DaemonConfig;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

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
    /// Let agents use your own Chrome through the D1V extension
    Chrome {
        #[command(subcommand)]
        command: ChromeCommand,
    },
    /// Native messaging host for the D1V Chrome extension (started by Chrome, not by hand)
    #[command(name = "chrome-bridge")]
    ChromeBridge {
        /// Origin of the calling extension, passed by Chrome
        origin: Option<String>,
        /// Further arguments Chrome may pass (ignored)
        #[arg(hide = true, trailing_var_arg = true, allow_hyphen_values = true)]
        rest: Vec<String>,
    },
}

#[derive(Subcommand)]
pub enum ChromeCommand {
    /// Register the bridge with Chrome, Edge, Brave, Arc and other Chromium browsers
    Install {
        /// Also allow this extension id (for a development build of the extension)
        #[arg(long = "extension-id", value_name = "ID")]
        extension_ids: Vec<String>,
        /// Install for every known browser, not only the ones found on this machine
        #[arg(long)]
        all_browsers: bool,
    },
    /// Remove the bridge registration from every browser
    Uninstall,
    /// Show, per browser, whether the bridge is registered
    Status,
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
        DaemonCommand::Chrome { command } => chrome(ctx, command),
        DaemonCommand::ChromeBridge { origin, .. } => chrome_bridge(origin).await,
    }
}

#[cfg(not(windows))]
fn home_dir() -> anyhow::Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("HOME is not set"))
}

#[cfg(windows)]
fn home_dir() -> anyhow::Result<PathBuf> {
    std::env::var_os("USERPROFILE")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("USERPROFILE is not set"))
}

fn chrome_launcher_dir() -> PathBuf {
    DaemonConfig::default().paths.root.join("chrome")
}

fn browser_lines(report: &[BrowserStatus]) -> String {
    let mut text = String::new();
    for entry in report {
        let state = match entry.action.as_deref() {
            Some("installed") if entry.ok => "installed".to_string(),
            Some("removed") => "removed".to_string(),
            Some("skipped") => "skipped (not found)".to_string(),
            Some("absent") => "not registered".to_string(),
            _ if entry.ok => "registered".to_string(),
            _ if entry.installed => format!(
                "broken: {}",
                entry.problem.as_deref().unwrap_or("unknown problem")
            ),
            _ if entry.detected => "not registered".to_string(),
            _ => "not found".to_string(),
        };
        text.push_str(&format!("{:<22} {}\n", entry.name, state));
    }
    text
}

fn chrome(ctx: &Context, command: ChromeCommand) -> Result {
    let home = home_dir()?;
    let launcher_dir = chrome_launcher_dir();
    match command {
        ChromeCommand::Install {
            extension_ids,
            all_browsers,
        } => {
            let d1v = std::env::current_exe()
                .and_then(|exe| exe.canonicalize())
                .map_err(|e| anyhow::anyhow!("cannot locate the d1v binary: {e}"))?;
            let options = InstallOptions {
                home,
                launcher_dir: launcher_dir.clone(),
                d1v,
                local_home: DaemonConfig::default().paths.root,
                extra_ids: extension_ids,
                all: all_browsers,
            };
            let report = manifest::install(&options).map_err(|e| anyhow::anyhow!(e))?;
            let installed = report
                .iter()
                .filter(|entry| entry.action.as_deref() == Some("installed"))
                .count();
            let mut text = browser_lines(&report);
            if installed == 0 {
                text.push_str(
                    "\nNo Chromium browser was found. Run Chrome once, or pass --all-browsers.",
                );
            } else {
                text.push_str(&format!(
                    "\nLauncher: {}\nNext: load the D1V extension (chrome://extensions, Developer mode, \
                     Load unpacked: d1v-chrome/extension) and restart the browser if it was open.",
                    manifest::launcher_path(&launcher_dir).display()
                ));
            }
            ctx.present(
                lines(text.trim_end()),
                &json!({"installed": installed, "extension_id": manifest::EXTENSION_ID,
                        "launcher": manifest::launcher_path(&launcher_dir), "browsers": report}),
            )
        }
        ChromeCommand::Uninstall => {
            let report =
                manifest::uninstall(&home, &launcher_dir).map_err(|e| anyhow::anyhow!(e))?;
            let removed = report
                .iter()
                .filter(|entry| entry.action.as_deref() == Some("removed"))
                .count();
            let mut text = browser_lines(&report);
            text.push_str(&format!("\nRemoved {removed} registration(s)."));
            ctx.present(
                lines(text.trim_end()),
                &json!({"removed": removed, "browsers": report}),
            )
        }
        ChromeCommand::Status => {
            let report = manifest::status(&home);
            let launcher = manifest::launcher_path(&launcher_dir);
            let mut text = browser_lines(&report);
            text.push_str(&format!(
                "\nExtension id: {}\nLauncher: {}{}",
                manifest::EXTENSION_ID,
                launcher.display(),
                if launcher.is_file() { "" } else { " (missing)" }
            ));
            ctx.present(
                lines(text.trim_end()),
                &json!({"extension_id": manifest::EXTENSION_ID, "launcher": launcher,
                        "launcher_exists": launcher.is_file(), "browsers": report}),
            )
        }
    }
}

/// Chrome reads stdout as native messaging frames, so nothing else may go there:
/// logs go to `<local home>/logs/chrome-bridge.log`, and the process exits directly
/// instead of returning an error the CLI would print.
async fn chrome_bridge(origin: Option<String>) -> Result {
    use tracing::instrument::WithSubscriber;

    let paths = DaemonConfig::default().paths;
    let dispatch = bridge_log(&paths.logs());
    let extra_ids = manifest::extra_ids_from_env();
    let origin = origin.unwrap_or_default();
    let code = async {
        if !manifest::origin_allowed(&origin, &extra_ids) {
            tracing::error!(%origin, "refused: not the D1V extension");
            return 2;
        }
        tracing::info!(%origin, version = env!("CARGO_PKG_VERSION"), "chrome bridge starting");
        let mut config = d1v_chrome::BridgeConfig::new(paths.endpoint());
        if let Ok(home) = home_dir() {
            config.browsers = manifest::browser_states(&home);
        }
        match d1v_chrome::run_stdio(config).await {
            Ok(()) => 0,
            Err(error) => {
                tracing::error!(%error, "chrome bridge failed");
                1
            }
        }
    }
    .with_subscriber(dispatch)
    .await;
    std::process::exit(code);
}

/// A file-only subscriber for the bridge; rotated once past 5 MiB.
fn bridge_log(dir: &std::path::Path) -> tracing::Dispatch {
    use tracing_subscriber::{EnvFilter, fmt};

    let path = dir.join("chrome-bridge.log");
    let file = std::fs::create_dir_all(dir).ok().and_then(|()| {
        if std::fs::metadata(&path).is_ok_and(|meta| meta.len() > 5 * 1024 * 1024) {
            let _ = std::fs::rename(&path, dir.join("chrome-bridge.log.1"));
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .ok()
    });
    let filter =
        EnvFilter::try_from_env("D1V_CHROME_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    match file {
        Some(file) => fmt()
            .with_writer(std::sync::Mutex::new(file))
            .with_ansi(false)
            .with_env_filter(filter)
            .finish()
            .into(),
        None => tracing::Dispatch::none(),
    }
}

/// One request over a fresh connection, after the `hello` exchange.
pub(crate) async fn call(method: &str, params: Value) -> anyhow::Result<Option<(Value, Value)>> {
    let socket = DaemonConfig::default().paths.endpoint();
    let Ok(stream) = d1v_daemon::ipc::connect(&socket).await else {
        return Ok(None);
    };
    let (read, mut write) = stream.split();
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
    // The Unix socket, or the named pipe on Windows (the JSON key stays `socket`).
    let socket = DaemonConfig::default().paths.endpoint();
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

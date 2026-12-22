//! `d1v agent mcp`: the MCP servers of the local daemon. See `docs/mcp.md`.

use std::path::PathBuf;

use clap::{Args, Subcommand};
use serde_json::{Value, json};

use crate::{
    Context, daemon,
    error::Result,
    text::{Line, Text},
    ui::Confirm,
};

#[derive(Subcommand, Debug)]
pub enum McpCommand {
    /// List your servers and those of the current project, with their state and tools
    List(ProjectArgs),
    /// Add a server of your own, for every project
    Add(AddArgs),
    /// Remove one of your own servers
    Remove { name: String },
    /// Switch a server on again
    Enable(SwitchArgs),
    /// Switch a server off without removing it
    Disable(SwitchArgs),
    /// Allow a server that the project's .mcp.json defines
    Approve(ApproveArgs),
    /// Take back the approval of a project server
    Revoke(NamedArgs),
}

#[derive(Args, Debug)]
pub struct ProjectArgs {
    /// Folder of the project [default: the current folder]
    #[arg(long, value_name = "DIR")]
    pub cwd: Option<PathBuf>,
}

#[derive(Args, Debug)]
pub struct NamedArgs {
    pub name: String,
    #[command(flatten)]
    pub project: ProjectArgs,
}

#[derive(Args, Debug)]
pub struct SwitchArgs {
    pub name: String,
    /// The project's server of that name instead of your own
    #[arg(long)]
    pub project: bool,
    /// Folder of the project, with --project [default: the current folder]
    #[arg(long, value_name = "DIR", requires = "project")]
    pub cwd: Option<PathBuf>,
}

#[derive(Args, Debug)]
pub struct ApproveArgs {
    #[command(flatten)]
    pub server: NamedArgs,
    /// Do not ask after showing the definition
    #[arg(long, short)]
    pub yes: bool,
}

#[derive(Args, Debug)]
pub struct AddArgs {
    pub name: String,
    /// Address of a Streamable HTTP server
    #[arg(long, conflicts_with_all = ["command", "env"], required_unless_present = "command")]
    pub url: Option<String>,
    /// HTTP header, e.g. 'Authorization: Bearer ${MY_TOKEN}' (repeatable)
    #[arg(long, value_name = "NAME: VALUE")]
    pub header: Vec<String>,
    /// Environment variable of the command, e.g. 'TOKEN=${MY_TOKEN}' (repeatable)
    #[arg(long, value_name = "NAME=VALUE")]
    pub env: Vec<String>,
    /// Longest tool call in milliseconds
    #[arg(long, value_name = "MS")]
    pub timeout: Option<u64>,
    /// Replace a server of the same name
    #[arg(long)]
    pub replace: bool,
    /// Command and arguments, after `--`
    #[arg(last = true)]
    pub command: Vec<String>,
}

fn pairs(items: &[String], separator: char, what: &str) -> anyhow::Result<Value> {
    let mut map = serde_json::Map::new();
    for item in items {
        // The item is not repeated in the error: it may hold a key.
        let (name, value) = item
            .split_once(separator)
            .filter(|(name, _)| !name.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("{what} must look like NAME{separator}VALUE"))?;
        let value = if separator == ':' {
            value.trim()
        } else {
            value
        };
        map.insert(name.trim().to_string(), json!(value));
    }
    Ok(Value::Object(map))
}

impl AddArgs {
    fn definition(&self) -> anyhow::Result<Value> {
        let mut definition = match (&self.url, self.command.split_first()) {
            (Some(url), _) => {
                let mut definition = json!({"type": "http", "url": url});
                if !self.header.is_empty() {
                    definition["headers"] = pairs(&self.header, ':', "--header")?;
                }
                definition
            }
            (None, Some(_)) if !self.header.is_empty() => {
                anyhow::bail!("--header is for --url; a command takes --env")
            }
            (None, Some((program, args))) => {
                let mut definition = json!({"command": program, "args": args});
                if !self.env.is_empty() {
                    definition["env"] = pairs(&self.env, '=', "--env")?;
                }
                definition
            }
            (None, None) => anyhow::bail!("give --url, or a command after `--`"),
        };
        if let Some(timeout) = self.timeout {
            definition["timeout"] = json!(timeout);
        }
        Ok(definition)
    }
}

fn folder(cwd: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    let dir = match cwd {
        Some(dir) => dir,
        None => std::env::current_dir()?,
    };
    let dir = dir
        .canonicalize()
        .map_err(|error| anyhow::anyhow!("{}: {error}", dir.display()))?;
    Ok(dir)
}

async fn request(method: &str, params: Value) -> anyhow::Result<Value> {
    match daemon::call(method, params).await? {
        Some((_, result)) => Ok(result),
        None => {
            anyhow::bail!("the d1v daemon is not running; open the D1V app or run `d1v daemon run`")
        }
    }
}

/// A command an agent runs is not the user's word. The daemon's tasks carry this
/// variable; it keeps an honest agent from approving servers for itself.
fn only_the_user() -> anyhow::Result<()> {
    if std::env::var_os("D1V_TASK_ID").is_some() {
        anyhow::bail!("an agent cannot do this; run it yourself in a terminal");
    }
    Ok(())
}

pub async fn run(ctx: &Context, command: McpCommand) -> Result {
    match command {
        McpCommand::List(args) => {
            let result = request("mcp.list", json!({"cwd": folder(args.cwd)?})).await?;
            ctx.present(lines(&list_text(&result)), &result)
        }
        McpCommand::Add(args) => {
            only_the_user()?;
            let params = json!({"name": args.name, "definition": args.definition()?,
                "replace": args.replace});
            request("mcp.add", params).await?;
            done(ctx, "added", &args.name).await
        }
        McpCommand::Remove { name } => {
            only_the_user()?;
            request("mcp.remove", json!({"name": name})).await?;
            done(ctx, "removed", &name).await
        }
        McpCommand::Enable(args) => switch(ctx, args, true).await,
        McpCommand::Disable(args) => switch(ctx, args, false).await,
        McpCommand::Approve(args) => approve(ctx, args).await,
        McpCommand::Revoke(args) => {
            only_the_user()?;
            let params = json!({"name": args.name, "cwd": folder(args.project.cwd)?});
            request("mcp.revoke", params).await?;
            done(ctx, "revoked", &args.name).await
        }
    }
}

async fn switch(ctx: &Context, args: SwitchArgs, enabled: bool) -> Result {
    only_the_user()?;
    let mut params = json!({"name": args.name, "enabled": enabled});
    if args.project {
        params["cwd"] = json!(folder(args.cwd)?);
    }
    request("mcp.set_enabled", params).await?;
    done(
        ctx,
        if enabled { "enabled" } else { "disabled" },
        &args.name,
    )
    .await
}

async fn approve(ctx: &Context, args: ApproveArgs) -> Result {
    only_the_user()?;
    let name = args.server.name;
    let cwd = folder(args.server.project.cwd)?;
    let listed = request("mcp.list", json!({"cwd": cwd})).await?;
    let server = listed["servers"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|server| server["name"] == name && server["scope"] == "project")
        .ok_or_else(|| anyhow::anyhow!("this project's .mcp.json defines no server {name}"))?;
    if !args.yes {
        eprintln!(
            "{}\n{}\n\nIt may run on this computer outside the sandbox, until its definition changes.",
            server["source"].as_str().unwrap_or_default(),
            serde_json::to_string_pretty(&server["definition"]).unwrap_or_default()
        );
        if !Confirm::new(format!("Allow the MCP server {name}?")).prompt()? {
            return Err(anyhow::anyhow!("not approved").into());
        }
    }
    let params = json!({"name": name, "cwd": cwd, "fingerprint": server["fingerprint"]});
    request("mcp.approve", params).await?;
    done(ctx, "approved", &name).await
}

async fn done(ctx: &Context, action: &str, name: &str) -> Result {
    ctx.present(
        lines(&format!("{action} {name}")),
        &json!({"action": action, "name": name}),
    )
}

fn lines(text: &str) -> Text {
    text.lines().fold(Text::new(), |out, line| {
        out.line(Line::raw(line.to_string()))
    })
}

/// Names and descriptions are the server's: nothing of them may steer the terminal.
fn plain(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

fn list_text(result: &Value) -> String {
    let mut out = String::new();
    let servers = result["servers"].as_array().cloned().unwrap_or_default();
    if servers.is_empty() {
        out.push_str("no MCP servers\n");
    }
    for server in &servers {
        let text = |field: &str| plain(server[field].as_str().unwrap_or_default());
        let definition = &server["definition"];
        let target = match definition["url"].as_str() {
            Some(url) => url.to_string(),
            None => std::iter::once(&definition["command"])
                .chain(definition["args"].as_array().into_iter().flatten())
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" "),
        };
        out.push_str(&format!(
            "{}  {}  {}  {}\n",
            text("name"),
            text("scope"),
            text("state").replace('_', " "),
            plain(&target)
        ));
        if server["error"].is_string() {
            out.push_str(&format!("    {}\n", text("error")));
        }
        if server["state"] == "pending_approval" {
            out.push_str(&format!(
                "    allow it: d1v agent mcp approve {}\n",
                text("name")
            ));
        }
        for tool in server["tools"].as_array().into_iter().flatten() {
            let first = tool["description"].as_str().unwrap_or_default();
            let first: String = first
                .lines()
                .next()
                .unwrap_or_default()
                .chars()
                .take(80)
                .collect();
            let name = plain(tool["name"].as_str().unwrap_or_default());
            out.push_str(format!("    {name}  {}", plain(&first)).trim_end());
            out.push('\n');
        }
    }
    for error in result["errors"].as_array().into_iter().flatten() {
        out.push_str(&format!(
            "not read: {}\n",
            plain(error.as_str().unwrap_or_default())
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        command: McpCommand,
    }

    fn add(args: &[&str]) -> std::result::Result<Value, String> {
        let words = ["x", "add"].iter().chain(args);
        match Cli::try_parse_from(words)
            .map_err(|error| error.to_string())?
            .command
        {
            McpCommand::Add(args) => args.definition().map_err(|error| error.to_string()),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn add_builds_the_definition() {
        assert_eq!(
            add(&[
                "gh",
                "--env",
                "TOKEN=${GH}=x",
                "--timeout",
                "5",
                "--",
                "npx",
                "-y",
                "srv"
            ]),
            Ok(json!({"command": "npx", "args": ["-y", "srv"],
                "env": {"TOKEN": "${GH}=x"}, "timeout": 5}))
        );
        assert_eq!(
            add(&[
                "web",
                "--url",
                "https://x.test",
                "--header",
                "Authorization: Bearer ${T}"
            ]),
            Ok(json!({"type": "http", "url": "https://x.test",
                "headers": {"Authorization": "Bearer ${T}"}}))
        );
        assert!(add(&["x"]).is_err());
        assert!(add(&["x", "--url", "https://x.test", "--", "cmd"]).is_err());
        assert!(add(&["x", "--header", "A: b", "--", "cmd"]).is_err());
        let error = add(&["x", "--env", "sk-secret", "--", "cmd"]).unwrap_err();
        assert!(!error.contains("sk-secret"));
    }

    #[test]
    fn the_list_shows_state_tools_and_what_to_do() {
        let text = list_text(&json!({
            "servers": [
                {"name": "gh", "scope": "user", "state": "running",
                 "definition": {"command": "npx", "args": ["srv"]},
                 "tools": [{"name": "issue", "description": "Makes\u{1b}[2J one\nmore"}]},
                {"name": "db", "scope": "project", "state": "pending_approval",
                 "definition": {"url": "https://x.test"}}
            ],
            "errors": ["/a/mcp.json: not valid JSON"]
        }));
        assert_eq!(
            text,
            "gh  user  running  npx srv\n    issue  Makes[2J one\n\
             db  project  pending approval  https://x.test\n    allow it: d1v agent mcp approve db\n\
             not read: /a/mcp.json: not valid JSON\n"
        );
        assert_eq!(list_text(&json!({"servers": []})), "no MCP servers\n");
    }
}

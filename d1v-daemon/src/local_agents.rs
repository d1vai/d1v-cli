//! One non-interactive CLI invocation per step. D1V owns history and tool approvals.
use crate::tool_text;
use d1v_core::{
    CancellationToken, ChatMessage, ChatRequest, ChatResponse, CoreError, FinishReason, ImagePart,
    LlmClient, LlmError, ResolvedModel,
};
use d1v_proto::{ModelProtocol, ProviderKind, ProviderModels, StreamChannel};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{io::AsyncWriteExt, process::Command, sync::mpsc::UnboundedSender};

pub const AGENTS: [(&str, &str); 9] = [
    ("codex", "Codex · ChatGPT"),
    ("claude", "Claude Code"),
    ("copilot", "GitHub Copilot"),
    ("opencode", "OpenCode"),
    ("codebuddy", "CodeBuddy · WorkBuddy"),
    ("antigravity", "Google Antigravity"),
    ("dsh", "DeepSeek Harness"),
    ("mcode", "MiniMax Code"),
    ("zcode", "ZCode"),
];

#[cfg(target_os = "macos")]
const WORKBUDDY_CLI: &str =
    "/Applications/WorkBuddy.app/Contents/Resources/app.asar.unpacked/cli/bin";

pub fn binary(id: &str) -> Option<PathBuf> {
    if !AGENTS.iter().any(|a| a.0 == id) {
        return None;
    }
    let name = if id == "antigravity" { "agy" } else { id };
    let home = d1v_core::home_dir()?;
    // First: a `zcode` on PATH may only open the app.
    #[cfg(target_os = "macos")]
    if id == "zcode"
        && let Some(app) = crate::zcode::app(&home)
    {
        return Some(app);
    }
    // The Antigravity app keeps its own copy of the CLI in `.gemini/bin`.
    let mut dirs = vec![
        home.join(".local/bin"),
        home.join(".opencode/bin"),
        home.join(".gemini/bin"),
        home.join(".minimax-code/bin"),
    ];
    if cfg!(windows) {
        dirs.push(home.join("AppData/Roaming/npm"));
        dirs.push(home.join("AppData/Local/Microsoft/WinGet/Links"));
    } else {
        dirs.extend(["/opt/homebrew/bin".into(), "/usr/local/bin".into()]);
        dirs.extend(node_dirs(&home));
    }
    dirs.extend(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .filter(|p| p.is_absolute()),
    );
    #[cfg(target_os = "macos")]
    if id == "codex" {
        dirs.extend(codex_app_dirs(&home));
    }
    // The desktop app brings its command along and does not put it on PATH.
    #[cfg(target_os = "macos")]
    if id == "dsh" {
        dirs.extend(
            [PathBuf::from("/Applications"), home.join("Applications")]
                .map(|root| root.join("DeepSeek Harness.app/Contents/Resources/runtime/cli/bin")),
        );
    }
    // npm on Windows installs .cmd shims. Arguments are fixed switches or
    // validated identifiers. Conversation content is always sent over stdin.
    for dir in dirs {
        let exe = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        if exe.is_file() && (id != "codex" || !broken_codex(&exe)) {
            return Some(exe);
        }
        #[cfg(windows)]
        {
            let shim = dir.join(format!("{name}.cmd"));
            if shim.is_file() {
                return Some(shim);
            }
        }
    }
    #[cfg(target_os = "macos")]
    if id == "codebuddy" {
        let directory = Path::new(WORKBUDDY_CLI);
        if directory.join("../dist/codebuddy-lite-wb.mjs").is_file() {
            return ["codebuddy-lowmem", "codebuddy"]
                .into_iter()
                .map(|name| directory.join(name))
                .find(|path| path.is_file());
        }
    }
    None
}

/// npm's `codex` is a script that starts a program from another package. When that program is
/// gone (an interrupted update, a removed quarantined file) the script stays and only fails, and
/// would hide a working Codex further down the list. Looking for the program is cheap; only when
/// it is not where npm versions so far put it does running the script decide.
fn broken_codex(exe: &Path) -> bool {
    let Ok(script) = exe.canonicalize() else {
        return true;
    };
    if !script.ends_with("@openai/codex/bin/codex.js") {
        return false;
    }
    let package = script.ancestors().nth(2).unwrap_or(&script);
    let entries = |dir: PathBuf| {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
    };
    let siblings = package.parent().map(Path::to_owned).unwrap_or_default();
    let program = format!("codex{}", std::env::consts::EXE_SUFFIX);
    let found = std::iter::once(package.to_owned())
        .chain(entries(package.join("node_modules/@openai")))
        .chain(entries(siblings))
        .flat_map(|root| entries(root.join("vendor")))
        .any(|target| {
            ["bin", "codex"]
                .iter()
                .any(|dir| target.join(dir).join(&program).is_file())
        });
    !found && !runs(exe)
}

/// True when `exe --version` succeeds within a few seconds.
fn runs(exe: &Path) -> bool {
    let mut probe = command(exe);
    let probe = probe.as_std_mut().arg("--version");
    let Ok(mut child) = probe
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    for _ in 0..150 {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    false
}

/// The Codex CLI inside the ChatGPT app, which took over from the Codex app: people who only
/// installed the app have it too, with the app's sign-in. After every CLI of the user's own.
#[cfg(target_os = "macos")]
fn codex_app_dirs(home: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![];
    for root in [PathBuf::from("/Applications"), home.join("Applications")] {
        for app in ["ChatGPT.app", "Codex.app"] {
            let resources = root.join(app).join("Contents/Resources");
            dirs.extend([resources.join("codex-cli/bin"), resources]);
        }
    }
    dirs
}

/// The folder of an agent's command, for a terminal whose PATH may not have it. WorkBuddy's
/// private copy of CodeBuddy only works the way [`command`] starts it.
pub fn command_dir(id: &str) -> Option<PathBuf> {
    let dir = binary(id)?.parent()?.to_owned();
    #[cfg(target_os = "macos")]
    if dir == Path::new(WORKBUDDY_CLI) || dir.ends_with("ZCode.app/Contents/MacOS") {
        return None;
    }
    Some(dir)
}

/// Where Node version managers and other package managers put commands. A daemon started from
/// Finder does not get them on PATH, so an installed agent would look missing.
fn node_dirs(home: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = [
        ".volta/bin",
        ".bun/bin",
        ".npm-global/bin",
        ".claude/local",
        ".asdf/shims",
        ".local/share/mise/shims",
        "Library/pnpm",
        ".local/share/pnpm",
    ]
    .map(|dir| home.join(dir))
    .into();
    for (root, bin) in [
        (".nvm/versions/node", "bin"),
        (
            "Library/Application Support/fnm/node-versions",
            "installation/bin",
        ),
        (".local/share/fnm/node-versions", "installation/bin"),
    ] {
        let versions = std::fs::read_dir(home.join(root)).into_iter().flatten();
        dirs.extend(versions.flatten().map(|v| v.path().join(bin)));
    }
    dirs
}

// Finder-launched apps normally lack Homebrew's node on PATH. npm launchers
// use /usr/bin/env node even when we spawn the launcher by absolute path.
pub fn command(bin: &Path) -> Command {
    let mut cmd = Command::new(bin);
    #[cfg(target_os = "macos")]
    if bin.parent() == Some(Path::new(WORKBUDDY_CLI)) {
        cmd.env("CODEBUDDY_FORCE_LITE_WB_BUNDLE", "1");
    }
    let inherited = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs = std::env::split_paths(&inherited)
        .filter(|p| p.is_absolute())
        .collect::<Vec<_>>();
    if let Some(dir) = bin.parent() {
        dirs.push(dir.to_owned());
    }
    #[cfg(target_os = "macos")]
    dirs.extend([
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
    ]);
    if let Ok(path) = std::env::join_paths(dirs) {
        cmd.env("PATH", path);
    }
    cmd
}

pub fn read(path: impl AsRef<Path>) -> Value {
    std::fs::read(path)
        .ok()
        .and_then(|v| serde_json::from_slice(&v).ok())
        .unwrap_or_default()
}

fn valid(id: &str) -> bool {
    !id.is_empty()
        && id.len() < 200
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-/:#".contains(&b))
}

async fn capture(bin: &Path, args: &[&str]) -> Option<String> {
    let timeout = match args {
        ["--help"] => 10,
        ["models"] if bin.file_stem().is_some_and(|name| name == "agy") => 10,
        _ => 4,
    };
    let out = tokio::time::timeout(
        Duration::from_secs(timeout),
        command(bin)
            .args(args)
            .current_dir(std::env::temp_dir())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn open_models(raw: &str) -> Vec<String> {
    raw.lines()
        .filter(|s| {
            valid(s)
                && s.split_once('/')
                    .is_some_and(|(p, m)| !p.is_empty() && !m.is_empty())
        })
        .map(String::from)
        .collect()
}

/// `agy models` prints an id, a tab and a name per line.
fn antigravity_models(raw: &str) -> Vec<(String, String)> {
    raw.lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(id, name)| (id.trim().to_owned(), name.trim().to_owned()))
        .filter(|(id, name)| valid(id) && !name.is_empty())
        .collect()
}

fn codebuddy_models(raw: &str) -> Vec<String> {
    raw.lines()
        .find(|line| line.trim_start().starts_with("--model <model>"))
        .and_then(|line| line.split_once("Currently supported: ("))
        .and_then(|(_, models)| models.split_once(')'))
        .map(|(models, _)| {
            models
                .split(',')
                .map(str::trim)
                .filter(|model| valid(model))
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

pub fn config(id: &str) -> PathBuf {
    let name = active(id);
    if name != "default" {
        return accounts_dir(id).join(name);
    }
    let (var, dir) = if id == "codex" {
        ("CODEX_HOME", ".codex")
    } else {
        ("CLAUDE_CONFIG_DIR", ".claude")
    };
    std::env::var_os(var)
        .map(PathBuf::from)
        .unwrap_or_else(|| d1v_core::home_dir().unwrap_or_default().join(dir))
}

pub async fn catalog() -> Vec<ProviderModels> {
    let (mut providers, claude, copilot, opencode, codebuddy, antigravity, dsh, mcode, zcode) = tokio::join!(
        catalog_for(Some("codex")),
        catalog_for(Some("claude")),
        catalog_for(Some("copilot")),
        catalog_for(Some("opencode")),
        catalog_for(Some("codebuddy")),
        catalog_for(Some("antigravity")),
        catalog_for(Some("dsh")),
        catalog_for(Some("mcode")),
        catalog_for(Some("zcode"))
    );
    providers.extend(claude);
    providers.extend(copilot);
    providers.extend(opencode);
    providers.extend(codebuddy);
    providers.extend(antigravity);
    providers.extend(dsh);
    providers.extend(mcode);
    providers.extend(zcode);
    providers
}

async fn catalog_for(only: Option<&str>) -> Vec<ProviderModels> {
    let mut providers = vec![];
    for (id, name) in AGENTS {
        if only.is_some_and(|wanted| wanted != id) {
            continue;
        }
        let Some(bin) = binary(id) else { continue };
        let mut names = std::collections::HashMap::new();
        let ids = match id {
            "codex" => read(config(id).join("models_cache.json"))["models"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|v| v["visibility"] != "hide")
                .filter_map(|v| v["slug"].as_str().filter(|s| valid(s)).map(String::from))
                .collect(),
            "codebuddy" => codebuddy_models(&capture(&bin, &["--help"]).await.unwrap_or_default()),
            "claude" => vec!["sonnet".into(), "opus".into(), "haiku".into()],
            "antigravity" => {
                let raw = capture(&bin, &["models"]).await.unwrap_or_default();
                let models = antigravity_models(&raw);
                names.extend(models.iter().cloned());
                models.into_iter().map(|(id, _)| id).collect()
            }
            "dsh" | "mcode" | "zcode" => match crate::acp_agents::offer(id).await {
                crate::acp_agents::Offer::Models(mut models) => {
                    models.retain(|(id, _)| valid(id));
                    names.extend(models.iter().cloned());
                    models.into_iter().map(|(id, _)| id).collect()
                }
                _ => vec![],
            },
            "copilot" => crate::acp::copilot_models(&bin)
                .await
                .into_iter()
                .filter(|m| valid(m))
                .collect(),
            _ => {
                let raw = match capture(&bin, &["models"]).await {
                    Some(s) => s,
                    None => capture(&bin, &["models", "--verbose"])
                        .await
                        .unwrap_or_default(),
                };
                open_models(&raw)
            }
        };
        let mut models: Vec<_> = ids
            .iter()
            .map(|m| {
                let mut entry = super::models::entry(m, names.get(m).cloned());
                entry.supports_effort = false;
                entry
            })
            .collect();
        // The default of DeepSeek Harness is a route that may have no key, and ZCode may have none.
        if !matches!(id, "opencode" | "dsh" | "zcode") {
            models.insert(
                0,
                super::models::entry("default", Some(format!("{name} · Default"))),
            );
        }
        if !models.is_empty() {
            providers.push(ProviderModels {
                id: Some(format!("agent:{id}")),
                name: name.into(),
                kind: ProviderKind::Agent,
                available: true,
                reason: None,
                protocol: ModelProtocol::Chat,
                models,
                account_default: false,
                base_url: None,
                requested_protocol: None,
                pinned_models: vec![],
                is_default: false,
            });
        }
    }
    providers
}

struct Cli {
    id: String,
    bin: PathBuf,
}

pub fn resolve(id: &str, s: &d1v_proto::SessionInfo) -> d1v_core::Result<ResolvedModel> {
    // Some only run whole turns of their own (see `acp_agents`), never as a bare model.
    if let Some(agent) = crate::acp_agents::Kind::of(id) {
        return Err(CoreError::Unavailable(format!(
            "{} cannot be used as a bare model",
            agent.name()
        )));
    }
    let bin = binary(id).ok_or_else(|| CoreError::NotFound(format!("Local agent {id}")))?;
    if !valid(&s.model) || id == "opencode" && open_models(&s.model).is_empty() {
        return Err(CoreError::Invalid("Select an agent model".into()));
    }
    Ok(ResolvedModel {
        client: Arc::new(Cli { id: id.into(), bin }),
        model: s.model.clone(),
        context_window: 128000,
        max_output_tokens: 8192,
        profile: format!("agent:{id}"),
    })
}

pub(crate) fn error() -> LlmError {
    LlmError::Unreachable("Local agent failed. Check its login and selected model.".into())
}

/// [`error`] with what the agent itself said about it.
pub(crate) fn failed(reason: &str) -> LlmError {
    let reason: String = reason.trim().chars().take(400).collect();
    if reason.is_empty() {
        return error();
    }
    LlmError::Unreachable(format!("Local agent failed: {reason}"))
}

/// What one step sends to an agent.
pub(crate) struct Input {
    pub text: String,
    /// In the order the text names them.
    pub pictures: Vec<ImagePart>,
}

/// Replaces the agent's own instructions where it lets us.
const ROLE: &str = "You are the model behind D1V, a coding agent. D1V sends you its conversation and carries out the tool requests you write in your reply. You have no other tools.";

fn prompt(r: &ChatRequest) -> Input {
    let mut lines = vec![];
    let mut pictures = vec![];
    let mut names = std::collections::HashMap::new();
    let mut attach = |line: &mut Value, images: &[ImagePart]| {
        if images.is_empty() {
            return;
        }
        let shown: Vec<_> = images
            .iter()
            .map(|image| {
                pictures.push(image.clone());
                format!("attachment {}", pictures.len())
            })
            .collect();
        line["attached"] = json!(shown);
    };
    for m in &r.messages {
        lines.push(match m {
            ChatMessage::System { text } => json!({"system": text}),
            ChatMessage::User { text, images } => {
                let mut line = json!({"user": text});
                attach(&mut line, images);
                line
            }
            // Earlier requests look exactly like the ones asked for: a model writes the next
            // one the way it sees the last.
            ChatMessage::Assistant {
                text, tool_calls, ..
            } => {
                let mut said = text.trim_end().to_string();
                for call in tool_calls {
                    names.insert(call.id.as_str(), call.name.as_str());
                    if !said.is_empty() {
                        said.push('\n');
                    }
                    let arguments = serde_json::from_str(&call.arguments).unwrap_or(json!({}));
                    said.push_str(&tool_text::written(&call.name, &arguments));
                }
                // As it was written: inside JSON its quotes would be escaped, and a model
                // copies that too.
                Value::String(said)
            }
            ChatMessage::Tool {
                call_id,
                content,
                image,
            } => {
                let mut line = json!({"result": content});
                if let Some(name) = names.get(call_id.as_str()) {
                    line["of"] = json!(name);
                }
                attach(&mut line, image.as_slice());
                line
            }
        });
    }
    let tools: Vec<_> = r
        .tools
        .iter()
        .map(|tool| {
            json!({"d1v_tool": tool.name, "description": tool.description, "arguments": tool.parameters})
        })
        .collect();
    let mut text = format!(
        "Continue this D1V conversation with the next assistant message.\n\nConversation, oldest first:\n{}\n",
        lines
            .iter()
            .map(|line| match line {
                Value::String(said) => format!("assistant:\n{said}\n"),
                line => line.to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n")
    );
    if !tools.is_empty() {
        let example = r
            .tools
            .iter()
            .find(|tool| tool.name == "read")
            .unwrap_or(&r.tools[0]);
        let arguments = if example.name == "read" {
            json!({"path": "README.md"})
        } else {
            json!({})
        };
        // Last, where it weighs most.
        text.push_str(&format!(
            "\nD1V's tools, with the JSON Schema of their arguments:\n{}\n\nReply with plain text for the user. To use a tool, end the reply with a line of exactly this form, with the keys d1v_tool and arguments, no code fence and no tags:\n{}\nThen stop: D1V runs it and sends the result in the next message. Never write a result yourself. Use only these tools, never tools of your own.\n\nWhen everything is done, or you need the user before you can go on, end the reply with this line instead:\n{}\nEvery reply ends with one of the two lines. Saying what you will do next is not enough: request it.",
            json!(tools),
            tool_text::written(&example.name, &arguments),
            tool_text::DONE
        ));
    }
    Input { text, pictures }
}

/// Asks again after a reply that ended neither with a request nor with [`tool_text::DONE`].
fn correction(input: &Input, reply: &str, unreadable: bool) -> Input {
    let what = if unreadable {
        "D1V could not run it: the tool request is cut short, in another form, or followed by more text. Write the reply again with the request as its last line, in the form given above, and nothing after it. If you did not mean to use a tool, write your answer again and end it with the done line."
    } else {
        "It ends with neither a tool request nor the done line. If work is left, reply with the request for the next step now. If the reply was complete, answer with the done line alone; do not repeat it."
    };
    Input {
        text: format!(
            "{}\n\nYour reply to this was:\n{reply}\n\n{what}",
            input.text
        ),
        pictures: input.pictures.clone(),
    }
}

/// The user's Codex tool servers by name. They would run without D1V's approvals.
fn codex_servers(config: &str) -> Vec<String> {
    let mut names: Vec<String> = config
        .lines()
        .filter_map(|line| line.trim().strip_prefix("[mcp_servers."))
        .filter_map(|rest| rest.split([']', '.']).next())
        .filter(|name| {
            !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        })
        .map(String::from)
        .collect();
    names.sort();
    names.dedup();
    names
}

/// One user message in the JSON lines Claude Code and CodeBuddy read.
fn message(input: &Input) -> String {
    let mut content = vec![json!({"type": "text", "text": input.text})];
    for picture in &input.pictures {
        content.push(json!({
            "type": if picture.is_pdf() { "document" } else { "image" },
            "source": {"type": "base64", "media_type": picture.media_type, "data": picture.data},
        }));
    }
    format!(
        "{}\n",
        json!({"type": "user", "message": {"role": "user", "content": content}})
    )
}

impl Cli {
    /// Whether this agent runs over the Agent Client Protocol.
    async fn uses_acp(&self) -> bool {
        self.id == "copilot"
            || self.id == "opencode"
                && capture(&self.bin, &["--version"])
                    .await
                    .is_some_and(|v| opencode_2(&v))
    }

    fn arguments(&self, cmd: &mut Command) {
        match self.id.as_str() {
            "codex" => {
                cmd.args([
                    "exec",
                    "--ephemeral",
                    "--skip-git-repo-check",
                    "--sandbox",
                    "read-only",
                    "--json",
                ]);
                // Its own tools: the model is to ask for D1V's.
                for feature in [
                    "shell_tool",
                    "apps",
                    "plugins",
                    "multi_agent",
                    "image_generation",
                    "browser_use",
                    "computer_use",
                ] {
                    cmd.args(["-c", &format!("features.{feature}=false")]);
                }
                let user = std::fs::read_to_string(config("codex").join("config.toml"));
                for server in codex_servers(&user.unwrap_or_default()) {
                    cmd.args(["-c", &format!("mcp_servers.{server}.enabled=false")]);
                }
            }
            "claude" => {
                cmd.args([
                    "-p",
                    "--tools",
                    "",
                    // Also leaves out the connectors of the Claude account.
                    "--strict-mcp-config",
                    "--no-session-persistence",
                    "--system-prompt",
                    ROLE,
                    "--input-format",
                    "stream-json",
                    "--output-format",
                    "stream-json",
                    "--verbose",
                ]);
            }
            "codebuddy" => {
                cmd.args([
                    "-p",
                    "--input-format",
                    "stream-json",
                    "--output-format",
                    "stream-json",
                    "--tools",
                    "",
                    "--strict-mcp-config",
                    "--setting-sources",
                    "",
                    "--no-session-persistence",
                    "--max-turns",
                    "1",
                    "--system-prompt",
                    ROLE,
                ])
                .env_remove("CODEBUDDY_IS_SANDBOX");
            }
            _ => {
                cmd.args(["run", "--format", "json"]);
            }
        }
    }

    /// One reply of the agent, in an empty folder of its own.
    async fn reply(&self, model: &str, input: &Input, use_acp: bool) -> Result<String, LlmError> {
        // Keep CLI project-specific hooks and configuration out of the tool loop.
        let isolated = tempfile::tempdir().map_err(|_| error())?;
        if self.id == "opencode" {
            // OpenCode 2 works in a background service, which sees this file but not our
            // environment. Without it the agent runs its own tools, past D1V's approvals.
            std::fs::write(
                isolated.path().join("opencode.json"),
                r#"{"permission":{"*":"deny"},"tools":{"*":false}}"#,
            )
            .map_err(|_| error())?;
        }
        if use_acp {
            let copilot = self.id == "copilot";
            return crate::acp::run(&self.bin, isolated.path(), copilot, model, input).await;
        }
        let mut cmd = command(&self.bin);
        if matches!(self.id.as_str(), "claude" | "codex") && active(&self.id) != "default" {
            let dir = config(&self.id);
            if !dir.is_dir() {
                return Err(error());
            }
            if self.id == "claude" {
                cmd.env("CLAUDE_CONFIG_DIR", dir)
                    .env_remove("ANTHROPIC_API_KEY")
                    .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
                    .env_remove("ANTHROPIC_AUTH_TOKEN");
            } else {
                cmd.env("CODEX_HOME", dir)
                    .env_remove("OPENAI_API_KEY")
                    .env_remove("CODEX_API_KEY");
            }
        }
        self.arguments(&mut cmd);
        if model != "default" {
            cmd.args(["--model", model]);
        }
        let stdin = match self.id.as_str() {
            "claude" | "codebuddy" => message(input),
            "codex" => {
                for (index, picture) in input.pictures.iter().enumerate() {
                    if picture.is_pdf() {
                        continue;
                    }
                    let kind = picture.media_type.rsplit('/').next().unwrap_or("png");
                    let file = isolated.path().join(format!("{}.{kind}", index + 1));
                    std::fs::write(&file, unbase64(&picture.data)).map_err(|_| error())?;
                    cmd.arg("-i").arg(file);
                }
                cmd.arg("-");
                format!("{ROLE}\n\n{}", input.text)
            }
            _ => format!("{ROLE}\n\n{}", input.text),
        };
        let mut child = cmd
            .current_dir(isolated.path())
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if self.id == "codebuddy" {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .spawn()
            .map_err(|_| error())?;
        let mut pipe = child.stdin.take().ok_or_else(error)?;
        let (_, out) = tokio::join!(
            // An agent that gives up early closes its input; what it printed says why.
            async move {
                let _ = pipe.write_all(stdin.as_bytes()).await;
            },
            child.wait_with_output()
        );
        let out = out.map_err(|_| error())?;
        if self.id == "codebuddy"
            && [&out.stdout, &out.stderr].into_iter().any(|stream| {
                String::from_utf8_lossy(stream)
                    .contains("Authentication required. Please use /login")
            })
        {
            return Err(LlmError::Unreachable(
                "CodeBuddy requires sign-in. Open Sign In to CodeBuddy below the conversation."
                    .into(),
            ));
        }
        let text = decode(&self.id, &String::from_utf8_lossy(&out.stdout));
        if out.status.success() || text.is_err() {
            return text;
        }
        Err(error())
    }
}

/// `v2.5.1`, `opencode v2.5.1` or `2.5.1`.
fn opencode_2(version: &str) -> bool {
    version
        .split_whitespace()
        .any(|word| word.trim_start_matches('v').starts_with("2."))
}

/// The bytes of standard base64 without line breaks.
fn unbase64(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let (mut bits, mut count) = (0u32, 0);
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => continue,
        };
        bits = bits << 6 | u32::from(value);
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
        }
    }
    out
}

#[async_trait::async_trait]
impl LlmClient for Cli {
    async fn chat(
        &self,
        r: ChatRequest,
        deltas: UnboundedSender<(StreamChannel, String)>,
        cancel: CancellationToken,
    ) -> Result<ChatResponse, LlmError> {
        let use_acp = self.uses_acp().await;
        // Reject stale choices before any conversation text reaches a CLI.
        if !use_acp {
            let check = catalog_for(Some(&self.id));
            let providers = tokio::select! {_=cancel.cancelled()=>return Err(LlmError::Cancelled), list=check=>list};
            let models = providers.iter().flat_map(|provider| &provider.models);
            let listed = models.clone().any(|model| model.id == r.model);
            // A missing CodeBuddy help catalogue can be a transient CLI startup timeout.
            // The model is still a validated argument and CodeBuddy validates its own IDs.
            let codebuddy_discovery_failed =
                self.id == "codebuddy" && models.clone().all(|model| model.id == "default");
            if !listed && !codebuddy_discovery_failed {
                return Err(LlmError::Unreachable(
                    "The selected agent model is unavailable. Refresh the model list.".into(),
                ));
            }
        }
        let input = prompt(&r);
        let ask = async |input: &Input| {
            let reply = self.reply(&r.model, input, use_acp);
            tokio::time::timeout(Duration::from_secs(300), reply)
                .await
                .map_err(|_| failed("It did not answer within 5 minutes."))?
        };
        let task = async {
            let text = ask(&input).await?;
            // Without tools (a title, a summary) every reply is an answer.
            if r.tools.is_empty() {
                return Ok((text, vec![]));
            }
            let said = |text: &str| tool_text::done(text).unwrap_or(text).to_string();
            let read = |text: &str| {
                let said = said(text);
                if let Some(found) = tool_text::requests(&said, &r.tools) {
                    return Some(found);
                }
                if let Some(first) = tool_text::first_requests(&said, &r.tools) {
                    // What follows did not happen, whatever it claims.
                    return Some(first).filter(|(_, c)| tool_text::makes_up(&said, c.len()));
                }
                tool_text::done(text).map(|_| (said, vec![]))
            };
            let unreadable = |text: &str| {
                let said = said(text);
                tool_text::done(text).is_none() && tool_text::seems_to_request(&said, &r.tools)
                    || tool_text::first_requests(&said, &r.tools).is_some()
            };
            if let Some(found) = read(&text) {
                return Ok(found);
            }
            // Ending the turn here could leave the work undone.
            let was_unreadable = unreadable(&text);
            let first = tool_text::first_requests(&text, &r.tools);
            let again = match ask(&correction(&input, &text, was_unreadable)).await {
                Ok(again) => again,
                Err(_) => return Ok(first.unwrap_or((text, vec![]))),
            };
            let found = read(&again)
                .or_else(|| tool_text::first_requests(&again, &r.tools))
                .unwrap_or((again, vec![]));
            // Its first answer stands: the second reply only says whether that was all.
            if !was_unreadable {
                return Ok(match found {
                    (_, calls) if calls.is_empty() => (text, calls),
                    (said, calls) if said.is_empty() => (text, calls),
                    found => found,
                });
            }
            Ok(found)
        };
        let (text, tool_calls) = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(LlmError::Cancelled),
            found = task => found?,
        };
        if !text.is_empty() {
            let _ = deltas.send((StreamChannel::Text, text.clone()));
        }
        Ok(ChatResponse {
            text,
            reasoning: None,
            reasoning_meta: Default::default(),
            finish: if tool_calls.is_empty() {
                FinishReason::Stop
            } else {
                FinishReason::ToolCalls
            },
            tool_calls,
            usage: Default::default(),
        })
    }
}

/// The reply in what an agent printed: JSON lines, or one JSON value from older CodeBuddy.
fn decode(id: &str, raw: &str) -> Result<String, LlmError> {
    let events: Vec<Value> = match serde_json::from_str(raw) {
        Ok(Value::Array(events)) => events,
        Ok(event) => vec![event],
        Err(_) => raw
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect(),
    };
    let mut parts: Vec<&str> = vec![];
    // Codex also reports what it recovers from (a reconnect) as an error.
    let mut reason = None;
    for event in &events {
        let said = [
            &event["error"]["message"],
            &event["error"]["data"]["message"],
            &event["message"],
            &event["result"],
            &event["error"],
        ];
        let said = said.into_iter().find_map(Value::as_str).unwrap_or_default();
        if event["is_error"] == true || event["type"] == "turn.failed" || event["success"] == false
        {
            return Err(failed(said));
        }
        if event["type"] == "error" {
            reason = Some(said);
            continue;
        }
        let part = match id {
            "codex"
                if event["type"] == "item.completed"
                    && event["item"]["type"] == "agent_message" =>
            {
                &event["item"]["text"]
            }
            "claude" => &event["result"],
            "codebuddy" if event["result"].is_string() => &event["result"],
            "codebuddy" => &event["response"],
            "opencode" if event["type"] == "text" => &event["part"]["text"],
            _ => continue,
        };
        parts.extend(part.as_str());
    }
    let text = parts.join(if id == "codex" { "\n\n" } else { "" });
    if text.trim().is_empty() {
        Err(failed(reason.unwrap_or_default()))
    } else {
        Ok(text)
    }
}

// Only offer preconfigured CLI homes, never accept an RPC-supplied path.
fn accounts_dir(id: &str) -> PathBuf {
    d1v_core::Paths::default_root().join("accounts").join(id)
}
pub fn accounts(id: &str) -> Vec<String> {
    let mut names = vec!["default".to_string()];
    if matches!(id, "codex" | "claude") {
        for entry in std::fs::read_dir(accounts_dir(id))
            .into_iter()
            .flatten()
            .flatten()
        {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name != "default" && valid(&name) && entry.file_type().is_ok_and(|t| t.is_dir()) {
                names.push(name)
            }
        }
    }
    names
}
pub fn active(id: &str) -> String {
    if matches!(id, "codex" | "claude") {
        return read(accounts_dir(id).join(".active"))
            .as_str()
            .filter(|s| valid(s) && !s.contains(['/', ':']) && !matches!(*s, "." | ".."))
            .unwrap_or("default")
            .into();
    }
    "default".into()
}
pub fn switch(params: Value) -> d1v_core::Result<Value> {
    let id = params["id"].as_str().unwrap_or_default();
    let name = params["account"].as_str().unwrap_or_default();
    if !matches!(id, "codex" | "claude") || !accounts(id).iter().any(|n| n == name) {
        return Err(CoreError::Invalid("Unknown CLI account".into()));
    }
    super::models::write_private(
        &accounts_dir(id).join(".active"),
        json!(name).to_string().as_bytes(),
    )?;
    Ok(json!({}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn codebuddy_accepts_final_json_and_rejects_errors() {
        assert_eq!(decode("codebuddy", r#"{ "result": "ok" }"#).unwrap(), "ok");
        assert_eq!(
            decode("codebuddy", "{\n\"response\":\"ok\"\n}").unwrap(),
            "ok"
        );
        assert!(decode("codebuddy", r#"{"is_error":true,"result":"failed"}"#).is_err());
        assert_eq!(
            decode("codebuddy", r#"[{"type":"message","role":"user"},{"type":"result","is_error":false,"result":"ok"}]"#).unwrap(),
            "ok"
        );
        assert!(
            decode(
                "codebuddy",
                r#"[{"type":"result","is_error":true,"result":"failed"}]"#
            )
            .is_err()
        );
    }

    #[test]
    fn a_failure_says_what_the_agent_said() {
        let reason = |id: &str, raw: &str| decode(id, raw).unwrap_err().to_string();
        assert_eq!(
            reason(
                "claude",
                "{\"type\":\"system\"}\n{\"type\":\"result\",\"is_error\":true,\"result\":\"Usage limit reached.\"}"
            ),
            "Local agent failed: Usage limit reached."
        );
        assert_eq!(
            reason(
                "codex",
                r#"{"type":"turn.failed","error":{"message":"The model is not supported."}}"#
            ),
            "Local agent failed: The model is not supported."
        );
        assert!(reason("claude", "").contains("Check its login"));
        // Codex went on after this one.
        let recovered = "{\"type\":\"error\",\"message\":\"Reconnecting... 1/5\"}\n{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"ok\"}}";
        assert_eq!(decode("codex", recovered).unwrap(), "ok");
    }

    #[test]
    fn the_conversation_shows_requests_the_way_they_are_asked_for() {
        let picture = ImagePart {
            media_type: "image/png".into(),
            data: d1v_core::base64(b"\x89PNG picture"),
        };
        let request = ChatRequest {
            model: "haiku".into(),
            messages: vec![
                ChatMessage::User {
                    text: "Look".into(),
                    images: vec![picture.clone()],
                },
                ChatMessage::Assistant {
                    text: "Reading.".into(),
                    reasoning: None,
                    reasoning_meta: Default::default(),
                    tool_calls: vec![d1v_core::ToolCallRequest {
                        id: "c1".into(),
                        name: "read".into(),
                        arguments: r#"{"path":"a.txt"}"#.into(),
                    }],
                },
                ChatMessage::Tool {
                    call_id: "c1".into(),
                    content: "1: a".into(),
                    image: Some(picture.clone()),
                },
            ],
            tools: vec![d1v_proto::ToolDescriptor {
                name: "read".into(),
                description: "Reads a file".into(),
                parameters: json!({"type": "object"}),
                read_only: true,
            }],
            ..Default::default()
        };
        let input = prompt(&request);
        let said =
            "assistant:\nReading.\n{\"d1v_tool\":\"read\",\"arguments\":{\"path\":\"a.txt\"}}\n";
        assert!(input.text.contains(said), "{}", input.text);
        assert!(!input.text.contains(r#""name":"read""#), "{}", input.text);
        assert!(
            input
                .text
                .contains(r#"{"attached":["attachment 2"],"of":"read","result":"1: a"}"#),
            "{}",
            input.text
        );
        assert_eq!(input.pictures.len(), 2);
        assert_eq!(unbase64(&picture.data), b"\x89PNG picture");
        let sent: Value = serde_json::from_str(&message(&input)).unwrap();
        assert_eq!(sent["message"]["content"][2]["type"], "image");
    }

    #[test]
    fn the_users_codex_servers_are_found_by_name() {
        let config = "model = \"a\"\n[mcp_servers.node_repl]\ncommand = \"x\"\n[mcp_servers.node_repl.env]\nA = \"1\"\n [mcp_servers.my-docs]\n";
        assert_eq!(codex_servers(config), ["my-docs", "node_repl"]);
    }

    #[test]
    fn opencode_says_its_version_in_several_ways() {
        for version in ["2.0.0", "v2.5.1", "opencode v2.5.1\n"] {
            assert!(opencode_2(version), "{version}");
        }
        assert!(!opencode_2("1.2.30"));
    }

    #[test]
    fn antigravity_models_are_the_first_column() {
        assert_eq!(
            antigravity_models("Fetching available models...\ngemini-x-high\tGemini X (High)\n"),
            [("gemini-x-high".to_owned(), "Gemini X (High)".to_owned())]
        );
    }

    #[test]
    fn version_manager_folders_are_searched() {
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join(".nvm/versions/node/v22.1.0/bin");
        std::fs::create_dir_all(&bin).unwrap();
        assert!(node_dirs(home.path()).contains(&bin));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_chatgpt_app_brings_codex() {
        let home = Path::new("/Users/x");
        let dirs = codex_app_dirs(home);
        let inside = "ChatGPT.app/Contents/Resources/codex-cli/bin";
        assert_eq!(dirs[0], Path::new("/Applications").join(inside));
        assert!(dirs.contains(&home.join("Applications").join(inside)));
    }

    #[cfg(unix)]
    #[test]
    fn a_codex_without_its_program_is_passed_over() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let write = |path: &Path, text: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let node = tempfile::tempdir().unwrap();
        let modules = node.path().join("lib/node_modules/@openai");
        let script = modules.join("codex/bin/codex.js");
        write(&script, "#!/bin/sh\nexit 1\n");
        let exe = node.path().join("bin/codex");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        symlink(&script, &exe).unwrap();
        assert!(broken_codex(&exe));

        // Every place npm versions put the program.
        for place in [
            "codex/vendor/aarch64-apple-darwin/codex/codex",
            "codex/node_modules/@openai/codex-darwin-arm64/vendor/aarch64-apple-darwin/bin/codex",
            "codex-darwin-arm64/vendor/aarch64-apple-darwin/bin/codex",
        ] {
            let program = modules.join(place);
            write(&program, "");
            assert!(!broken_codex(&exe), "{place}");
            std::fs::remove_file(program).unwrap();
        }
        // Somewhere new: the script itself knows.
        write(&script, "#!/bin/sh\nexit 0\n");
        assert!(!broken_codex(&exe));

        // Not npm's script: taken as it is.
        let own = node.path().join("own/codex");
        write(&own, "#!/bin/sh\nexit 1\n");
        assert!(!broken_codex(&own));
    }

    #[test]
    fn routing() {
        assert_eq!(
            open_models("deepseek/chat\n{\n  \"key\": 42\n}\n--bad/a\nopenrouter/a/b"),
            ["deepseek/chat", "openrouter/a/b"]
        );
        assert!(binary("../claude").is_none());
        assert!(switch(json!({"id":"claude","account":"../other"})).is_err());
        assert!(decode("claude", r#"{"is_error":true,"result":"oops"}"#).is_err());
        assert_eq!(
            decode(
                "codex",
                r#"{"type":"item.completed","item":{"type":"agent_message","text":"ok"}}"#
            )
            .unwrap(),
            "ok"
        );
    }
}

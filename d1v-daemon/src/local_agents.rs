//! One non-interactive CLI invocation per step. D1V owns history and tool approvals.
use d1v_core::{
    CancellationToken, ChatMessage, ChatRequest, ChatResponse, CoreError, FinishReason, LlmClient,
    LlmError, ResolvedModel, ToolCallRequest,
};
use d1v_proto::{ModelProtocol, ProviderKind, ProviderModels, StreamChannel, ToolDescriptor};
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

fn prompt(r: &ChatRequest) -> Result<String, LlmError> {
    let mut lines = vec![];
    for m in &r.messages {
        lines.push(match m{
 ChatMessage::System{text}=>json!({"system":text}),
 ChatMessage::User{text,images} if images.is_empty()=>json!({"user":text}),
 ChatMessage::Assistant{text,tool_calls,..}=>json!({"assistant":text,"calls":tool_calls.iter().map(|c|json!([c.id,c.name,c.arguments])).collect::<Vec<_>>()}),
 ChatMessage::Tool{call_id,content,image:None}=>json!({"result":content,"id":call_id}),
 _=>return Err(LlmError::Unreachable("Local agents currently accept text only.".into()))
 });
    }
    Ok(format!(
        "Continue this D1V conversation. Do not use your own tools. To use a tool of D1V, end the reply with a JSON object of d1v_tool (name) and arguments (object), without a code fence or tags, and nothing after it. A reply without one ends your turn: do not announce a step without requesting it. When no tool is needed, return the answer directly.\nTools: {}\nConversation: {}",
        json!(r.tools),
        json!(lines)
    ))
}

#[async_trait::async_trait]
impl LlmClient for Cli {
    async fn chat(
        &self,
        r: ChatRequest,
        deltas: UnboundedSender<(StreamChannel, String)>,
        cancel: CancellationToken,
    ) -> Result<ChatResponse, LlmError> {
        // Reject stale choices before any conversation text reaches a CLI.
        let copilot = self.id == "copilot";
        let use_acp = copilot
            || (self.id == "opencode"
                && capture(&self.bin, &["--version"])
                    .await
                    .is_some_and(|v| v.trim_start_matches('v').starts_with("2.")));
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
        // Keep CLI project-specific hooks and configuration out of the tool loop.
        let isolated = tempfile::tempdir().map_err(|_| error())?;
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
            }
            "claude" => {
                cmd.args([
                    "-p",
                    "--tools",
                    "",
                    "--no-session-persistence",
                    "--output-format",
                    "json",
                ]);
            }
            "codebuddy" => {
                cmd.args([
                    "-p",
                    "--output-format",
                    "json",
                    "--tools",
                    "",
                    "--strict-mcp-config",
                    "--setting-sources",
                    "",
                    "--no-session-persistence",
                    "--max-turns",
                    "1",
                ])
                .env_remove("CODEBUDDY_IS_SANDBOX");
            }
            _ => {
                cmd.args(["run", "--format", "json"])
                    .env("OPENCODE_PERMISSION", r#"{"*":"deny"}"#);
            }
        }
        if r.model != "default" {
            cmd.args(["--model", &r.model]);
        }
        if self.id == "codex" {
            cmd.arg("-");
        }
        let input = prompt(&r)?;
        let task = async {
            let mut text = if use_acp {
                crate::acp::run(&self.bin, isolated.path(), copilot, &r.model, &input).await?
            } else {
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
                let mut stdin = child.stdin.take().ok_or_else(error)?;
                let (_, out) = tokio::try_join!(
                    async move { stdin.write_all(input.as_bytes()).await },
                    child.wait_with_output()
                )
                .map_err(|_| error())?;
                if self.id == "codebuddy"
                    && [&out.stdout, &out.stderr].into_iter().any(|stream| {
                        String::from_utf8_lossy(stream)
                            .contains("Authentication required. Please use /login")
                    })
                {
                    return Err(LlmError::Unreachable("CodeBuddy requires sign-in. Open Sign In to CodeBuddy below the conversation.".into()));
                }
                if !out.status.success() {
                    return Err(if self.id == "codebuddy" {
                        LlmError::Unreachable("CodeBuddy could not complete the request. Check the WorkBuddy sign-in or run CodeBuddy and use /login.".into())
                    } else {
                        error()
                    });
                }
                let raw = String::from_utf8(out.stdout).map_err(|_| error())?;
                decode(&self.id, &raw)?
            };
            let mut tool_calls = vec![];
            if let Some((before, calls)) = tool_requests(&text, &r.tools) {
                tool_calls = calls;
                text = before;
            }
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
        };
        tokio::select! {biased; _=cancel.cancelled()=>Err(LlmError::Cancelled), res=tokio::time::timeout(Duration::from_secs(300),task)=>res.map_err(|_|error())?}
    }
}

/// The tool requests a reply ends with, and what it says before them. Models are asked for a
/// bare JSON object, but some explain themselves first, add a code fence, or fall back to the
/// tags they were trained on. A request that is cut short, or that text follows, is not one.
fn tool_requests(text: &str, tools: &[ToolDescriptor]) -> Option<(String, Vec<ToolCallRequest>)> {
    let (before, calls) = json_requests(text).or_else(|| tagged_requests(text, tools))?;
    // An unknown name goes through as well: the reply to it tells the model what there is.
    if calls.is_empty() {
        return None;
    }
    let calls = calls
        .into_iter()
        .map(|(name, arguments)| ToolCallRequest {
            id: d1v_core::new_id("call"),
            name,
            arguments: Value::Object(arguments).to_string(),
        })
        .collect();
    Some((before.trim().to_string(), calls))
}

type Requests<'a> = (&'a str, Vec<(String, serde_json::Map<String, Value>)>);

/// One or more `{"d1v_tool": …, "arguments": {…}}`, fenced or not, on a line of their own or
/// right after the text.
fn json_requests(text: &str) -> Option<Requests<'_>> {
    let is_fence = |line: &&str| line.trim_start().starts_with("```");
    let (start, calls) = text.match_indices('{').find_map(|(start, _)| {
        let inside = text[start + 1..].trim_start();
        if !inside.starts_with("\"d1v_tool\"") && !inside.starts_with("\"arguments\"") {
            return None;
        }
        // A JSON string has no line breaks, so no line of a request looks like a fence.
        let rest: String = text[start..]
            .lines()
            .filter(|line| !is_fence(line))
            .flat_map(|line| [line, "\n"])
            .collect();
        let calls: Option<Vec<_>> = serde_json::Deserializer::from_str(&rest)
            .into_iter::<Value>()
            .map(|value| {
                let value = value.ok()?;
                let name = value["d1v_tool"].as_str()?.to_string();
                Some((name, value["arguments"].as_object()?.clone()))
            })
            .collect();
        Some((start, calls?))
    })?;
    let before = text[..start].trim_end();
    // The code block opened for the request goes with it.
    let before = if before.lines().filter(is_fence).count() % 2 == 1 {
        let line = before.rfind('\n').map_or(0, |end| end + 1);
        if is_fence(&&before[line..]) {
            &before[..line]
        } else {
            before
        }
    } else {
        before
    };
    Some((before, calls))
}

/// `<tool_call>name<arg_key>k</arg_key><arg_value>v</arg_value></tool_call>`, where every tag
/// may carry the same `:suffix` and the opening `<arg_value>` may be missing.
fn tagged_requests<'a>(text: &'a str, tools: &[ToolDescriptor]) -> Option<Requests<'a>> {
    let start = text.find("<tool_call")?;
    let (open, _) = text[start..].split_once('>')?;
    let suffix = open
        .strip_prefix("<tool_calls")
        .or_else(|| open.strip_prefix("<tool_call"))?;
    let mark = suffix.strip_prefix(':').unwrap_or(suffix);
    if !mark.chars().all(|c| c.is_ascii_alphanumeric()) || suffix.is_empty() != mark.is_empty() {
        return None;
    }
    let tag = |name: &str| format!("<{name}{suffix}>");
    let mut rest = text[start..].trim();
    if let Some(inner) = rest.strip_prefix(tag("tool_calls").as_str()) {
        rest = inner.strip_suffix(tag("/tool_calls").as_str())?.trim();
    }
    let mut calls = vec![];
    while !rest.is_empty() {
        let (call, after) = rest
            .strip_prefix(tag("tool_call").as_str())?
            .split_once(tag("/tool_call").as_str())?;
        rest = after.trim_start();
        let key = tag("arg_key");
        let mut parts = call.split(key.as_str());
        let name = parts.next()?.trim();
        let types = tools
            .iter()
            .find(|tool| tool.name == name)
            .map(|tool| &tool.parameters["properties"]);
        let mut arguments = serde_json::Map::new();
        for part in parts {
            let (key, value) = part.split_once(tag("/arg_key").as_str())?;
            let value = value.trim_end().strip_suffix(tag("/arg_value").as_str())?;
            let value = value
                .trim_start()
                .strip_prefix(tag("arg_value").as_str())
                .unwrap_or(value);
            let key = key.trim();
            // Text is written as it is, everything else as JSON.
            let is_text = types.is_some_and(|types| types[key]["type"] == "string");
            let value = (!is_text)
                .then(|| serde_json::from_str(value.trim()).ok())
                .flatten()
                .unwrap_or_else(|| json!(value));
            arguments.insert(key.to_string(), value);
        }
        calls.push((name.to_string(), arguments));
    }
    Some((&text[..start], calls))
}

fn decode(id: &str, raw: &str) -> Result<String, LlmError> {
    if id == "codebuddy" {
        let data: Value = serde_json::from_str(raw).map_err(|_| error())?;
        let payload = match data.as_array() {
            Some(events) => events
                .iter()
                .rev()
                .find(|event| matches!(event["type"].as_str(), Some("result" | "error")))
                .ok_or_else(error)?,
            None => &data,
        };
        if payload["is_error"] == true || payload["type"] == "error" || payload["success"] == false
        {
            return Err(error());
        }
        return payload["result"]
            .as_str()
            .or_else(|| payload["response"].as_str())
            .filter(|text| !text.trim().is_empty())
            .map(String::from)
            .ok_or_else(error);
    }
    let mut text = String::new();
    {
        for line in raw.lines() {
            let Ok(event) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if event["is_error"] == true
                || event["type"] == "error"
                || event["type"] == "turn.failed"
            {
                return Err(error());
            }
            let part = match id {
                "codex"
                    if event["type"] == "item.completed"
                        && event["item"]["type"] == "agent_message" =>
                {
                    &event["item"]["text"]
                }
                "claude" => &event["result"],
                "opencode" if event["type"] == "text" => &event["part"]["text"],
                _ => continue,
            };
            if let Some(s) = part.as_str() {
                text.push_str(s)
            }
        }
    }
    if text.trim().is_empty() {
        Err(error())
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
    fn tool_requests_are_found_however_the_model_writes_them() {
        let tool = |name: &str, parameters: Value| ToolDescriptor {
            name: name.into(),
            description: String::new(),
            parameters,
            read_only: false,
        };
        let tools = [
            tool(
                "shell",
                json!({"properties": {"command": {"type": "string"}, "timeout": {"type": "integer"}}}),
            ),
            tool(
                "more_tools",
                json!({"properties": {"names": {"type": "array"}}}),
            ),
        ];
        let read = |text: &str| {
            tool_requests(text, &tools).map(|(before, calls)| {
                let calls: Vec<_> = calls
                    .iter()
                    .map(|c| json!([c.name, serde_json::from_str::<Value>(&c.arguments).unwrap()]))
                    .collect();
                (before, json!(calls))
            })
        };
        let ls = json!([["shell", {"command": "ls"}]]);
        let request = r#"{"d1v_tool": "shell", "arguments": {"command": "ls"}}"#;
        assert_eq!(read(request), Some((String::new(), ls.clone())));

        // Replies hy4flash-free gave through CodeBuddy.
        assert_eq!(
            read(&format!("我先确认模拟器的情况。{request}")),
            Some(("我先确认模拟器的情况。".into(), ls.clone()))
        );
        assert_eq!(
            read(&format!("Let me check.\n\n```json\n{request}\n```")),
            Some(("Let me check.".into(), ls.clone()))
        );
        let tagged = r#"<tool_calls:6124c78e><tool_call:6124c78e>more_tools<arg_key:6124c78e>names</arg_key:6124c78e>["task_output", "task_stop"]</arg_value:6124c78e></tool_call:6124c78e></tool_calls:6124c78e>"#;
        assert_eq!(
            read(tagged),
            Some((
                String::new(),
                json!([["more_tools", {"names": ["task_output", "task_stop"]}]])
            ))
        );

        // Several at once, without a suffix, text kept as written.
        assert_eq!(
            read(&format!("```json\n{request}\n```\n```json\n{request}\n```"))
                .unwrap()
                .1,
            json!([["shell", {"command": "ls"}], ["shell", {"command": "ls"}]])
        );
        assert_eq!(
            read(
                "Now:\n<tool_call>shell<arg_key>command</arg_key><arg_value>42</arg_value><arg_key>timeout</arg_key><arg_value>7</arg_value></tool_call>"
            ),
            Some((
                "Now:".into(),
                json!([["shell", {"command": "42", "timeout": 7}]])
            ))
        );
        // An earlier code block belongs to the answer.
        assert_eq!(
            read(&format!("```js\n{{ a: 1 }}\n```\n{request}")),
            Some(("```js\n{ a: 1 }\n```".into(), ls))
        );

        // The agent answers this one with the tools there are.
        assert_eq!(
            read(r#"{"d1v_tool": "unknown", "arguments": {}}"#)
                .unwrap()
                .1,
            json!([["unknown", {}]])
        );

        for text in [
            "The answer is 42.",
            &format!("Send this:\n{request}\nand it lists the files."),
            r#"{"d1v_tool": "shell", "arguments": {"command": "rm -rf bu"#,
            "<tool_call>shell<arg_key>command</arg_key><arg_value>rm -rf bu",
            "<tool_call>shell<arg_key>command</arg_key><arg_value>rm -rf bu</tool_call>",
            "<tool_call:a1>shell<arg_key:b2>command</arg_key:b2></tool_call:b2>",
            "`<tool_call>` is a tag",
            &format!("A request looks like `{request}`."),
        ] {
            assert_eq!(read(text), None, "{text}");
        }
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

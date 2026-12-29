//! The coding agents installed on this computer: where they are, their models and accounts.
//! [`crate::acp_agents`] runs them.
use d1v_core::{CoreError, ResolvedModel};
use d1v_proto::{ModelProtocol, ProviderKind, ProviderModels};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
use tokio::process::Command;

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
        // Where the Antigravity and MiniMax Code installers put their commands.
        dirs.push(home.join("AppData/Local/agy/bin"));
        dirs.push(home.join(".minimax-code"));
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
/// gone (an interrupted update, a removed quarantined file, one for another processor) the script
/// stays and only fails, and would hide a working Codex further down the list. npm versions put
/// the program in different places, and each script only looks in its own, so running it decides.
/// The answer is kept for a while: this is asked often.
fn broken_codex(exe: &Path) -> bool {
    static CHECKED: LazyLock<Mutex<HashMap<PathBuf, (Instant, bool)>>> =
        LazyLock::new(Mutex::default);
    let Ok(script) = exe.canonicalize() else {
        return true;
    };
    if !script.ends_with("@openai/codex/bin/codex.js") {
        return false;
    }
    if let Some((at, broken)) = CHECKED.lock().unwrap().get(exe)
        && at.elapsed() < Duration::from_secs(if *broken { 5 } else { 120 })
    {
        return *broken;
    }
    let broken = fails(exe);
    CHECKED
        .lock()
        .unwrap()
        .insert(exe.to_owned(), (Instant::now(), broken));
    broken
}

/// True when `exe --version` cannot start or ends with an error. One that is only slow is not
/// broken: a missing program shows at once.
fn fails(exe: &Path) -> bool {
    let mut probe = command(exe);
    let probe = probe.as_std_mut().arg("--version");
    let Ok(mut child) = probe
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return true;
    };
    for _ in 0..150 {
        match child.try_wait() {
            Ok(Some(status)) => return !status.success(),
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
pub(crate) fn node_dirs(home: &Path) -> Vec<PathBuf> {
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
    #[cfg(any(target_os = "macos", windows))]
    cmd.envs(missing_proxy());
    cmd
}

/// The system's proxy, for agents that only read the environment. A daemon started by
/// the app has none of the shell's proxy variables, so an agent behind a proxy never reached its
/// model although D1V, which does follow System Settings, showed its plan and models.
#[cfg(any(target_os = "macos", windows))]
fn missing_proxy() -> Vec<(&'static str, String)> {
    const SET: [&str; 3] = ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"];
    let set = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    if SET
        .iter()
        .any(|name| set(name) || set(&name.to_lowercase()))
    {
        return vec![];
    }
    #[cfg(target_os = "macos")]
    let out = std::process::Command::new("/usr/sbin/scutil")
        .arg("--proxy")
        .output();
    #[cfg(windows)]
    let out = {
        use std::os::windows::process::CommandExt;
        const NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new("reg")
            .args([
                "query",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
            ])
            .creation_flags(NO_WINDOW)
            .output()
    };
    let Ok(out) = out else { return vec![] };
    let settings = String::from_utf8_lossy(&out.stdout);
    #[cfg(target_os = "macos")]
    return proxy_variables(&settings);
    #[cfg(windows)]
    return registry_variables(&settings);
}

/// The variables for what `scutil --proxy` printed; none without an HTTP or HTTPS proxy.
#[cfg(any(target_os = "macos", test))]
fn proxy_variables(settings: &str) -> Vec<(&'static str, String)> {
    let value = |key: &str| {
        settings.lines().find_map(|line| {
            let (name, value) = line.split_once(" : ")?;
            (name.trim() == key).then(|| value.trim())
        })
    };
    let server = |kind: &str| {
        let on = value(&format!("{kind}Enable")) == Some("1");
        let host = value(&format!("{kind}Proxy"))?;
        let port = value(&format!("{kind}Port"))?;
        on.then(|| format!("{host}:{port}"))
    };
    // The exceptions are the list entries, "0 : *.local".
    let exceptions = settings.lines().filter_map(|line| {
        let (index, host) = line.split_once(" : ")?;
        index.trim().parse::<usize>().ok().map(|_| host)
    });
    variables_for(server("HTTPS"), server("HTTP"), exceptions)
}

/// The variables for what `reg query` printed of Windows' Internet Settings. The server is one
/// for everything, "host:port", or one a kind, "http=host:port;https=host:port".
#[cfg(any(windows, test))]
fn registry_variables(settings: &str) -> Vec<(&'static str, String)> {
    let value = |key: &str| {
        settings.lines().find_map(|line| {
            let mut words = line.split_whitespace();
            (words.next() == Some(key)).then(|| words.nth(1))?
        })
    };
    if value("ProxyEnable") != Some("0x1") {
        return vec![];
    }
    let Some(servers) = value("ProxyServer") else {
        return vec![];
    };
    let server = |kind: &str| {
        if !servers.contains('=') {
            return Some(servers.to_owned());
        }
        let mut entries = servers.split(';').filter_map(|entry| entry.split_once('='));
        entries
            .find(|(name, _)| *name == kind)
            .map(|(_, server)| server.to_owned())
    };
    let exceptions = value("ProxyOverride").unwrap_or_default();
    let exceptions = exceptions.split(';').filter(|host| *host != "<local>");
    variables_for(server("https"), server("http"), exceptions)
}

/// Servers on this machine, D1V's own tools among them, are never behind the proxy.
#[cfg(any(target_os = "macos", windows, test))]
fn variables_for<'a>(
    https: Option<String>,
    http: Option<String>,
    exceptions: impl Iterator<Item = &'a str>,
) -> Vec<(&'static str, String)> {
    let mut variables = vec![];
    for (server, upper, lower) in [
        (https, "HTTPS_PROXY", "https_proxy"),
        (http, "HTTP_PROXY", "http_proxy"),
    ] {
        if let Some(server) = server {
            let url = match server.contains("://") {
                true => server,
                false => format!("http://{server}"),
            };
            variables.extend([(upper, url.clone()), (lower, url)]);
        }
    }
    if variables.is_empty() {
        return variables;
    }
    let mut direct = vec!["localhost", "127.0.0.1", "::1"];
    for host in exceptions {
        let host = host.trim().trim_start_matches('*');
        if !host.is_empty() && !direct.contains(&host) {
            direct.push(host);
        }
    }
    let direct = direct.join(",");
    variables.extend([("NO_PROXY", direct.clone()), ("no_proxy", direct)]);
    variables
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
        // CodeBuddy takes 20 to 50 seconds to print it.
        ["--help"] => 60,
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
    config_for(id, &active(id))
}

pub fn config_for(id: &str, name: &str) -> PathBuf {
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

/// The model ids an agent offers, with a name where the id does not say enough.
type Listed = Vec<(String, Option<String>)>;

/// Asking takes up to ten seconds for some agents, and the model picker waits for all of
/// them. So the last answer is given at once, also after a restart, and renewed behind it.
/// An agent that offered nothing is asked every time: a sign-in shows right away.
async fn listed(id: &'static str, bin: &Path) -> Listed {
    static ASKED: LazyLock<Mutex<HashMap<String, Instant>>> = LazyLock::new(Mutex::default);
    static SAVING: Mutex<()> = Mutex::new(());
    let file = d1v_core::Paths::default_root().join("agent-models.json");
    let key = format!("{id} {} {}", active(id), bin.display());
    let last: Option<Listed> = serde_json::from_value(read(file.clone())[&key].take()).ok();
    let fresh = ASKED
        .lock()
        .unwrap()
        .get(&key)
        .is_some_and(|at| at.elapsed() < Duration::from_secs(30));
    if fresh && let Some(last) = last {
        return last;
    }
    ASKED.lock().unwrap().insert(key.clone(), Instant::now());
    let bin = bin.to_owned();
    let asking = tokio::spawn(async move {
        let found = ask_models(id, &bin).await;
        if !found.is_empty() {
            let _guard = SAVING.lock().unwrap();
            let mut all = read(file.clone());
            if !all.is_object() {
                all = json!({});
            }
            all[&key] = json!(found);
            if let Err(error) = super::models::write_private(&file, all.to_string().as_bytes()) {
                tracing::debug!(%error, "could not remember an agent's models");
            }
        }
        found
    });
    match last {
        Some(last) => last,
        // The first time, the picker does not wait for a slow one: it is asked to the end
        // all the same, and the answer is there the next time.
        None => match tokio::time::timeout(Duration::from_secs(10), asking).await {
            Ok(found) => found.unwrap_or_default(),
            Err(_) => vec![],
        },
    }
}

async fn ask_models(id: &str, bin: &Path) -> Listed {
    let mut names = std::collections::HashMap::new();
    let ids: Vec<String> = match id {
        // Codex is asked: its cache file appears only after it has run, so a fresh sign-in
        // had none and only the default was offered. The file does when it cannot answer.
        "codex" => match crate::usage::codex_models(bin).await {
            Some(models) => {
                let models = models.into_iter().filter(|(id, _)| valid(id));
                let ids = models.map(|(id, name)| {
                    names.extend(name.map(|name| (id.clone(), name)));
                    id
                });
                ids.collect()
            }
            None => read(config(id).join("models_cache.json"))["models"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|v| v["visibility"] != "hide")
                .filter_map(|v| v["slug"].as_str().filter(|s| valid(s)).map(String::from))
                .collect(),
        },
        "codebuddy" => codebuddy_models(&capture(bin, &["--help"]).await.unwrap_or_default()),
        // Claude Code names them with their versions; its aliases do when it cannot be asked.
        "claude" => match crate::acp_agents::offer(id).await {
            crate::acp_agents::Offer::Models(mut models) => {
                models.retain(|(id, _)| valid(id));
                names.extend(models.iter().cloned());
                models.into_iter().map(|(id, _)| id).collect()
            }
            _ => vec!["sonnet".into(), "opus".into(), "haiku".into()],
        },
        "antigravity" => {
            let raw = capture(bin, &["models"]).await.unwrap_or_default();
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
        "copilot" => crate::acp::copilot_models(bin)
            .await
            .into_iter()
            .filter(|m| valid(m))
            .collect(),
        _ => {
            let raw = match capture(bin, &["models"]).await {
                Some(s) => s,
                None => capture(bin, &["models", "--verbose"])
                    .await
                    .unwrap_or_default(),
            };
            open_models(&raw)
        }
    };
    ids.into_iter()
        .map(|id| {
            let name = names.get(&id).cloned();
            (id, name)
        })
        .collect()
}

async fn catalog_for(only: Option<&str>) -> Vec<ProviderModels> {
    let mut providers = vec![];
    for (id, name) in AGENTS {
        if only.is_some_and(|wanted| wanted != id) {
            continue;
        }
        let Some(bin) = binary(id) else { continue };
        let listed = listed(id, &bin).await;
        let mut models: Vec<_> = listed
            .iter()
            .map(|(m, name)| {
                let mut entry = super::models::entry(m, name.clone());
                entry.supports_effort = false;
                entry
            })
            .collect();
        // The default of DeepSeek Harness is a route that may have no key, and ZCode may have none.
        if !matches!(id, "opencode" | "dsh" | "zcode")
            && !listed.iter().any(|(m, _)| m == "default")
        {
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

/// These agents only run whole turns of their own (see [`crate::acp_agents`]). Nothing uses
/// one as a bare model.
pub fn resolve(id: &str) -> d1v_core::Result<ResolvedModel> {
    Err(match crate::acp_agents::Kind::of(id) {
        Some(agent) => {
            CoreError::Unavailable(format!("{} cannot be used as a bare model", agent.name()))
        }
        None => CoreError::NotFound(format!("Local agent {id}")),
    })
}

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
            if name != "default"
                && valid(&name)
                && entry.file_type().is_ok_and(|t| t.is_dir())
                && !entry.path().join(".d1v-pending").exists()
            {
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

        // The program of another layout or processor does not help: this script does not start it.
        write(&modules.join("codex/vendor/other-triple/bin/codex"), "");
        assert!(fails(&exe));
        write(&script, "#!/bin/sh\nexit 0\n");
        assert!(!fails(&exe));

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
    }
}

#[cfg(test)]
mod proxy_tests {
    use super::{proxy_variables, registry_variables};

    #[test]
    fn the_windows_proxy_becomes_variables() {
        let settings = "\r\nHKEY_CURRENT_USER\\...\\Internet Settings\r\n    ProxyEnable    REG_DWORD    0x1\r\n    \
            ProxyServer    REG_SZ    127.0.0.1:7890\r\n    ProxyOverride    REG_SZ    *.local;<local>\r\n";
        let variables = registry_variables(settings);
        assert_eq!(
            variables[0],
            ("HTTPS_PROXY", "http://127.0.0.1:7890".into())
        );
        assert_eq!(
            variables[4],
            ("NO_PROXY", "localhost,127.0.0.1,::1,.local".into())
        );
        let by_kind = settings.replace("127.0.0.1:7890", "http=a:1;https=b:2");
        assert_eq!(registry_variables(&by_kind)[0].1, "http://b:2");
        assert!(registry_variables(&settings.replace("0x1", "0x0")).is_empty());
    }

    #[test]
    fn the_system_proxy_becomes_variables() {
        let settings = "<dictionary> {\n  ExceptionsList : <array> {\n    0 : *.local\n  }\n  \
            HTTPEnable : 0\n  HTTPSEnable : 1\n  HTTPSPort : 7890\n  HTTPSProxy : 127.0.0.1\n}\n";
        let variables = proxy_variables(settings);
        assert_eq!(
            variables[0],
            ("HTTPS_PROXY", "http://127.0.0.1:7890".into())
        );
        assert_eq!(variables.len(), 4);
        assert_eq!(
            variables[2],
            ("NO_PROXY", "localhost,127.0.0.1,::1,.local".into())
        );
    }

    #[test]
    fn no_proxy_no_variables() {
        assert!(proxy_variables("<dictionary> {\n  HTTPSEnable : 0\n}\n").is_empty());
    }
}

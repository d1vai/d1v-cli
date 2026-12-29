//! Credentials and raw provider responses never cross the daemon boundary.
use crate::acp_agents::Offer;
use crate::local_agents::{AGENTS, accounts, active, binary, command, config_for, read};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// A token to try, with the workspace it is for when the login names one.
#[derive(Debug, PartialEq)]
struct Login {
    token: String,
    org: Option<String>,
}

impl From<String> for Login {
    fn from(token: String) -> Self {
        Login { token, org: None }
    }
}

/// OpenCode's active logins that can have a Go plan, Go keys first. A browser sign-in is saved as
/// OAuth with its workspace; OpenCode renews an expired one when it runs, so those are left out
/// rather than read as refused.
fn saved_go(dir: &Path) -> Vec<Login> {
    let query = || -> rusqlite::Result<Vec<Login>> {
        let db =
            Connection::open_with_flags(dir.join("opencode.db"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        db.busy_timeout(Duration::from_millis(250))?;
        let mut rows = db.prepare(
            "SELECT coalesce(json_extract(value,'$.key'),json_extract(value,'$.access')),
                    json_extract(value,'$.metadata.orgID')
             FROM credential
             WHERE active=1 AND (integration_id IN ('opencode-go','opencode')
                             OR connector_id IN ('opencode-go','opencode'))
               AND json_valid(value)
               AND length(coalesce(json_extract(value,'$.key'),json_extract(value,'$.access')))>0
               AND coalesce(json_extract(value,'$.expires'),9e15) > unixepoch()*1000
             ORDER BY (integration_id='opencode-go' OR connector_id='opencode-go') IS TRUE DESC,
                      time_updated DESC LIMIT 3",
        )?;
        rows.query_map([], |row| {
            Ok(Login {
                token: row.get(0)?,
                org: row.get(1)?,
            })
        })?
        .collect()
    };
    query().unwrap_or_default()
}

/// Everything OpenCode is signed in to, by its own id for it: it works with any provider, not
/// only its own plans.
fn opencode_connected(dir: &Path) -> Vec<String> {
    let query = || -> rusqlite::Result<Vec<String>> {
        let db =
            Connection::open_with_flags(dir.join("opencode.db"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        db.busy_timeout(Duration::from_millis(250))?;
        let mut rows = db.prepare(
            "SELECT DISTINCT coalesce(integration_id,connector_id) FROM credential
             WHERE coalesce(active,1)<>0 AND coalesce(integration_id,connector_id) IS NOT NULL
             ORDER BY 1",
        )?;
        rows.query_map([], |row| row.get(0))?.collect()
    };
    let saved = query().unwrap_or_default();
    if !saved.is_empty() {
        return saved;
    }
    let auth = read(dir.join("auth.json"));
    auth.as_object()
        .map(|o| o.keys().cloned().collect())
        .unwrap_or_default()
}

/// Tokens and cost OpenCode recorded on this computer in the last 7 days, with every provider.
fn opencode_week(dir: &Path) -> Option<Value> {
    let db = Connection::open_with_flags(dir.join("opencode.db"), OpenFlags::SQLITE_OPEN_READ_ONLY)
        .ok()?;
    db.busy_timeout(Duration::from_millis(250)).ok()?;
    // `message` is where versions before 2 keep them.
    ["session_message", "message"]
        .into_iter()
        .find_map(|table| {
            let sum = format!(
                "SELECT count(*), coalesce(sum(json_extract(data,'$.cost')),0.0),
                    sum(json_extract(data,'$.tokens.input')
                      + coalesce(json_extract(data,'$.tokens.output'),0)
                      + coalesce(json_extract(data,'$.tokens.reasoning'),0)
                      + coalesce(json_extract(data,'$.tokens.cache.read'),0)
                      + coalesce(json_extract(data,'$.tokens.cache.write'),0))
             FROM {table}
             WHERE time_created > (unixepoch()-7*86400)*1000 AND json_valid(data)
               AND json_extract(data,'$.tokens.input') IS NOT NULL"
            );
            let (count, cost, tokens) = db
                .query_row(&sum, [], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, f64>(1)?,
                        row.get::<_, Option<f64>>(2)?,
                    ))
                })
                .ok()?;
            (count > 0).then(|| json!({"tokens": tokens.unwrap_or(0.), "cost": cost}))
        })
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|s| !s.trim().is_empty())
}

fn token(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(String::from)
}

fn credentials(id: &str, home: &Path, account: &str) -> Vec<Login> {
    if id == "opencode" {
        return go_credentials(home);
    }
    credential(id, home, account)
        .map(Login::from)
        .into_iter()
        .collect()
}

fn opencode_data(home: &Path) -> PathBuf {
    env("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share"))
        .join("opencode")
}

fn go_credentials(home: &Path) -> Vec<Login> {
    if let Some(key) = env("D1V_OPENCODE_GO_KEY") {
        return vec![key.into()];
    }
    let dir = opencode_data(home);
    let saved = saved_go(&dir);
    if !saved.is_empty() {
        return saved;
    }
    let auth = read(dir.join("auth.json"));
    token(&auth["opencode-go"]["key"])
        .or_else(|| token(&auth["opencode"]["key"]))
        .or_else(|| env("OPENCODE_API_KEY"))
        .map(Login::from)
        .into_iter()
        .collect()
}

#[cfg(target_os = "macos")]
fn claude_keychain_service(directory: Option<&str>) -> String {
    use sha2::{Digest, Sha256};

    let service = "Claude Code-credentials";
    match directory.filter(|path| !path.is_empty()) {
        Some(path) => {
            let hash = format!("{:x}", Sha256::digest(path));
            format!("{service}-{}", &hash[..8])
        }
        None => service.into(),
    }
}

fn credential(id: &str, home: &Path, account: &str) -> Option<String> {
    match id {
        "codex" => {
            token(&read(config_for(id, account).join("auth.json"))["tokens"]["access_token"])
        }
        "claude" => {
            let auth = read(config_for(id, account).join(".credentials.json"));
            let key = token(&auth["claudeAiOauth"]["accessToken"]).or_else(|| {
                if account == "default" {
                    env("CLAUDE_CODE_OAUTH_TOKEN")
                } else {
                    None
                }
            });
            #[cfg(target_os = "macos")]
            if key.is_none() {
                let directory = if account == "default" {
                    std::env::var_os("CLAUDE_SECURESTORAGE_CONFIG_DIR")
                        .or_else(|| std::env::var_os("CLAUDE_CONFIG_DIR"))
                } else {
                    Some(config_for(id, account).into_os_string())
                };
                let service =
                    claude_keychain_service(directory.as_deref().and_then(|dir| dir.to_str()));
                let out = std::process::Command::new("/usr/bin/security")
                    .args(["find-generic-password", "-s", &service, "-w"])
                    .output()
                    .ok()?;
                let data: Value = serde_json::from_slice(&out.stdout).ok()?;
                return token(&data["claudeAiOauth"]["accessToken"]);
            }
            key
        }
        "copilot" => env("COPILOT_GITHUB_TOKEN").or_else(|| {
            let auth = read(home.join(".config/github-copilot/apps.json"));
            auth.as_object()?
                .iter()
                .find(|(k, _)| k.starts_with("github.com:"))
                .and_then(|(_, v)| token(&v["oauth_token"]))
        }),
        _ => None,
    }
}

/// Normalize provider timestamps to Unix seconds. Missing and malformed values stay absent.
fn reset_seconds(value: &Value) -> Option<i64> {
    let seconds = value.as_i64().or_else(|| {
        chrono::DateTime::parse_from_rfc3339(value.as_str()?)
            .ok()
            .map(|date| date.timestamp())
    })?;
    (1..253_402_300_800).contains(&seconds).then_some(seconds)
}

fn set_reset(window: &mut Value, reset_at: Option<i64>) {
    if let Some(seconds) = reset_at {
        window["reset_at"] = json!(seconds);
    }
}

fn windows(id: &str, v: &Value) -> Vec<Value> {
    let mut rows = vec![];
    let mut add = |label: &str, n: Option<f64>, reset_at| {
        if let Some(used) = n.filter(|n| (0.0..=100.0).contains(n)) {
            let mut window = json!({"label":label,"used":used});
            set_reset(&mut window, reset_at);
            rows.push(window);
        }
    };
    match id {
        "codex" => {
            // From the service, or from `codex app-server`, which names things differently.
            for (key, cli_key, label) in [
                ("primary_window", "primary", "5h"),
                ("secondary_window", "secondary", "7d"),
            ] {
                let (w, cli) = (&v["rate_limit"][key], &v["rateLimits"][cli_key]);
                let minutes = cli["windowDurationMins"].as_u64();
                let seconds = w["limit_window_seconds"].as_u64();
                let label = match seconds.or(minutes.map(|m| m * 60)) {
                    Some(604800) => "7d".into(),
                    Some(s) => format!("{}h", s / 3600),
                    None => label.into(),
                };
                let used = w["used_percent"].as_f64();
                add(
                    &label,
                    used.or_else(|| cli["usedPercent"].as_f64()),
                    reset_seconds(&w["reset_at"]).or_else(|| reset_seconds(&cli["resetsAt"])),
                );
            }
        }
        "claude" => {
            for (key, label) in [("five_hour", "5h"), ("seven_day", "7d")] {
                add(
                    label,
                    v[key]["utilization"].as_f64(),
                    reset_seconds(&v[key]["resets_at"]),
                );
            }
        }
        "copilot" => add(
            "AI",
            v["quota_snapshots"]["premium_interactions"]["percent_remaining"]
                .as_f64()
                .or_else(|| {
                    v["quotaSnapshots"]["premium_interactions"]["remainingPercentage"].as_f64()
                })
                .map(|p| 100. - p),
            reset_seconds(&v["quota_reset_date"]),
        ),
        _ => {
            for (keys, label) in [
                (["rolling", "five_hour", "session"], "5h"),
                (["weekly", "seven_day", "week"], "7d"),
                (["monthly", "month", "thirty_day"], "30d"),
            ] {
                let data = v.get("usage").unwrap_or(v);
                if let Some((used, window)) = keys.iter().find_map(|key| {
                    let window = &data[key];
                    let used = window["used_percent"]
                        .as_f64()
                        .or_else(|| window["percent"].as_f64())
                        .or_else(|| window["utilization"].as_f64())
                        .or_else(|| {
                            Some(100. * window["used"].as_f64()? / window["limit"].as_f64()?)
                        })?;
                    Some((used, window))
                }) {
                    add(
                        label,
                        Some(used),
                        reset_seconds(&window["reset_at"])
                            .or_else(|| reset_seconds(&window["resets_at"])),
                    );
                }
            }
        }
    }
    rows
}

/// What a provider last answered, by agent and account.
struct Answer {
    at: Instant,
    row: Value,
    /// The provider asked not to be asked again before this.
    wait_until: Option<Instant>,
}

static ANSWERS: LazyLock<Mutex<HashMap<String, Answer>>> = LazyLock::new(Mutex::default);
/// Opening the usage panel again within this does not ask the provider again.
const FRESH: Duration = Duration::from_secs(60);
/// How long numbers stand in for an answer that did not come.
const STALE: Duration = Duration::from_secs(3 * 60 * 60);

impl Answer {
    /// The row to show without asking, if there is one.
    fn ready(&self) -> Option<Value> {
        let waiting = self.wait_until.is_some_and(|until| until > Instant::now());
        (self.at.elapsed() < FRESH && self.row["status"] == "ok" || waiting)
            .then(|| self.standing_in(if waiting { "rate_limited" } else { "ok" }))
    }

    /// The last numbers under a new status, or no numbers once they are old.
    fn standing_in(&self, status: &str) -> Value {
        let mut row = self.row.clone();
        row["status"] = json!(status);
        if self.at.elapsed() > STALE {
            row["windows"] = json!([]);
        }
        row
    }
}

/// [`ask`], asking no more often than it helps: a passing failure keeps the last numbers.
async fn fetch(id: &'static str, name: &str, account: &str) -> Value {
    let key = format!("{id}/{account}");
    if let Some(row) = ANSWERS.lock().unwrap().get(&key).and_then(Answer::ready) {
        return row;
    }
    let (row, wait) = ask(id, name, account).await;
    let mut answers = ANSWERS.lock().unwrap();
    let status = row["status"].as_str().unwrap_or_default().to_owned();
    let last = answers.remove(&key);
    let wait_until = wait.map(|wait| Instant::now() + wait);
    match (status.as_str(), last) {
        ("rate_limited" | "unavailable", Some(mut last)) if last.row["windows"] != json!([]) => {
            last.wait_until = wait_until;
            let row = last.standing_in(&status);
            answers.insert(key, last);
            row
        }
        _ => {
            let at = Instant::now();
            let kept = row.clone();
            answers.insert(
                key,
                Answer {
                    at,
                    row: kept,
                    wait_until,
                },
            );
            row
        }
    }
}

/// Codex: from its login file, which is quick; otherwise it is asked itself. It also knows a
/// login kept in the keychain, and renews one that has expired.
async fn codex(account: &str) -> Value {
    let mut row = fetch("codex", AGENTS[0].1, account).await;
    if matches!(
        row["status"].as_str(),
        Some("no_credentials" | "denied" | "unavailable")
    ) && let Some(bin) = binary("codex")
        && let Some((status, items)) = codex_limits(&bin, account).await
        // Numbers from before are better than none.
        && (!items.is_empty() || row["windows"] == json!([]))
    {
        row["status"] = json!(status);
        row["windows"] = json!(items);
    }
    row
}

/// Asks `codex app-server` each of `requests`, and gives its answers in the same order. It
/// knows the login wherever it is kept and renews one that has expired.
async fn ask_codex(bin: &Path, account: &str, requests: [(&str, Value); 2]) -> Option<[Value; 2]> {
    let mut command = crate::local_agents::command(bin);
    if account != "default" {
        command
            .env("CODEX_HOME", config_for("codex", account))
            .env_remove("OPENAI_API_KEY")
            .env_remove("CODEX_API_KEY")
            .env_remove("CODEX_SQLITE_HOME");
    }
    let mut child = command
        .arg("app-server")
        .current_dir(std::env::temp_dir())
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut text = format!(
        "{}\n{}\n",
        json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":"d1v","title":"D1V","version":env!("CARGO_PKG_VERSION")}}}),
        json!({"method":"initialized"}),
    );
    for (id, (method, params)) in (2..).zip(requests) {
        let mut request = json!({"id":id,"method":method});
        if !params.is_null() {
            request["params"] = params;
        }
        text.push_str(&format!("{request}\n"));
    }
    // Kept open until the answers are in: Codex leaves when its input ends.
    let mut input = child.stdin.take()?;
    let mut lines = BufReader::new(child.stdout.take()?).lines();
    let read = async {
        input.write_all(text.as_bytes()).await.ok()?;
        let (mut first, mut second) = (None, None);
        while first.is_none() || second.is_none() {
            let line = lines.next_line().await.ok()??;
            let frame: Value = serde_json::from_str(&line).unwrap_or_default();
            match frame["id"].as_u64() {
                Some(2) => first = Some(frame),
                Some(3) => second = Some(frame),
                _ => {}
            }
        }
        Some([first?, second?])
    };
    tokio::time::timeout(Duration::from_secs(8), read)
        .await
        .ok()?
}

async fn codex_limits(bin: &Path, account: &str) -> Option<(&'static str, Vec<Value>)> {
    let [account, limits] = ask_codex(
        bin,
        account,
        [
            ("account/read", json!({"refreshToken":false})),
            ("account/rateLimits/read", Value::Null),
        ],
    )
    .await?;
    Some(codex_status(&account, &limits))
}

/// The models Codex offers the signed-in account, each with its display name. `None` when it
/// is signed out (it would list its built-in ones, which it may not be able to use) or did
/// not say.
pub(crate) async fn codex_models(bin: &Path) -> Option<Vec<(String, Option<String>)>> {
    let [account, list] = ask_codex(
        bin,
        &active("codex"),
        [
            ("account/read", json!({"refreshToken":false})),
            ("model/list", json!({"limit":100})),
        ],
    )
    .await?;
    if account["result"]["account"].is_null() {
        return None;
    }
    let models: Vec<_> = list["result"]["data"]
        .as_array()?
        .iter()
        .filter(|model| model["hidden"] != true)
        .filter_map(|model| {
            let id = model["model"].as_str()?.to_owned();
            let name = model["displayName"].as_str().map(str::to_owned);
            Some((id, name))
        })
        .collect();
    (!models.is_empty()).then_some(models)
}

/// Claude Code without a subscription login here can still answer: with an API key, another
/// provider's address and token (from its settings or the environment), or a login only it can
/// read. Only whether these are set is looked at.
async fn claude_works(bin: &Path, account: &str) -> bool {
    let dir = config_for("claude", account);
    if claude_key(&read(dir.join("settings.json")), |name| {
        account == "default" && std::env::var_os(name).is_some()
    }) {
        return true;
    }
    let mut command = crate::local_agents::command(bin);
    if account != "default" {
        command.env("CLAUDE_CONFIG_DIR", dir);
        for name in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_SECURESTORAGE_CONFIG_DIR",
        ] {
            command.env_remove(name);
        }
    }
    let output = command
        .args(["auth", "status"])
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(Duration::from_secs(5), output).await {
        Ok(Ok(out)) => serde_json::from_slice::<Value>(&out.stdout)
            .is_ok_and(|status| status["loggedIn"] == true),
        _ => false,
    }
}

fn claude_key(settings: &Value, in_environment: impl Fn(&str) -> bool) -> bool {
    settings["apiKeyHelper"].is_string()
        || [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
        ]
        .iter()
        .any(|name| {
            in_environment(name)
                || settings["env"][name]
                    .as_str()
                    .is_some_and(|value| !value.is_empty() && value != "0")
        })
}

/// What Codex said about its account and its limits. An API key has an account and no limits.
fn codex_status(account: &Value, limits: &Value) -> (&'static str, Vec<Value>) {
    let items = windows("codex", &limits["result"]);
    let status = if !items.is_empty() {
        "ok"
    } else if account.get("error").is_some() {
        "unavailable"
    } else if account["result"]["account"].is_null() {
        "no_credentials"
    } else if account["result"]["account"]["type"] == "chatgpt" {
        "unavailable"
    } else {
        "signed_in"
    };
    (status, items)
}

/// The agent's usage, and how long to wait when its provider refused for being asked too often.
async fn ask(id: &'static str, name: &str, account: &str) -> (Value, Option<Duration>) {
    let mut wait = None;
    let mut row = json!({"id":id,"name":name,"status":"unavailable","windows":[],"account":account,"accounts":["default"]});
    if id == "copilot"
        && let Some(bin) = binary(id)
        && let Some(data) = crate::acp::copilot_info(&bin, "account.getQuota").await
    {
        let items = windows(id, &data);
        if !items.is_empty() {
            row["windows"] = json!(items);
            row["status"] = json!("ok");
        }
        return (row, None);
    }
    let credential_account = account.to_owned();
    let Ok(Ok(Some(logins))) = tokio::time::timeout(
        Duration::from_secs(4),
        tokio::task::spawn_blocking(move || {
            Some(credentials(id, &d1v_core::home_dir()?, &credential_account))
                .filter(|l| !l.is_empty())
        }),
    )
    .await
    else {
        row["status"] = json!(match binary(id) {
            None => "not_installed",
            Some(bin) if id == "claude" && claude_works(&bin, account).await => "signed_in",
            Some(_) => "no_credentials",
        });
        return (row, None);
    };
    let Some(client) = client() else {
        return (row, None);
    };
    for login in logins {
        let mut request = match id {
            "codex" => client.get("https://chatgpt.com/backend-api/wham/usage"),
            "claude" => client
                .get("https://api.anthropic.com/api/oauth/usage")
                .header("anthropic-beta", "oauth-2025-04-20"),
            "copilot" => client.get("https://api.github.com/copilot_internal/user"),
            _ => client.get("https://opencode.ai/zen/go/v1/usage"),
        };
        if let Some(org) = &login.org {
            request = request.header("x-opencode-org-id", org);
        }
        let Ok(response) = request.bearer_auth(login.token).send().await else {
            continue;
        };
        let status = response.status().as_u16();
        if status == 429 {
            let after = response.headers().get("retry-after");
            let seconds = after.and_then(|v| v.to_str().ok()?.trim().parse().ok());
            wait = Some(Duration::from_secs(seconds.unwrap_or(60).clamp(30, 900)));
        }
        let body = response.json::<Value>().await.unwrap_or_default();
        if status == 200 {
            let data = windows(id, &body);
            if !data.is_empty() {
                row["windows"] = json!(data);
                row["status"] = json!("ok");
                return (row, None);
            }
        }
        if let Some(reason) = refusal(status, &body) {
            row["status"] = json!(reason);
        }
    }
    (row, wait)
}

/// OpenCode: the Go plan's limits when there is one, otherwise what it is signed in to; and in
/// both cases what it used here.
async fn opencode() -> Value {
    let mut row = fetch("opencode", AGENTS[3].1, "default").await;
    if row["status"] == "not_installed" {
        return row;
    }
    let local = tokio::task::spawn_blocking(|| {
        let dir = opencode_data(&d1v_core::home_dir()?);
        Some((opencode_connected(&dir), opencode_week(&dir)))
    })
    .await
    .ok()
    .flatten();
    let Some((connected, week)) = local else {
        return row;
    };
    if let Some(week) = week {
        row["week"] = week;
    }
    let connected = working_logins(connected, row["status"].as_str().unwrap_or_default());
    if row["status"] != "ok" && !connected.is_empty() {
        row["status"] = json!("signed_in");
    }
    row["connected"] = json!(connected);
    row
}

/// The logins left after what the usage request said about OpenCode's own.
fn working_logins(mut connected: Vec<String>, status: &str) -> Vec<String> {
    connected.retain(|id| match status {
        "no_plan" => id != "opencode-go",
        "denied" => id != "opencode-go" && id != "opencode",
        _ => true,
    });
    connected
}

fn client() -> Option<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent("D1V/1.0")
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(7))
        .build()
        .ok()
}

/// Why the provider gave no usage. A valid login without the plan is not a sign-in problem.
fn refusal(status: u16, body: &Value) -> Option<&'static str> {
    match status {
        403 if body["error"]["type"] == "EntitlementError" => Some("no_plan"),
        401 | 403 => Some("denied"),
        429 => Some("rate_limited"),
        _ => None,
    }
}

/// The login the CodeBuddy CLI and WorkBuddy share, newest first when there are several.
fn codebuddy_login(home: &Path) -> Option<Value> {
    let data = if cfg!(target_os = "macos") {
        home.join("Library/Application Support")
    } else if cfg!(windows) {
        home.join("AppData/Local")
    } else {
        home.join(".local/share")
    };
    let mut files: Vec<_> = std::fs::read_dir(data.join("CodeBuddyExtension/Data/Public/auth"))
        .ok()?
        .flatten()
        .filter(|f| f.path().extension().is_some_and(|e| e == "info"))
        .filter_map(|f| Some((f.metadata().ok()?.modified().ok()?, f.path())))
        .collect();
    files.sort();
    files
        .into_iter()
        .rev()
        .map(|(_, path)| read(path))
        .find(|login| token(&login["auth"]["accessToken"]).is_some())
}

/// The token goes only to CodeBuddy's own sites, whatever the login file says.
fn codebuddy_host(login: &Value) -> Option<&'static str> {
    ["www.codebuddy.cn", "www.codebuddy.ai"]
        .into_iter()
        .find(|host| login["auth"]["domain"] == *host)
}

/// Credits of all packages in the current cycle, as WorkBuddy adds them up.
fn codebuddy_credits(v: &Value) -> Option<Value> {
    let number = |v: &Value| {
        v.as_f64()
            .or_else(|| v.as_str()?.parse().ok())
            .filter(|n: &f64| n.is_finite() && *n > 0.)
            .unwrap_or(0.)
    };
    let packages = v["data"]["Packages"].as_array()?;
    let sum = |key: &str| packages.iter().map(|p| number(&p[key])).sum::<f64>();
    let (total, left) = (sum("CycleTotalCapacity"), sum("CycleRemainCapacity"));
    (total > 0.).then(|| {
        json!({"label":"credits","used":(100. * (total - left) / total).clamp(0., 100.),
               "left":left,"total":total})
    })
}

async fn codebuddy() -> Value {
    let mut row = json!({
        "id": "codebuddy", "name": "CodeBuddy · WorkBuddy",
        "status": "no_credentials", "windows": [],
        "account": "default", "accounts": ["default"]
    });
    if binary("codebuddy").is_none() {
        row["status"] = json!("not_installed");
        return row;
    }
    let login = tokio::task::spawn_blocking(|| codebuddy_login(&d1v_core::home_dir()?))
        .await
        .ok()
        .flatten();
    let Some(login) = login else {
        return row;
    };
    row["status"] = json!("unavailable");
    let (Some(host), Some(key), Some(client)) = (
        codebuddy_host(&login),
        token(&login["auth"]["accessToken"]),
        client(),
    ) else {
        return row;
    };
    let response = client
        .post(format!(
            "https://{host}/billing/meter/get-user-resource-summary"
        ))
        .bearer_auth(key)
        .header("X-Domain", host)
        .header(
            "X-User-Id",
            login["account"]["uid"].as_str().unwrap_or_default(),
        )
        .json(&json!({}))
        .send()
        .await;
    if let Ok(response) = response {
        let status = response.status().as_u16();
        let body = response.json::<Value>().await.unwrap_or_default();
        if let Some(credits) = codebuddy_credits(&body) {
            row["windows"] = json!([credits]);
            row["status"] = json!("ok");
        } else if let Some(reason) = refusal(status, &body) {
            row["status"] = json!(reason);
        }
    }
    row
}

/// Google Antigravity through its own documented command (`agy usage --json`): there is no public
/// quota API, and its credentials may not be used by other software. A good answer is kept for
/// a while, so opening the usage panel again does not ask Google again.
async fn antigravity() -> Value {
    static LAST: Mutex<Option<(Instant, Value)>> = Mutex::new(None);
    if let Some((at, row)) = &*LAST.lock().unwrap()
        && at.elapsed() < Duration::from_secs(120)
    {
        return row.clone();
    }
    let mut row = json!({
        "id": "antigravity", "name": AGENTS[5].1,
        "status": "not_installed", "windows": [],
        "account": "default", "accounts": ["default"]
    });
    let Some(bin) = binary("antigravity") else {
        return row;
    };
    let run = command(&bin)
        .args(["usage", "--json"])
        .current_dir(std::env::temp_dir())
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    row["status"] = json!("unavailable");
    let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(10), run).await else {
        return row;
    };
    let windows = antigravity_windows(&serde_json::from_slice(&out.stdout).unwrap_or_default());
    if !windows.is_empty() {
        row["status"] = json!("ok");
        row["windows"] = json!(windows);
        *LAST.lock().unwrap() = Some((Instant::now(), row.clone()));
    } else if String::from_utf8_lossy(&out.stderr).contains("sign in") {
        row["status"] = json!("no_credentials");
    }
    row
}

/// Agents that offer no way to read their limits: only whether they are there and signed in.
async fn signed_in(id: &str, name: &str) -> Value {
    let status = if binary(id).is_none() {
        "not_installed"
    } else if id == "dsh" && !deepseek_key(&d1v_core::home_dir().unwrap_or_default()) {
        "no_credentials"
    } else {
        match crate::acp_agents::offer(id).await {
            Offer::Models(_) => "signed_in",
            Offer::SignedOut => "no_credentials",
            Offer::Unknown => "unavailable",
        }
    };
    json!({
        "id": id, "name": name, "status": status, "windows": [],
        "account": "default", "accounts": ["default"]
    })
}

/// DeepSeek Harness lists a model before there is a key for it, so look whether any is kept.
/// What the file says is not read.
fn deepseek_key(home: &std::path::Path) -> bool {
    let root = std::env::var_os("DSH_HOME").map_or_else(|| home.join(".dsh"), Into::into);
    std::env::var_os("DEEPSEEK_API_KEY").is_some()
        || std::fs::metadata(root.join(".credentials.yaml")).is_ok_and(|file| file.len() > 4)
}

/// Each group of models has its own weekly limit and, on paid plans, a 5-hour one.
fn antigravity_windows(answer: &Value) -> Vec<Value> {
    let groups = answer["command"]["data"]["groups"].as_array();
    let mut windows = vec![];
    for group in groups.into_iter().flatten() {
        let name = group["name"].as_str().unwrap_or_default();
        let name = name.strip_suffix(" Models").unwrap_or(name);
        let name = name.strip_suffix(" models").unwrap_or(name);
        let mut limits = vec![];
        for bucket in group["buckets"].as_array().into_iter().flatten() {
            let window = format!("{} {}", bucket["window"], bucket["name"]).to_lowercase();
            let label = if window.contains("week") {
                "7d"
            } else if ["5h", "5-h", "5_h", "5 h", "five", "hour"]
                .iter()
                .any(|word| window.contains(word))
            {
                "5h"
            } else {
                continue;
            };
            if let Some(left) = bucket["remaining_fraction"]
                .as_f64()
                .filter(|left| (0.0..=1.0).contains(left))
            {
                let mut limit = json!({"label":label,"group":name,"used":(1.0-left)*100.0});
                set_reset(
                    &mut limit,
                    reset_seconds(&bucket["reset_at"])
                        .or_else(|| reset_seconds(&bucket["reset_time"])),
                );
                limits.push(limit);
            }
        }
        limits.sort_by_key(|limit| limit["label"] != "5h");
        windows.extend(limits);
    }
    windows
}

async fn account_usage(id: &'static str, name: &str, include_accounts: bool) -> Value {
    use futures_util::{StreamExt, stream};

    let selected = active(id);
    let mut names = accounts(id);
    names[1..].sort();
    let read = |account: String| async move {
        if id == "codex" {
            codex(&account).await
        } else {
            fetch(id, name, &account).await
        }
    };
    let (mut row, usage) = tokio::join!(read(selected.clone()), async {
        if !include_accounts || names.len() < 2 {
            return Vec::new();
        }
        let others: Vec<_> = names
            .iter()
            .filter(|name| **name != selected)
            .cloned()
            .collect();
        stream::iter(others.into_iter().map(read))
            .buffered(4)
            .collect()
            .await
    });
    if !usage.is_empty() {
        row["account_usage"] = json!(usage);
    }
    row["accounts"] = json!(names);
    row
}

pub async fn list(include_accounts: bool) -> Value {
    let (a, b, c, d, e, f, g, h, i) = tokio::join!(
        account_usage("codex", AGENTS[0].1, include_accounts),
        account_usage("claude", AGENTS[1].1, include_accounts),
        fetch("copilot", AGENTS[2].1, "default"),
        opencode(),
        codebuddy(),
        antigravity(),
        signed_in("dsh", AGENTS[6].1),
        signed_in("mcode", AGENTS[7].1),
        signed_in("zcode", AGENTS[8].1)
    );
    let mut providers = [a, b, c, d, e, f, g, h, i];
    for row in &mut providers {
        let id = row["id"].as_str().unwrap_or_default();
        if let Some(dir) = crate::local_agents::command_dir(id) {
            row["command_dir"] = json!(dir);
        }
    }
    json!({"providers":providers})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn claude_with_a_key_of_its_own_counts_as_signed_in() {
        let none = |_: &str| false;
        assert!(!claude_key(&json!({}), none));
        assert!(!claude_key(&json!({"env":{"ANTHROPIC_API_KEY":""}}), none));
        assert!(claude_key(
            &json!({"env":{"ANTHROPIC_AUTH_TOKEN":"x"}}),
            none
        ));
        assert!(claude_key(&json!({"apiKeyHelper":"~/key.sh"}), none));
        assert!(claude_key(&json!({}), |name| name == "ANTHROPIC_API_KEY"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn codex_lists_the_models_of_its_account() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake = |name: &str, account: &str| {
            let file = dir.path().join(name);
            let script = format!(
                "#!/bin/sh\nprintf '%s\\n' '{{\"id\":2,\"result\":{{\"account\":{account}}}}}' \
                 '{{\"id\":3,\"result\":{{\"data\":[{{\"model\":\"gpt-6-luna\",\"displayName\":\"GPT-6-Luna\",\"hidden\":false}},\
                 {{\"model\":\"gpt-reserve\",\"displayName\":\"Reserve\",\"hidden\":true}}]}}}}'\ncat >/dev/null\n"
            );
            std::fs::write(&file, script).unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
            file
        };
        assert_eq!(
            codex_models(&fake("in", r#"{"type":"chatgpt"}"#)).await,
            Some(vec![("gpt-6-luna".into(), Some("GPT-6-Luna".into()))])
        );
        assert_eq!(codex_models(&fake("out", "null")).await, None);
    }

    #[test]
    fn codex_reports_its_own_limits() {
        let limits = json!({"id":3,"result":{"rateLimits":{
            "primary":{"usedPercent":4,"windowDurationMins":300},
            "secondary":{"usedPercent":79,"windowDurationMins":10080}}}});
        let chatgpt = json!({"id":2,"result":{"account":{"type":"chatgpt"}}});
        let (status, items) = codex_status(&chatgpt, &limits);
        assert_eq!(status, "ok");
        assert_eq!(
            items,
            [
                json!({"label":"5h","used":4.0}),
                json!({"label":"7d","used":79.0})
            ]
        );
        let none = json!({"id":3,"error":{"code":-32600}});
        let status = |account: Value| codex_status(&json!({"result":{"account":account}}), &none).0;
        assert_eq!(status(Value::Null), "no_credentials");
        assert_eq!(status(json!({"type":"apiKey"})), "signed_in");
        assert_eq!(status(json!({"type":"chatgpt"})), "unavailable");
        assert_eq!(codex_status(&none, &none).0, "unavailable");
    }

    #[test]
    fn snapshots_only_report_known_percentages() {
        assert_eq!(
            windows(
                "codex",
                &json!({"rate_limit":{"primary_window":{"used_percent":0}},"token":"secret"})
            ),
            [json!({"label":"5h","used":0.0})]
        );
        assert!(windows("claude", &json!({"seven_day":{"utilization":110}})).is_empty());
        assert_eq!(
            windows(
                "copilot",
                &json!({"quota_snapshots":{"premium_interactions":{"percent_remaining":90}}})
            )[0]["used"],
            10.
        );
        assert_eq!(
            windows("opencode", &json!({"weekly":{"used":1,"limit":4}}))[0]["used"],
            25.
        );
    }

    #[test]
    fn quota_resets_keep_the_provider_timestamp() {
        let codex = windows(
            "codex",
            &json!({"rateLimits":{"primary":{"usedPercent":40,"resetsAt":1767225600}}}),
        );
        assert_eq!(codex[0]["reset_at"], 1767225600);
        let claude = windows(
            "claude",
            &json!({
                "five_hour":{"utilization":5,"resets_at":"2026-01-01T09:00:00+09:00"},
                "seven_day":{"utilization":7,"resets_at":"unknown"}
            }),
        );
        assert_eq!(claude[0]["reset_at"], 1767225600);
        assert!(claude[1].get("reset_at").is_none());
    }

    #[test]
    fn go_key_uses_only_active_go_credentials_before_zen() {
        let dir = tempfile::tempdir().unwrap();
        assert!(saved_go(dir.path()).is_empty());
        let db = Connection::open(dir.path().join("opencode.db")).unwrap();
        db.execute_batch(r#"
            CREATE TABLE credential(integration_id TEXT,connector_id TEXT,active INT,value TEXT,time_updated INT);
            INSERT INTO credential VALUES ('opencode-go',NULL,0,'{"key":"inactive"}',4),
                ('opencode',NULL,1,'{"key":"zen"}',3),
                ('opencode-go',NULL,1,'{"key":"go"}',1);"#).unwrap();
        let keys = |logins: Vec<Login>| logins.into_iter().map(|l| l.token).collect::<Vec<_>>();
        assert_eq!(keys(saved_go(dir.path())), ["go", "zen"]);

        // A browser sign-in: the token is under `access`, with its workspace beside it.
        db.execute_batch(
            r#"
            DELETE FROM credential;
            INSERT INTO credential VALUES ('opencode',NULL,1,
                '{"type":"oauth","access":"web","metadata":{"orgID":"org_1"}}',5);"#,
        )
        .unwrap();
        assert_eq!(
            saved_go(dir.path()),
            [Login {
                token: "web".into(),
                org: Some("org_1".into())
            }]
        );
    }

    #[test]
    fn opencode_counts_any_login_and_its_own_records() {
        let dir = tempfile::tempdir().unwrap();
        assert!(opencode_connected(dir.path()).is_empty());
        assert_eq!(opencode_week(dir.path()), None);
        std::fs::write(
            dir.path().join("auth.json"),
            r#"{"anthropic":{"type":"api","key":"k"}}"#,
        )
        .unwrap();
        assert_eq!(opencode_connected(dir.path()), ["anthropic"]);

        let db = Connection::open(dir.path().join("opencode.db")).unwrap();
        db.execute_batch(
            r#"
            CREATE TABLE credential (integration_id TEXT, connector_id TEXT, active INTEGER, value TEXT, time_updated INTEGER);
            INSERT INTO credential VALUES ('opencode',NULL,1,'{"type":"oauth","access":"old","expires":1}',2),
                ('opencode',NULL,0,'{}',1), ('groq',NULL,NULL,'{}',1), ('off',NULL,0,'{}',1);
            CREATE TABLE session_message (time_created INTEGER, data TEXT);
            INSERT INTO session_message VALUES
                (unixepoch()*1000,'{"cost":0.5,"tokens":{"input":10,"output":5,"cache":{"read":100,"write":0}}}'),
                (unixepoch()*1000,'{"cost":0.25,"tokens":{"input":1,"output":1}}'),
                (unixepoch()*1000,'{"type":"user"}'),
                ((unixepoch()-8*86400)*1000,'{"cost":9,"tokens":{"input":9,"output":9}}');"#,
        )
        .unwrap();
        assert_eq!(opencode_connected(dir.path()), ["groq", "opencode"]);
        assert_eq!(
            opencode_week(dir.path()),
            Some(json!({"tokens":117.0,"cost":0.75}))
        );
        // Expired: OpenCode renews it itself, so it is not sent and not called refused.
        assert!(saved_go(dir.path()).is_empty());
    }

    #[test]
    fn a_login_without_the_plan_still_counts() {
        let logins = || vec!["groq".into(), "opencode".into(), "opencode-go".into()];
        assert_eq!(working_logins(logins(), "no_plan"), ["groq", "opencode"]);
        assert_eq!(working_logins(logins(), "denied"), ["groq"]);
        assert_eq!(working_logins(logins(), "ok").len(), 3);
    }

    #[test]
    fn antigravity_groups_have_their_own_limits() {
        let answer = json!({"command":{"data":{"groups":[
            {"name":"Gemini Models","buckets":[
                {"window":"weekly","remaining_fraction":0.25},
                {"window":"5h","name":"Five Hour Limit Remaining","remaining_fraction":1}]},
            {"name":"Claude and GPT models","buckets":[
                {"window":"weekly","remaining_fraction":2},
                {"window":"weekly","remaining_fraction":0}]}
        ]}}});
        assert_eq!(
            antigravity_windows(&answer),
            [
                json!({"label":"5h","group":"Gemini","used":0.0}),
                json!({"label":"7d","group":"Gemini","used":75.0}),
                json!({"label":"7d","group":"Claude and GPT","used":100.0}),
            ]
        );
        assert!(antigravity_windows(&Value::Null).is_empty());
    }

    #[test]
    fn a_passing_failure_keeps_the_last_numbers() {
        assert_eq!(refusal(429, &Value::Null), Some("rate_limited"));
        let answer = |status: &str, wait: Option<u64>| Answer {
            at: Instant::now(),
            row: json!({"status":status,"windows":[1]}),
            wait_until: wait.map(|s| Instant::now() + Duration::from_secs(s)),
        };
        assert_eq!(answer("ok", None).ready().unwrap()["status"], "ok");
        // A login that failed is asked about again at once: the user may just have signed in.
        assert_eq!(answer("denied", None).ready(), None);
        let waiting = answer("ok", Some(60)).ready().unwrap();
        assert_eq!(waiting, json!({"status":"rate_limited","windows":[1]}));
    }

    #[test]
    fn a_missing_plan_is_not_a_denied_login() {
        let body = json!({"type":"error","error":{"type":"EntitlementError"}});
        assert_eq!(refusal(403, &body), Some("no_plan"));
        assert_eq!(refusal(403, &json!({})), Some("denied"));
        assert_eq!(refusal(401, &body), Some("denied"));
        assert_eq!(refusal(500, &body), None);
    }

    #[test]
    fn codebuddy_credits_add_up_every_package() {
        let row = codebuddy_credits(&json!({"code":0,"data":{"Packages":[
            {"CycleTotalCapacity":"100","CycleRemainCapacity":"100"},
            {"CycleTotalCapacity":"300","CycleRemainCapacity":"200.5"}]}}))
        .unwrap();
        assert_eq!(row["left"], 300.5);
        assert_eq!(row["total"], 400.);
        assert_eq!(row["used"], 24.875);
        assert_eq!(codebuddy_credits(&json!({"data":{"Packages":[]}})), None);
        assert_eq!(codebuddy_credits(&json!({"code":401})), None);
    }

    #[test]
    fn codebuddy_token_only_goes_to_its_own_sites() {
        let host = |domain: &str| codebuddy_host(&json!({"auth":{"domain":domain}}));
        assert_eq!(host("www.codebuddy.cn"), Some("www.codebuddy.cn"));
        assert_eq!(host("www.codebuddy.cn.example.com"), None);
        assert_eq!(host(""), None);
    }
}

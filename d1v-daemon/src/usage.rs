//! Credentials and raw provider responses never cross the daemon boundary.
use crate::local_agents::{AGENTS, accounts, active, binary, config, read};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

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

fn credentials(id: &str, home: &Path) -> Vec<Login> {
    if id == "opencode" {
        return go_credentials(home);
    }
    credential(id, home).map(Login::from).into_iter().collect()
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

fn credential(id: &str, home: &Path) -> Option<String> {
    match id {
        "codex" => token(&read(config(id).join("auth.json"))["tokens"]["access_token"]),
        "claude" => {
            let auth = read(config(id).join(".credentials.json"));
            let key = token(&auth["claudeAiOauth"]["accessToken"]).or_else(|| {
                if active(id) == "default" {
                    env("CLAUDE_CODE_OAUTH_TOKEN")
                } else {
                    None
                }
            });
            #[cfg(target_os = "macos")]
            if active(id) == "default"
                && key.is_none()
                && std::env::var_os("CLAUDE_CONFIG_DIR").is_none()
            {
                let out = std::process::Command::new("/usr/bin/security")
                    .args([
                        "find-generic-password",
                        "-s",
                        "Claude Code-credentials",
                        "-w",
                    ])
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

fn windows(id: &str, v: &Value) -> Vec<Value> {
    let mut rows = vec![];
    let mut add = |label: &str, n: Option<f64>| {
        if let Some(used) = n.filter(|n| (0.0..=100.0).contains(n)) {
            rows.push(json!({"label":label,"used":used}));
        }
    };
    match id {
        "codex" => {
            for (key, label) in [("primary_window", "5h"), ("secondary_window", "7d")] {
                let w = &v["rate_limit"][key];
                let label = match w["limit_window_seconds"].as_u64() {
                    Some(604800) => "7d".into(),
                    Some(s) => format!("{}h", s / 3600),
                    None => label.into(),
                };
                add(&label, w["used_percent"].as_f64());
            }
        }
        "claude" => {
            for (key, label) in [("five_hour", "5h"), ("seven_day", "7d")] {
                add(label, v[key]["utilization"].as_f64());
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
        ),
        _ => {
            for (keys, label) in [
                (["rolling", "five_hour", "session"], "5h"),
                (["weekly", "seven_day", "week"], "7d"),
                (["monthly", "month", "thirty_day"], "30d"),
            ] {
                let data = v.get("usage").unwrap_or(v);
                add(
                    label,
                    keys.iter().find_map(|k| {
                        let w = &data[k];
                        w["used_percent"]
                            .as_f64()
                            .or_else(|| w["percent"].as_f64())
                            .or_else(|| w["utilization"].as_f64())
                            .or_else(|| Some(100. * w["used"].as_f64()? / w["limit"].as_f64()?))
                    }),
                );
            }
        }
    }
    rows
}

async fn fetch(id: &'static str, name: &str) -> Value {
    let mut row = json!({"id":id,"name":name,"status":"unavailable","windows":[],"account":active(id),"accounts":accounts(id)});
    if id == "copilot"
        && let Some(bin) = binary(id)
        && let Some(data) = crate::acp::copilot_info(&bin, "account.getQuota").await
    {
        let items = windows(id, &data);
        if !items.is_empty() {
            row["windows"] = json!(items);
            row["status"] = json!("ok");
        }
        return row;
    }
    let Ok(Ok(Some(logins))) = tokio::time::timeout(
        Duration::from_secs(4),
        tokio::task::spawn_blocking(move || {
            Some(credentials(id, &d1v_core::home_dir()?)).filter(|l| !l.is_empty())
        }),
    )
    .await
    else {
        row["status"] = json!(if binary(id).is_some() {
            "no_credentials"
        } else {
            "not_installed"
        });
        return row;
    };
    let Some(client) = client() else {
        return row;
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
        let body = response.json::<Value>().await.unwrap_or_default();
        if status == 200 {
            let data = windows(id, &body);
            if !data.is_empty() {
                row["windows"] = json!(data);
                row["status"] = json!("ok");
                return row;
            }
        }
        if let Some(reason) = refusal(status, &body) {
            row["status"] = json!(reason);
        }
    }
    row
}

/// OpenCode: the Go plan's limits when there is one, otherwise what it is signed in to; and in
/// both cases what it used here.
async fn opencode() -> Value {
    let mut row = fetch("opencode", AGENTS[3].1).await;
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

pub async fn list() -> Value {
    let (a, b, c, d, e) = tokio::join!(
        fetch("codex", AGENTS[0].1),
        fetch("claude", AGENTS[1].1),
        fetch("copilot", AGENTS[2].1),
        opencode(),
        codebuddy()
    );
    json!({"providers":[a, b, c, d, e]})
}

#[cfg(test)]
mod tests {
    use super::*;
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

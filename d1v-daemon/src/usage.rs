//! Credentials and raw provider responses never cross the daemon boundary.
use crate::local_agents::{AGENTS, accounts, active, binary, config, read};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

fn saved_go(dir: &Path) -> Option<String> {
    let db = Connection::open_with_flags(dir.join("opencode.db"), OpenFlags::SQLITE_OPEN_READ_ONLY)
        .ok()?;
    db.busy_timeout(Duration::from_millis(250)).ok()?;
    db.query_row(
        "SELECT json_extract(value,'$.key') FROM credential
         WHERE active=1 AND (integration_id IN ('opencode-go','opencode')
                         OR connector_id IN ('opencode-go','opencode'))
           AND json_valid(value) AND length(json_extract(value,'$.key'))>0
         ORDER BY (integration_id='opencode-go' OR connector_id='opencode-go') IS TRUE DESC,
                  time_updated DESC LIMIT 1",
        [],
        |row| row.get(0),
    )
    .ok()
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|s| !s.trim().is_empty())
}

fn token(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(String::from)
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
        _ => {
            let dir = env("XDG_DATA_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".local/share"))
                .join("opencode");
            env("D1V_OPENCODE_GO_KEY")
                .or_else(|| saved_go(&dir))
                .or_else(|| {
                    let auth = read(dir.join("auth.json"));
                    token(&auth["opencode-go"]["key"]).or_else(|| token(&auth["opencode"]["key"]))
                })
                .or_else(|| env("OPENCODE_API_KEY"))
        }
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
    let Ok(Ok(Some(key))) = tokio::time::timeout(
        Duration::from_secs(4),
        tokio::task::spawn_blocking(move || credential(id, &d1v_core::home_dir()?)),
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
    let Ok(client) = reqwest::Client::builder()
        .user_agent("D1V/1.0")
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(7))
        .build()
    else {
        return row;
    };
    let request = match id {
        "codex" => client.get("https://chatgpt.com/backend-api/wham/usage"),
        "claude" => client
            .get("https://api.anthropic.com/api/oauth/usage")
            .header("anthropic-beta", "oauth-2025-04-20"),
        "copilot" => client.get("https://api.github.com/copilot_internal/user"),
        _ => client.get("https://opencode.ai/zen/go/v1/usage"),
    };
    if let Ok(response) = request.bearer_auth(key).send().await {
        match response.status().as_u16() {
            401 | 403 => row["status"] = json!("denied"),
            200 => {
                if let Ok(v) = response.json::<Value>().await {
                    let data = windows(id, &v);
                    if !data.is_empty() {
                        row["windows"] = json!(data);
                        row["status"] = json!("ok");
                    }
                }
            }
            _ => {}
        }
    }
    row
}

pub async fn list() -> Value {
    let (a, b, c, d) = tokio::join!(
        fetch("codex", AGENTS[0].1),
        fetch("claude", AGENTS[1].1),
        fetch("copilot", AGENTS[2].1),
        fetch("opencode", "OpenCode Go")
    );
    let mut providers = vec![a, b, c, d];
    if binary("codebuddy").is_some() {
        providers.push(json!({
            "id": "codebuddy", "name": "CodeBuddy · WorkBuddy",
            "status": "unavailable", "windows": [],
            "account": "default", "accounts": ["default"]
        }));
    }
    json!({"providers":providers})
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
        assert_eq!(saved_go(dir.path()), None);
        let db = Connection::open(dir.path().join("opencode.db")).unwrap();
        db.execute_batch(r#"
            CREATE TABLE credential(integration_id TEXT,connector_id TEXT,active INT,value TEXT,time_updated INT);
            INSERT INTO credential VALUES ('opencode-go',NULL,0,'{"key":"inactive"}',4),
                ('opencode',NULL,1,'{"key":"zen"}',3),
                ('opencode-go',NULL,1,'{"key":"go"}',1);"#).unwrap();
        assert_eq!(saved_go(dir.path()).as_deref(), Some("go"));
    }
}

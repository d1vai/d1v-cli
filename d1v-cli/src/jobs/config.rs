//! `d1v.json`: declarative crons synced with `d1v cron sync` (`PUT /v1/crons`).

use std::collections::BTreeSet;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::JobsError;

/// One entry of `d1v.json` `crons`, also the item shape of the `PUT /v1/crons` body.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CronSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct ConfigFile {
    crons: Option<Vec<Value>>,
}

/// Reads and validates `d1v.json`.
pub fn load(path: &Path) -> Result<Vec<CronSpec>, JobsError> {
    let content = std::fs::read_to_string(path).map_err(|err| {
        JobsError::Validation(vec![format!("cannot read {}: {err}", path.display())])
    })?;
    parse(&content)
}

/// Parses `{ "crons": [...] }` and validates every entry; reports all problems at once.
pub fn parse(content: &str) -> Result<Vec<CronSpec>, JobsError> {
    let file: ConfigFile = serde_json::from_str(content)
        .map_err(|err| JobsError::Validation(vec![format!("d1v.json is not valid JSON: {err}")]))?;
    let Some(entries) = file.crons else {
        return Err(JobsError::Validation(vec![
            "d1v.json has no \"crons\" array".to_string(),
        ]));
    };

    let mut errors = Vec::new();
    let mut specs = Vec::new();
    for (index, entry) in entries.into_iter().enumerate() {
        match serde_json::from_value::<CronSpec>(entry) {
            Ok(spec) => {
                errors.extend(
                    validate(&spec)
                        .into_iter()
                        .map(|error| format!("crons[{index}]: {error}")),
                );
                specs.push(spec);
            }
            Err(err) => errors.push(format!("crons[{index}]: {err}")),
        }
    }

    let mut names = BTreeSet::new();
    for spec in &specs {
        if let Some(name) = spec.name.as_deref()
            && !names.insert(name)
        {
            errors.push(format!("duplicate cron name {name:?}"));
        }
    }

    if errors.is_empty() {
        Ok(specs)
    } else {
        Err(JobsError::Validation(errors))
    }
}

fn present(value: &Option<String>) -> Option<&str> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// Local checks done before calling the API. The Worker still validates schedules fully.
pub fn validate(spec: &CronSpec) -> Vec<String> {
    let mut errors = Vec::new();
    if present(&spec.name).is_none() {
        errors.push("missing \"name\"".to_string());
    }
    match present(&spec.path) {
        None => errors.push("missing \"path\"".to_string()),
        Some(path) if !path.starts_with('/') => {
            errors.push(format!("\"path\" must start with / (got {path:?})"));
        }
        Some(_) => {}
    }
    match present(&spec.schedule) {
        None => errors.push("missing \"schedule\"".to_string()),
        Some(schedule) if !schedule_looks_valid(schedule) => errors.push(format!(
            "\"schedule\" {schedule:?} is not a 5-field cron expression, @hourly/@daily/@weekly/@monthly, or \"every 5m\""
        )),
        Some(_) => {}
    }
    if let Some(target) = present(&spec.target)
        && !matches!(target, "production" | "development")
    {
        errors.push(format!(
            "\"target\" must be production or development (got {target:?})"
        ));
    }
    if let Some(method) = present(&spec.method)
        && !matches!(method.to_ascii_uppercase().as_str(), "GET" | "POST")
    {
        errors.push(format!("\"method\" must be GET or POST (got {method:?})"));
    }
    errors
}

/// Shape check of the schedule syntaxes the Worker accepts (CONTRACT §3).
pub fn schedule_looks_valid(schedule: &str) -> bool {
    let schedule = schedule.trim();
    if matches!(schedule, "@hourly" | "@daily" | "@weekly" | "@monthly") {
        return true;
    }
    if let Some(rest) = schedule.strip_prefix("every ") {
        return super::parse_duration_secs(rest).is_ok_and(|secs| secs > 0);
    }
    let fields: Vec<&str> = schedule.split_whitespace().collect();
    fields.len() == 5
        && fields.iter().all(|field| {
            field
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '*' | ',' | '-' | '/'))
        })
}

/// What `PUT /v1/crons` would change, computed from `GET /v1/crons` (for `--dry-run`).
#[derive(Debug, Default, Serialize, PartialEq)]
pub struct SyncPlan {
    pub create: Vec<String>,
    pub update: Vec<String>,
    pub delete: Vec<String>,
    pub unchanged: Vec<String>,
}

/// Mirrors the Worker: only `source: "config"` crons are managed; match by name, then by path.
pub fn plan(specs: &[CronSpec], remote: &[Value]) -> SyncPlan {
    let managed: Vec<&Value> = remote
        .iter()
        .filter(|cron| cron.get("source").and_then(Value::as_str) == Some("config"))
        .collect();
    let mut matched = BTreeSet::new();
    let mut result = SyncPlan::default();
    let text = |cron: &Value, key: &str| cron.get(key).and_then(Value::as_str).map(str::to_string);

    for spec in specs {
        let name = spec.name.clone().unwrap_or_default();
        let found = managed
            .iter()
            .position(|cron| text(cron, "name").as_deref() == Some(name.as_str()))
            .or_else(|| {
                managed
                    .iter()
                    .position(|cron| text(cron, "path").as_deref() == spec.path.as_deref())
            })
            .filter(|index| !matched.contains(index));
        let Some(index) = found else {
            result.create.push(name);
            continue;
        };
        matched.insert(index);
        if differs(spec, managed[index]) {
            result.update.push(name);
        } else {
            result.unchanged.push(name);
        }
    }

    for (index, cron) in managed.iter().enumerate() {
        if !matched.contains(&index) {
            result
                .delete
                .push(text(cron, "name").unwrap_or_else(|| text(cron, "id").unwrap_or_default()));
        }
    }
    result
}

fn differs(spec: &CronSpec, cron: &Value) -> bool {
    let remote = |key: &str| cron.get(key).and_then(Value::as_str).unwrap_or_default();
    let or = |value: &Option<String>, default: &str| {
        value.clone().unwrap_or_else(|| default.to_string())
    };
    spec.name.as_deref().unwrap_or_default() != remote("name")
        || spec.path.as_deref().unwrap_or_default() != remote("path")
        || spec.schedule.as_deref().unwrap_or_default() != remote("schedule")
        || or(&spec.timezone, "UTC") != remote("timezone")
        || or(&spec.target, "production") != remote("target")
        || or(&spec.method, "POST").to_ascii_uppercase() != remote("method")
        || spec.retry.unwrap_or(false)
            != cron.get("retry").and_then(Value::as_bool).unwrap_or(false)
        || spec.body.clone().unwrap_or(Value::Null)
            != cron.get("body").cloned().unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_contract_example() {
        let specs = parse(
            r#"{
              "crons": [
                { "name": "cleanup", "path": "/api/cron/cleanup", "schedule": "*/5 * * * *" },
                { "name": "digest", "path": "/api/cron/digest", "schedule": "0 9 * * 1", "timezone": "Asia/Shanghai" }
              ],
              "other": "ignored"
            }"#,
        )
        .unwrap();
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[1].timezone.as_deref(), Some("Asia/Shanghai"));
        // Optional fields stay out of the PUT body.
        assert_eq!(
            serde_json::to_value(&specs[0]).unwrap(),
            json!({"name": "cleanup", "path": "/api/cron/cleanup", "schedule": "*/5 * * * *"})
        );
    }

    #[test]
    fn reports_every_problem() {
        let err = parse(
            r#"{"crons": [
                {"path": "api/x", "schedule": "*/5 * * * *"},
                {"name": "a", "path": "/a"},
                {"name": "b", "path": "/b", "schedule": "every 5m", "target": "staging", "method": "PUT"},
                {"name": "b", "path": "/c", "schedule": "@daily"},
                {"name": "c", "path": "/c", "schedule": "* * *"},
                {"name": "d", "path": "/d", "schedule": "@daily", "scheduel": "typo"}
            ]}"#,
        )
        .unwrap_err();
        let JobsError::Validation(errors) = err else {
            panic!("expected validation error");
        };
        let all = errors.join("\n");
        assert!(all.contains("crons[0]: missing \"name\""), "{all}");
        assert!(
            all.contains("crons[0]: \"path\" must start with /"),
            "{all}"
        );
        assert!(all.contains("crons[1]: missing \"schedule\""), "{all}");
        assert!(all.contains("crons[2]: \"target\""), "{all}");
        assert!(all.contains("crons[2]: \"method\""), "{all}");
        assert!(all.contains("duplicate cron name \"b\""), "{all}");
        assert!(all.contains("crons[4]: \"schedule\""), "{all}");
        assert!(all.contains("crons[5]: unknown field `scheduel`"), "{all}");
    }

    #[test]
    fn requires_crons_array() {
        assert!(matches!(parse("{}"), Err(JobsError::Validation(_))));
        assert!(matches!(parse("not json"), Err(JobsError::Validation(_))));
        assert_eq!(parse(r#"{"crons": []}"#).unwrap(), vec![]);
    }

    #[test]
    fn schedule_shapes() {
        for ok in [
            "*/5 * * * *",
            "0 9 * * 1-5",
            "0,30 8-18/2 * * MON",
            "@hourly",
            "every 2h",
        ] {
            assert!(schedule_looks_valid(ok), "{ok}");
        }
        for bad in [
            "",
            "* * * *",
            "@yearly",
            "every",
            "every 0m",
            "0 9 * * 1 extra",
        ] {
            assert!(!schedule_looks_valid(bad), "{bad}");
        }
    }

    #[test]
    fn sync_plan_matches_by_name_then_path() {
        let specs = parse(
            r#"{"crons": [
                {"name": "cleanup", "path": "/api/cron/cleanup", "schedule": "*/5 * * * *"},
                {"name": "digest", "path": "/api/cron/digest", "schedule": "0 9 * * 1"},
                {"name": "renamed", "path": "/api/cron/old", "schedule": "@daily"},
                {"name": "new", "path": "/api/cron/new", "schedule": "@hourly"}
            ]}"#,
        )
        .unwrap();
        let base = |name: &str, path: &str, schedule: &str, source: &str| {
            json!({"id": format!("cron_{name}"), "name": name, "path": path, "schedule": schedule,
                   "timezone": "UTC", "target": "production", "method": "POST", "retry": false,
                   "body": null, "source": source})
        };
        let remote = vec![
            base("cleanup", "/api/cron/cleanup", "*/5 * * * *", "config"),
            base("digest", "/api/cron/digest", "0 8 * * 1", "config"),
            base("old", "/api/cron/old", "@daily", "config"),
            base("gone", "/api/cron/gone", "@daily", "config"),
            base("manual", "/api/cron/manual", "@daily", "dashboard"),
        ];
        assert_eq!(
            plan(&specs, &remote),
            SyncPlan {
                create: vec!["new".into()],
                update: vec!["digest".into(), "renamed".into()],
                delete: vec!["gone".into()],
                unchanged: vec!["cleanup".into()],
            }
        );
    }
}

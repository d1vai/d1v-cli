//! Which model endpoint a session talks to.
//!
//! Order: the session's provider profile, then the D1V project the directory is bound
//! to (its `D1V_PAI_API_KEY` in `.env`), then the global default profile. Resolved on
//! every request, so an edited profile or key applies to the next step.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use d1v_agent::{OpenAiClient, OpenAiOptions};
use d1v_core::{CoreError, LlmClient, ModelResolver, ResolvedModel, Result};
use d1v_proto::SessionInfo;
use serde::{Deserialize, Serialize};

pub const PAI_BASE_URL: &str = "https://pai.d1v.ai/v1";
pub const PAI_KEY_ENV: &str = "D1V_PAI_API_KEY";
pub const PAI_BASE_URL_ENV: &str = "D1V_PAI_BASE_URL";

/// A third-party endpoint the user added, in the spirit of cc-switch.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub base_url: String,
    /// Only `openai_chat` is implemented.
    #[serde(default = "default_protocol")]
    pub protocol: String,
    /// The key itself. The file is 0600; moving keys to the keychain is planned.
    #[serde(default)]
    pub api_key: String,
    /// Environment variable to read the key from when `api_key` is empty.
    #[serde(default)]
    pub api_key_env: String,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default = "default_context_window")]
    pub context_window: u32,
    #[serde(default = "default_max_output")]
    pub max_output_tokens: u32,
    /// Send `reasoning_content` back on replayed turns (DeepSeek-style thinking models).
    #[serde(default)]
    pub replay_reasoning: bool,
}

fn default_protocol() -> String {
    "openai_chat".into()
}

fn default_context_window() -> u32 {
    128_000
}

fn default_max_output() -> u32 {
    8_192
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ProvidersFile {
    /// Profile used when a directory has no PAI key.
    #[serde(default)]
    pub default: Option<String>,
    #[serde(default)]
    pub profiles: Vec<Profile>,
}

/// Base URL, key, and whether reasoning is replayed.
type ClientKey = (String, String, bool);

pub struct Models {
    file: PathBuf,
    /// Model for PAI sessions that do not name one.
    pai_default_model: String,
    clients: Mutex<HashMap<ClientKey, Arc<dyn LlmClient>>>,
}

impl Models {
    pub fn new(file: PathBuf, pai_default_model: String) -> Arc<Self> {
        Arc::new(Self {
            file,
            pai_default_model,
            clients: Mutex::default(),
        })
    }

    pub fn load(&self) -> ProvidersFile {
        std::fs::read_to_string(&self.file)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    fn client(&self, base_url: &str, key: &str, replay_reasoning: bool) -> Arc<dyn LlmClient> {
        let cache_key = (base_url.to_string(), key.to_string(), replay_reasoning);
        let mut clients = self.clients.lock().unwrap();
        clients
            .entry(cache_key)
            .or_insert_with(|| {
                let options = OpenAiOptions {
                    replay_reasoning,
                    ..OpenAiOptions::default()
                };
                Arc::new(OpenAiClient::new(base_url, key, options))
            })
            .clone()
    }

    fn resolve_profile(&self, profile: &Profile, session: &SessionInfo) -> Result<ResolvedModel> {
        if profile.protocol != "openai_chat" {
            return Err(CoreError::Unavailable(format!(
                "profile {} uses protocol {}, which is not supported yet",
                profile.name, profile.protocol
            )));
        }
        let key = if !profile.api_key.is_empty() {
            profile.api_key.clone()
        } else {
            std::env::var(&profile.api_key_env).unwrap_or_default()
        };
        let model = if !session.model.is_empty() {
            session.model.clone()
        } else {
            profile.models.first().cloned().ok_or_else(|| {
                CoreError::Unavailable(format!("profile {} lists no model", profile.name))
            })?
        };
        Ok(ResolvedModel {
            client: self.client(&profile.base_url, &key, profile.replay_reasoning),
            model,
            context_window: profile.context_window,
            max_output_tokens: profile.max_output_tokens,
            profile: profile.name.clone(),
        })
    }
}

#[async_trait]
impl ModelResolver for Models {
    async fn resolve(&self, session: &SessionInfo) -> Result<ResolvedModel> {
        let file = self.load();
        if let Some(id) = &session.provider {
            let profile = file
                .profiles
                .iter()
                .find(|profile| &profile.id == id)
                .ok_or_else(|| CoreError::NotFound(format!("provider profile {id}")))?;
            return self.resolve_profile(profile, session);
        }
        let env = project_env(Path::new(&session.cwd));
        if let Some(key) = env.get(PAI_KEY_ENV).filter(|key| !key.is_empty()) {
            let base_url = env
                .get(PAI_BASE_URL_ENV)
                .filter(|url| !url.is_empty())
                .cloned()
                .unwrap_or_else(|| PAI_BASE_URL.to_string());
            let model = if session.model.is_empty() {
                self.pai_default_model.clone()
            } else {
                session.model.clone()
            };
            return Ok(ResolvedModel {
                client: self.client(&base_url, key, false),
                model,
                context_window: default_context_window(),
                max_output_tokens: default_max_output(),
                profile: "PAI".into(),
            });
        }
        if let Some(profile) = file
            .default
            .as_ref()
            .and_then(|id| file.profiles.iter().find(|p| &p.id == id))
        {
            return self.resolve_profile(profile, session);
        }
        Err(CoreError::Unavailable(
            "no model is configured for this directory: create a project environment \
             (a D1V_PAI_API_KEY in .env) or choose a provider profile"
                .into(),
        ))
    }
}

/// Variables of the nearest `.env`, looking from `cwd` up to the repository root.
pub fn project_env(cwd: &Path) -> HashMap<String, String> {
    let mut dir = Some(cwd);
    while let Some(current) = dir {
        if let Ok(text) = std::fs::read_to_string(current.join(".env")) {
            let env = parse_env(&text);
            if env.contains_key(PAI_KEY_ENV) {
                return env;
            }
        }
        if current.join(".git").exists() {
            break;
        }
        dir = current.parent();
    }
    HashMap::new()
}

/// `KEY=value` lines; `export` prefixes, quotes and comments are handled, nothing else.
pub fn parse_env(text: &str) -> HashMap<String, String> {
    let mut env = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        let line = line.strip_prefix("export ").unwrap_or(line);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        let value = if (value.starts_with('"') && value.ends_with('"') && value.len() >= 2)
            || (value.starts_with('\'') && value.ends_with('\'') && value.len() >= 2)
        {
            &value[1..value.len() - 1]
        } else {
            value.split(" #").next().unwrap_or(value).trim()
        };
        env.insert(key.trim().to_string(), value.to_string());
    }
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_env_lines() {
        let env = parse_env("# c\nexport A=1\nB=\"two words\"\nC='x' \nD=plain # note\nbad\n");
        assert_eq!(env["A"], "1");
        assert_eq!(env["B"], "two words");
        assert_eq!(env["C"], "x");
        assert_eq!(env["D"], "plain");
        assert_eq!(env.len(), 4);
    }

    #[test]
    fn finds_the_pai_key_up_to_the_repository_root() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".git")).unwrap();
        std::fs::create_dir_all(root.path().join("a/b")).unwrap();
        std::fs::write(root.path().join(".env"), "D1V_PAI_API_KEY=k1\n").unwrap();
        assert_eq!(project_env(&root.path().join("a/b"))[PAI_KEY_ENV], "k1");
        let outside = tempfile::tempdir().unwrap();
        assert!(project_env(outside.path()).is_empty());
    }
}

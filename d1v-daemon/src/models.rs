//! Which model endpoint a session talks to.
//!
//! Order: the session's provider profile, then the D1V project the directory is bound
//! to (its `D1V_PAI_API_KEY` in `.env`), then the global default profile. Resolved on
//! every request, so an edited profile or key applies to the next step.
//!
//! The wire protocol (Chat Completions, Responses, Anthropic Messages) comes from the
//! profile, or with `auto` from the base URL and model id ([`select_protocol`]).

use std::{
    collections::{HashMap, HashSet},
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use d1v_agent::{
    AnthropicAuth, AnthropicClient, AnthropicOptions, OpenAiClient, OpenAiOptions, ResponsesClient,
    ResponsesOptions,
    catalog::{CatalogApi, list_models},
    supports_effort,
};
use d1v_core::{
    CancellationToken, ChatRequest, ChatResponse, CoreError, LlmClient, LlmError, ModelResolver,
    ResolvedModel, Result,
};
use d1v_proto::{
    DefaultModel, ModelEntry, ModelProtocol, ModelsListResult, ProviderKind, ProviderModels,
    SessionInfo, StreamChannel,
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::UnboundedSender;

pub const PAI_BASE_URL: &str = "https://pai.d1v.ai/v1";
pub const PAI_KEY_ENV: &str = "D1V_PAI_API_KEY";
pub const PAI_BASE_URL_ENV: &str = "D1V_PAI_BASE_URL";

/// How long a `GET {base}/models` may take.
pub const CATALOG_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a fetched model list is reused.
pub const CATALOG_TTL: Duration = Duration::from_secs(10 * 60);

/// Offered when an endpoint's model list cannot be fetched. Not verified against what
/// PAI serves at any moment; the endpoint's own list wins whenever it answers.
pub const BUILTIN_MODELS: &[&str] = &[
    "kimi-k2.6",
    "gpt-5",
    "gpt-5-mini",
    "claude-sonnet-4-6",
    "deepseek-chat",
    "glm-4.6",
];

/// A fetched list per (base URL, hash of the key, API).
type CatalogKey = (String, u64, CatalogApi);
type Catalog = Mutex<HashMap<CatalogKey, (Instant, Vec<ModelEntry>)>>;

/// A third-party endpoint the user added, in the spirit of cc-switch.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub base_url: String,
    /// Wire protocol; `auto` (the default) picks one per model ([`select_protocol`]).
    #[serde(default)]
    pub protocol: Protocol,
    /// How an Anthropic-protocol key is sent: `x-api-key` (default) or `bearer`.
    #[serde(default)]
    pub auth: KeyHeader,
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

/// The protocol a profile asks for.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    /// OpenAI Chat Completions (`{base}/chat/completions`).
    #[serde(alias = "openai_chat", alias = "openai")]
    Chat,
    /// OpenAI Responses (`{base}/responses`).
    #[serde(alias = "openai_responses")]
    Responses,
    /// Anthropic Messages (`{base}/v1/messages`).
    Anthropic,
    /// Chosen from the base URL and model id; Responses falls back to Chat when the
    /// endpoint does not serve it.
    #[default]
    Auto,
}

/// A concrete wire protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Wire {
    Chat,
    Responses,
    Anthropic,
}

/// How an Anthropic key is sent.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum KeyHeader {
    #[default]
    #[serde(rename = "x-api-key", alias = "api_key")]
    ApiKey,
    #[serde(rename = "bearer")]
    Bearer,
}

/// The protocol to speak. An explicit choice wins. With `auto`: an Anthropic endpoint
/// (host `api.anthropic.com`, or a path ending in `/anthropic`) speaks Anthropic
/// Messages; models served through the Responses API (`gpt-5*` and later, `o3*`, `o4*`,
/// later o-series, `codex*`) speak Responses; everything else speaks Chat Completions.
pub fn select_protocol(protocol: Protocol, base_url: &str, model: &str) -> Wire {
    match protocol {
        Protocol::Chat => Wire::Chat,
        Protocol::Responses => Wire::Responses,
        Protocol::Anthropic => Wire::Anthropic,
        Protocol::Auto if is_anthropic_endpoint(base_url) => Wire::Anthropic,
        Protocol::Auto if is_responses_model(model) => Wire::Responses,
        Protocol::Auto => Wire::Chat,
    }
}

fn is_anthropic_endpoint(base_url: &str) -> bool {
    let rest = base_url
        .split_once("://")
        .map_or(base_url, |(_, rest)| rest);
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = host.split(':').next().unwrap_or(host).to_ascii_lowercase();
    let path = path.trim_end_matches('/').to_ascii_lowercase();
    host == "api.anthropic.com"
        || path == "anthropic"
        || path.ends_with("/anthropic")
        || path.ends_with("/anthropic/v1")
        || path == "anthropic/v1"
}

/// `gpt-5`, `gpt-5.1-codex`, `openai/gpt-5-mini`, `o3`, `o4-mini`, `codex-mini-latest`.
fn is_responses_model(model: &str) -> bool {
    let model = model.trim().to_ascii_lowercase();
    // A vendor prefix (`openai/gpt-5`) does not change the model.
    let model = model.rsplit('/').next().unwrap_or(&model);
    if model.starts_with("codex") {
        return true;
    }
    // A version number, then the end or a separator.
    let version = |rest: &str| -> Option<u32> {
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        let after = rest[digits.len()..].chars().next();
        if digits.is_empty() || after.is_some_and(|c| c.is_ascii_alphanumeric()) {
            return None;
        }
        digits.parse().ok()
    };
    if let Some(rest) = model.strip_prefix("gpt-") {
        return version(rest).is_some_and(|major| major >= 5);
    }
    if let Some(rest) = model.strip_prefix('o') {
        return version(rest).is_some_and(|major| major >= 3);
    }
    false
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

/// Which client a cache entry holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ClientKind {
    Chat {
        replay_reasoning: bool,
    },
    /// `fallback`: chosen by `auto`, so a refusal of `/responses` switches to Chat
    /// (with `replay_reasoning` as the profile sets it).
    Responses {
        fallback: bool,
        replay_reasoning: bool,
    },
    Anthropic {
        auth: KeyHeader,
    },
}

/// Base URL, key, and the client kind (protocol and its options).
type ClientKey = (String, String, ClientKind);

/// `(base URL, model)` pairs whose endpoint refused the Responses API.
type Refusals = Arc<Mutex<HashSet<(String, String)>>>;

pub struct Models {
    file: PathBuf,
    /// Model for PAI sessions that do not name one.
    pai_default_model: String,
    clients: Mutex<HashMap<ClientKey, Arc<dyn LlmClient>>>,
    /// Remembered for the life of the process.
    no_responses: Refusals,
    catalog: Catalog,
    catalog_ttl: Duration,
}

impl Models {
    pub fn new(file: PathBuf, pai_default_model: String) -> Arc<Self> {
        Arc::new(Self {
            file,
            pai_default_model,
            clients: Mutex::default(),
            no_responses: Arc::default(),
            catalog: Mutex::default(),
            catalog_ttl: CATALOG_TTL,
        })
    }

    /// Model for PAI sessions that do not name one.
    pub fn pai_default_model(&self) -> &str {
        &self.pai_default_model
    }

    pub fn load(&self) -> ProvidersFile {
        std::fs::read_to_string(&self.file)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    /// The client for one endpoint and protocol, cached per (base, key, kind).
    fn client(&self, base_url: &str, key: &str, kind: ClientKind) -> Arc<dyn LlmClient> {
        let cache_key = (base_url.to_string(), key.to_string(), kind);
        let mut clients = self.clients.lock().unwrap();
        clients
            .entry(cache_key)
            .or_insert_with(|| self.build_client(base_url, key, kind))
            .clone()
    }

    fn build_client(&self, base_url: &str, key: &str, kind: ClientKind) -> Arc<dyn LlmClient> {
        let chat = |replay_reasoning| {
            let options = OpenAiOptions {
                replay_reasoning,
                ..OpenAiOptions::default()
            };
            Arc::new(OpenAiClient::new(base_url, key, options)) as Arc<dyn LlmClient>
        };
        match kind {
            ClientKind::Chat { replay_reasoning } => chat(replay_reasoning),
            ClientKind::Responses {
                fallback,
                replay_reasoning,
            } => {
                let responses: Arc<dyn LlmClient> = Arc::new(ResponsesClient::new(
                    base_url,
                    key,
                    ResponsesOptions::default(),
                ));
                if !fallback {
                    return responses;
                }
                Arc::new(FallbackClient {
                    base_url: base_url.to_string(),
                    responses,
                    // Built here, not through the cache: its lock is held.
                    chat: chat(replay_reasoning),
                    refusals: self.no_responses.clone(),
                })
            }
            ClientKind::Anthropic { auth } => {
                let options = AnthropicOptions {
                    auth: match auth {
                        KeyHeader::ApiKey => AnthropicAuth::ApiKey,
                        KeyHeader::Bearer => AnthropicAuth::Bearer,
                    },
                    ..AnthropicOptions::default()
                };
                Arc::new(AnthropicClient::new(base_url, key, options))
            }
        }
    }

    /// The client kind for a model on an endpoint.
    fn kind(
        &self,
        protocol: Protocol,
        base_url: &str,
        model: &str,
        replay_reasoning: bool,
        auth: KeyHeader,
    ) -> ClientKind {
        match select_protocol(protocol, base_url, model) {
            Wire::Responses
                if protocol == Protocol::Auto
                    && self
                        .no_responses
                        .lock()
                        .unwrap()
                        .contains(&(base_url.to_string(), model.to_string())) =>
            {
                ClientKind::Chat { replay_reasoning }
            }
            Wire::Responses => ClientKind::Responses {
                fallback: protocol == Protocol::Auto,
                replay_reasoning,
            },
            Wire::Chat => ClientKind::Chat { replay_reasoning },
            Wire::Anthropic => ClientKind::Anthropic { auth },
        }
    }

    fn resolve_profile(&self, profile: &Profile, session: &SessionInfo) -> Result<ResolvedModel> {
        let key = profile.key();
        let model = if !session.model.is_empty() {
            session.model.clone()
        } else {
            profile.models.first().cloned().ok_or_else(|| {
                CoreError::Unavailable(format!("profile {} lists no model", profile.name))
            })?
        };
        let kind = self.kind(
            profile.protocol,
            &profile.base_url,
            &model,
            profile.replay_reasoning,
            profile.auth,
        );
        Ok(ResolvedModel {
            client: self.client(&profile.base_url, &key, kind),
            model,
            context_window: profile.context_window,
            max_output_tokens: profile.max_output_tokens,
            profile: profile.name.clone(),
        })
    }
}

fn entry(id: &str, name: Option<String>) -> ModelEntry {
    ModelEntry {
        id: id.to_string(),
        name,
        supports_effort: supports_effort(id),
    }
}

fn builtin_models(first: &str) -> Vec<ModelEntry> {
    let mut ids: Vec<&str> = Vec::with_capacity(BUILTIN_MODELS.len() + 1);
    if !first.is_empty() {
        ids.push(first);
    }
    ids.extend(BUILTIN_MODELS.iter().filter(|id| **id != first));
    ids.into_iter().map(|id| entry(id, None)).collect()
}

/// A stable fingerprint of a key, so the cache never holds the key itself.
fn key_hash(key: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut hasher);
    hasher.finish()
}

fn model_protocol(wire: Wire) -> ModelProtocol {
    match wire {
        Wire::Chat => ModelProtocol::Chat,
        Wire::Responses => ModelProtocol::Responses,
        Wire::Anthropic => ModelProtocol::Anthropic,
    }
}

impl Profile {
    /// The key: `api_key`, else the variable `api_key_env` names.
    fn key(&self) -> String {
        if !self.api_key.is_empty() {
            self.api_key.clone()
        } else if !self.api_key_env.is_empty() {
            std::env::var(&self.api_key_env).unwrap_or_default()
        } else {
            String::new()
        }
    }
}

impl Models {
    /// The model list of an endpoint, from the cache when fresh. A failed or empty
    /// answer gives the built-in list and is not cached.
    pub async fn catalog(
        &self,
        base_url: &str,
        key: &str,
        api: CatalogApi,
        first: &str,
    ) -> Vec<ModelEntry> {
        let cache_key = (base_url.to_string(), key_hash(key), api);
        if let Some((at, models)) = self.catalog.lock().unwrap().get(&cache_key)
            && at.elapsed() < self.catalog_ttl
        {
            return models.clone();
        }
        match list_models(base_url, key, api, CATALOG_TIMEOUT).await {
            Ok(listed) if !listed.is_empty() => {
                let models: Vec<ModelEntry> = listed
                    .into_iter()
                    .map(|model| entry(&model.id, model.name))
                    .collect();
                self.catalog
                    .lock()
                    .unwrap()
                    .insert(cache_key, (Instant::now(), models.clone()));
                models
            }
            Ok(_) => builtin_models(first),
            Err(error) => {
                // The key is never part of the message.
                tracing::debug!(base_url, %error, "could not list the endpoint's models");
                builtin_models(first)
            }
        }
    }

    /// Providers and their models for the app's picker; see `models.list`.
    pub async fn list(self: &Arc<Self>, cwd: Option<&str>) -> ModelsListResult {
        let file = self.load();
        let mut jobs = tokio::task::JoinSet::new();

        // The project's PAI key.
        let env = cwd
            .map(|cwd| project_env(Path::new(cwd)))
            .unwrap_or_default();
        let pai_key = env.get(PAI_KEY_ENV).filter(|key| !key.is_empty()).cloned();
        let pai_base = env
            .get(PAI_BASE_URL_ENV)
            .filter(|url| !url.is_empty())
            .cloned()
            .unwrap_or_else(|| PAI_BASE_URL.to_string());
        let pai = ProviderModels {
            id: None,
            name: "PAI".into(),
            kind: ProviderKind::Pai,
            available: pai_key.is_some(),
            reason: match (cwd, &pai_key) {
                (_, Some(_)) => None,
                (None, None) => Some("No folder is selected.".into()),
                (Some(_), None) => Some(format!(
                    "This folder has no {PAI_KEY_ENV} in its .env. Create or connect a \
                     D1V project environment to use PAI."
                )),
            },
            protocol: model_protocol(select_protocol(
                Protocol::Auto,
                &pai_base,
                &self.pai_default_model,
            )),
            models: Vec::new(),
        };
        let pai_available = pai.available;
        let me = self.clone();
        jobs.spawn(async move {
            let mut pai = pai;
            pai.models = match pai_key {
                Some(key) => {
                    me.catalog(&pai_base, &key, CatalogApi::OpenAi, &me.pai_default_model)
                        .await
                }
                None => builtin_models(&me.pai_default_model),
            };
            (0usize, pai)
        });

        for (index, profile) in file.profiles.iter().cloned().enumerate() {
            let me = self.clone();
            jobs.spawn(async move {
                let key = profile.key();
                let missing_env = key.is_empty() && !profile.api_key_env.is_empty();
                let first = profile.models.first().cloned().unwrap_or_default();
                let wire = select_protocol(profile.protocol, &profile.base_url, &first);
                let models = if !profile.models.is_empty() {
                    profile.models.iter().map(|id| entry(id, None)).collect()
                } else if missing_env {
                    builtin_models("")
                } else {
                    let api = match wire {
                        Wire::Anthropic => CatalogApi::Anthropic {
                            bearer: profile.auth == KeyHeader::Bearer,
                        },
                        _ => CatalogApi::OpenAi,
                    };
                    me.catalog(&profile.base_url, &key, api, "").await
                };
                let entry = ProviderModels {
                    id: Some(profile.id.clone()),
                    name: profile.name.clone(),
                    kind: ProviderKind::Profile,
                    available: !missing_env,
                    reason: missing_env.then(|| {
                        format!(
                            "The environment variable {} holding its key is not set.",
                            profile.api_key_env
                        )
                    }),
                    protocol: model_protocol(wire),
                    models,
                };
                (index + 1, entry)
            });
        }

        let mut providers: Vec<(usize, ProviderModels)> = jobs.join_all().await;
        providers.sort_by_key(|(index, _)| *index);
        let providers: Vec<ProviderModels> =
            providers.into_iter().map(|(_, entry)| entry).collect();

        // The same order the resolver uses for a session that names nothing.
        let default_profile = file
            .default
            .as_ref()
            .and_then(|id| providers.iter().find(|p| p.id.as_ref() == Some(id)));
        let default = match default_profile {
            Some(profile) if !pai_available => DefaultModel {
                provider: profile.id.clone(),
                model: profile
                    .models
                    .first()
                    .map(|model| model.id.clone())
                    .unwrap_or_default(),
            },
            _ => DefaultModel {
                provider: None,
                model: self.pai_default_model.clone(),
            },
        };
        ModelsListResult { providers, default }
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
            let kind = self.kind(Protocol::Auto, &base_url, &model, false, KeyHeader::ApiKey);
            return Ok(ResolvedModel {
                client: self.client(&base_url, key, kind),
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

/// A Responses client chosen by `auto`: when the endpoint answers that it does not
/// serve `/responses` for a model, the request goes again over Chat Completions, and
/// later requests for that (base URL, model) go there directly.
struct FallbackClient {
    base_url: String,
    responses: Arc<dyn LlmClient>,
    chat: Arc<dyn LlmClient>,
    refusals: Refusals,
}

#[async_trait]
impl LlmClient for FallbackClient {
    async fn chat(
        &self,
        request: ChatRequest,
        deltas: UnboundedSender<(StreamChannel, String)>,
        cancel: CancellationToken,
    ) -> std::result::Result<ChatResponse, LlmError> {
        let pair = (self.base_url.clone(), request.model.clone());
        if self.refusals.lock().unwrap().contains(&pair) {
            return self.chat.chat(request, deltas, cancel).await;
        }
        match self
            .responses
            .chat(request.clone(), deltas.clone(), cancel.clone())
            .await
        {
            Err(error) if responses_unsupported(&error) => {
                tracing::info!(
                    base_url = %self.base_url,
                    model = %request.model,
                    %error,
                    "the endpoint does not serve the Responses API; using Chat Completions"
                );
                self.refusals.lock().unwrap().insert(pair);
                self.chat.chat(request, deltas, cancel).await
            }
            other => other,
        }
    }
}

/// A reply saying the endpoint has no Responses API (for this model). Such errors come
/// before any output, so nothing was streamed yet.
pub fn responses_unsupported(error: &LlmError) -> bool {
    match error {
        LlmError::Http {
            status: 404 | 405 | 501,
            ..
        } => true,
        LlmError::Http { status: 400, body } => {
            let body = body.to_ascii_lowercase();
            [
                "unsupported",
                "not supported",
                "not implemented",
                "invalid url",
                "unknown url",
                "unknown endpoint",
                "no route",
                "not found",
            ]
            .iter()
            .any(|needle| body.contains(needle))
        }
        _ => false,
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
    #[test]
    fn protocol_selection_table() {
        use Protocol::*;
        let cases = [
            // Explicit choices win over everything.
            (Chat, "https://api.anthropic.com", "gpt-5", Wire::Chat),
            (Responses, "https://x.test/v1", "kimi-k2", Wire::Responses),
            (Anthropic, "https://x.test/v1", "gpt-5", Wire::Anthropic),
            // Anthropic endpoints.
            (
                Auto,
                "https://api.anthropic.com",
                "claude-any",
                Wire::Anthropic,
            ),
            (
                Auto,
                "https://API.anthropic.com/v1/",
                "gpt-5",
                Wire::Anthropic,
            ),
            (
                Auto,
                "https://api.deepseek.com/anthropic",
                "deepseek-chat",
                Wire::Anthropic,
            ),
            (
                Auto,
                "https://open.bigmodel.cn/api/anthropic/",
                "glm-4.6",
                Wire::Anthropic,
            ),
            (
                Auto,
                "http://127.0.0.1:9/anthropic/v1",
                "m",
                Wire::Anthropic,
            ),
            (Auto, "https://anthropic.example.com/v1", "m", Wire::Chat),
            // Responses models.
            (Auto, "https://pai.d1v.ai/v1", "gpt-5", Wire::Responses),
            (
                Auto,
                "https://pai.d1v.ai/v1",
                "gpt-5.1-codex",
                Wire::Responses,
            ),
            (Auto, "https://pai.d1v.ai/v1", "GPT-5-mini", Wire::Responses),
            (
                Auto,
                "https://openrouter.ai/api/v1",
                "openai/gpt-5",
                Wire::Responses,
            ),
            (
                Auto,
                "https://pai.d1v.ai/v1",
                "gpt-6.1-sol",
                Wire::Responses,
            ),
            (Auto, "https://pai.d1v.ai/v1", "o3", Wire::Responses),
            (Auto, "https://pai.d1v.ai/v1", "o4-mini", Wire::Responses),
            (
                Auto,
                "https://pai.d1v.ai/v1",
                "codex-mini-latest",
                Wire::Responses,
            ),
            // Everything else.
            (Auto, "https://pai.d1v.ai/v1", "gpt-4.1", Wire::Chat),
            (Auto, "https://pai.d1v.ai/v1", "gpt-4o", Wire::Chat),
            (Auto, "https://pai.d1v.ai/v1", "gpt-50x", Wire::Chat),
            (Auto, "https://pai.d1v.ai/v1", "o1", Wire::Chat),
            (Auto, "https://pai.d1v.ai/v1", "o3x", Wire::Chat),
            (Auto, "https://pai.d1v.ai/v1", "omni-moderation", Wire::Chat),
            (Auto, "https://pai.d1v.ai/v1", "kimi-k2.6", Wire::Chat),
            (
                Auto,
                "https://pai.d1v.ai/v1",
                "claude-sonnet-4-5",
                Wire::Chat,
            ),
        ];
        for (protocol, base, model, wire) in cases {
            assert_eq!(
                select_protocol(protocol, base, model),
                wire,
                "{protocol:?} {base} {model}"
            );
        }
    }

    #[test]
    fn existing_profiles_still_load() {
        let file: ProvidersFile = serde_json::from_value(serde_json::json!({
            "default": "a",
            "profiles": [
                {"id":"a","name":"A","base_url":"u","protocol":"openai_chat"},
                {"id":"b","name":"B","base_url":"u"},
                {"id":"c","name":"C","base_url":"u","protocol":"anthropic","auth":"bearer"},
                {"id":"d","name":"D","base_url":"u","protocol":"responses","auth":"x-api-key"},
            ]
        }))
        .unwrap();
        let protocols: Vec<(Protocol, KeyHeader)> = file
            .profiles
            .iter()
            .map(|profile| (profile.protocol, profile.auth))
            .collect();
        assert_eq!(
            protocols,
            vec![
                (Protocol::Chat, KeyHeader::ApiKey),
                (Protocol::Auto, KeyHeader::ApiKey),
                (Protocol::Anthropic, KeyHeader::Bearer),
                (Protocol::Responses, KeyHeader::ApiKey),
            ]
        );
        assert_eq!(
            serde_json::to_value(&file.profiles[2]).unwrap()["auth"],
            serde_json::json!("bearer")
        );
    }

    #[test]
    fn unsupported_responses_errors() {
        let http = |status, body: &str| LlmError::Http {
            status,
            body: body.into(),
        };
        assert!(responses_unsupported(&http(404, "")));
        assert!(responses_unsupported(&http(405, "")));
        assert!(responses_unsupported(&http(
            400,
            r#"{"error":{"message":"Invalid URL (POST /v1/responses)"}}"#
        )));
        assert!(responses_unsupported(&http(
            400,
            "this endpoint is not supported for this model"
        )));
        assert!(!responses_unsupported(&http(400, "invalid tool schema")));
        assert!(!responses_unsupported(&http(500, "")));
        assert!(!responses_unsupported(&LlmError::RateLimited {
            retry_after_ms: None
        }));
        assert!(!responses_unsupported(&LlmError::ContextOverflow(
            "x".into()
        )));
    }

    /// Serves canned HTTP replies, one per connection, and records request lines.
    async fn serve(replies: Vec<String>) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let mut lines = Vec::new();
            for reply in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 8192];
                loop {
                    let read = socket.read(&mut chunk).await.unwrap();
                    buffer.extend_from_slice(&chunk[..read]);
                    let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&buffer[..end]).to_string();
                    let length: usize = head
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse().ok())?
                        })
                        .unwrap_or(0);
                    if buffer.len() >= end + 4 + length {
                        lines.push(head.lines().next().unwrap_or_default().to_string());
                        break;
                    }
                }
                socket.write_all(reply.as_bytes()).await.unwrap();
                let _ = socket.shutdown().await;
            }
            lines
        });
        (format!("http://{address}/v1"), handle)
    }

    #[tokio::test]
    async fn auto_falls_back_from_responses_to_chat_and_remembers() {
        let not_found =
            "HTTP/1.1 404 Not Found\r\ncontent-length: 9\r\nconnection: close\r\n\r\nnot found"
                .to_string();
        let chat = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n\
            data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
            .to_string();
        let (base, server) = serve(vec![not_found, chat.clone(), chat]).await;
        let dir = tempfile::tempdir().unwrap();
        let models = Models::new(dir.path().join("providers.json"), "gpt-5".into());
        let kind = models.kind(Protocol::Auto, &base, "gpt-5", false, KeyHeader::ApiKey);
        assert_eq!(
            kind,
            ClientKind::Responses {
                fallback: true,
                replay_reasoning: false
            }
        );
        let client = models.client(&base, "k", kind);
        let request = ChatRequest {
            model: "gpt-5".into(),
            messages: vec![d1v_core::ChatMessage::User { text: "x".into() }],
            ..ChatRequest::default()
        };
        for _ in 0..2 {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let response = client
                .chat(request.clone(), tx, CancellationToken::new())
                .await
                .unwrap();
            assert_eq!(response.text, "hi");
        }
        let lines = server.await.unwrap();
        assert_eq!(
            lines,
            vec![
                "POST /v1/responses HTTP/1.1",
                "POST /v1/chat/completions HTTP/1.1",
                // Remembered: straight to Chat Completions.
                "POST /v1/chat/completions HTTP/1.1",
            ]
        );
        // New resolutions of the pair pick Chat; other models still try Responses, and an
        // explicit `responses` profile never falls back.
        assert_eq!(
            models.kind(Protocol::Auto, &base, "gpt-5", true, KeyHeader::ApiKey),
            ClientKind::Chat {
                replay_reasoning: true
            }
        );
        assert!(matches!(
            models.kind(Protocol::Auto, &base, "o3", false, KeyHeader::ApiKey),
            ClientKind::Responses { fallback: true, .. }
        ));
        assert!(matches!(
            models.kind(
                Protocol::Responses,
                &base,
                "gpt-5",
                false,
                KeyHeader::ApiKey
            ),
            ClientKind::Responses {
                fallback: false,
                ..
            }
        ));
        // The cache keeps one client per protocol.
        let chat_client = models.client(
            &base,
            "k",
            ClientKind::Chat {
                replay_reasoning: false,
            },
        );
        assert!(!Arc::ptr_eq(&chat_client, &client));
        assert!(Arc::ptr_eq(&models.client(&base, "k", kind), &client));
    }

    #[tokio::test]
    async fn model_lists_are_cached_per_endpoint_and_key() {
        let list = r#"{"data":[{"id":"gpt-5"},{"id":"kimi-k2.6","name":"Kimi"}]}"#;
        let ok = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{list}",
            list.len()
        );
        let fail =
            "HTTP/1.1 500 Oops\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string();
        let (base, server) = serve(vec![ok.clone(), ok.clone(), fail]).await;
        let dir = tempfile::tempdir().unwrap();
        let models = Models::new(dir.path().join("providers.json"), "kimi-k2.6".into());
        let expected = vec![
            entry("gpt-5", None),
            entry("kimi-k2.6", Some("Kimi".into())),
        ];
        assert!(expected[0].supports_effort && !expected[1].supports_effort);
        // Fetched once, then served from the cache.
        for _ in 0..3 {
            assert_eq!(
                models.catalog(&base, "k1", CatalogApi::OpenAi, "").await,
                expected
            );
        }
        // Another key is another entry.
        assert_eq!(
            models.catalog(&base, "k2", CatalogApi::OpenAi, "").await,
            expected
        );
        // A failure gives the built-in list, the first model leading, and is not cached.
        let fallback = models
            .catalog(&base, "k3", CatalogApi::OpenAi, "kimi-k2.6")
            .await;
        assert_eq!(fallback[0].id, "kimi-k2.6");
        assert_eq!(fallback.len(), BUILTIN_MODELS.len());
        assert!(!models.catalog.lock().unwrap().contains_key(&(
            base.clone(),
            key_hash("k3"),
            CatalogApi::OpenAi
        )));
        assert_eq!(server.await.unwrap().len(), 3);
        // The cache never holds a key.
        let cached = format!(
            "{:?}",
            models.catalog.lock().unwrap().keys().collect::<Vec<_>>()
        );
        assert!(!cached.contains("k1") && !cached.contains("k2"), "{cached}");

        // Entries expire.
        let (base, server) = serve(vec![ok.clone(), ok]).await;
        let mut short = Models::new(dir.path().join("providers.json"), "m".into());
        Arc::get_mut(&mut short).unwrap().catalog_ttl = Duration::ZERO;
        short.catalog(&base, "k", CatalogApi::OpenAi, "").await;
        short.catalog(&base, "k", CatalogApi::OpenAi, "").await;
        assert_eq!(server.await.unwrap().len(), 2);
    }
}

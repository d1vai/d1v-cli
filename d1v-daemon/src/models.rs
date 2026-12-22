//! Which model endpoint a session talks to.
//!
//! Order: the session's provider profile, then the D1V project the directory is bound
//! to (its `D1V_PAI_API_KEY` in `.env`), then the global default profile, then the
//! account's default project (`account.json`, set by the app after sign-in). Resolved
//! on every request, so an edited profile or key applies to the next step.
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
    ResponsesOptions, cannot_connect,
    catalog::{CatalogApi, PublicModel, list_models, list_public_models},
    supports_effort,
};
use d1v_core::{
    CancellationToken, ChatRequest, ChatResponse, CoreError, LlmClient, LlmError, ModelResolver,
    ResolvedModel, Result,
};
use d1v_proto::{
    AccountDefaultEnv, AccountStatusResult, DefaultModel, ModelEntry, ModelProtocol,
    ModelsListResult, ProfileProtocol, ProviderKind, ProviderModels, ProvidersSaveParams,
    ProvidersTestParams, ProvidersTestResult, SessionInfo, StreamChannel,
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::UnboundedSender;

pub const PAI_BASE_URL: &str = "https://pai.d1v.ai/v1";
pub const PAI_KEY_ENV: &str = "D1V_PAI_API_KEY";
pub const PAI_BASE_URL_ENV: &str = "D1V_PAI_BASE_URL";
/// Profile label of a session running on the account's default project.
pub const ACCOUNT_DEFAULT_LABEL: &str = "PAI (default project)";

/// How long a `GET {base}/models` may take.
pub const CATALOG_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a fetched model list is reused.
pub const CATALOG_TTL: Duration = Duration::from_secs(10 * 60);

/// A fetched list per (base URL, hash of the key, API).
type CatalogKey = (String, u64, CatalogApi);
type Catalog = Mutex<HashMap<CatalogKey, (Instant, Vec<ModelEntry>)>>;
/// How long an endpoint without a public catalog is not asked again.
pub const PUBLIC_CATALOG_MISS_TTL: Duration = Duration::from_secs(60);

/// PAI's public catalog per base URL; `None` for an endpoint that did not answer.
type PublicCatalog = Mutex<HashMap<String, (Instant, Option<Vec<PublicModel>>)>>;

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

/// `account.json`: what the app hands over after sign-in.
#[derive(Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AccountFile {
    #[serde(default)]
    pub default_env: Option<AccountEnv>,
}

/// The account's default D1V project and its PAI key.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct AccountEnv {
    pub project_id: String,
    pub pai_api_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
}

impl AccountEnv {
    fn base_url(&self) -> String {
        self.base_url
            .clone()
            .filter(|url| !url.is_empty())
            .unwrap_or_else(|| PAI_BASE_URL.to_string())
    }
}

/// Never prints the key.
impl std::fmt::Debug for AccountEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountEnv")
            .field("project_id", &self.project_id)
            .field("pai_api_key", &"<redacted>")
            .field("base_url", &self.base_url)
            .finish()
    }
}

impl std::fmt::Debug for AccountFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountFile")
            .field("default_env", &self.default_env)
            .finish()
    }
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
    /// `account.json`, next to `file`.
    account_file: PathBuf,
    /// Model for PAI sessions that do not name one.
    pai_default_model: String,
    clients: Mutex<HashMap<ClientKey, Arc<dyn LlmClient>>>,
    /// Remembered for the life of the process.
    no_responses: Refusals,
    catalog: Catalog,
    public_catalog: PublicCatalog,
    catalog_ttl: Duration,
    /// Held while `providers.json` is read, changed and written back.
    edits: Mutex<()>,
}

impl Models {
    pub fn new(file: PathBuf, pai_default_model: String) -> Arc<Self> {
        Arc::new(Self {
            account_file: file.with_file_name("account.json"),
            file,
            pai_default_model,
            clients: Mutex::default(),
            no_responses: Arc::default(),
            catalog: Mutex::default(),
            public_catalog: Mutex::default(),
            catalog_ttl: CATALOG_TTL,
            edits: Mutex::default(),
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

    /// The account's default project; read on every call, like `providers.json`. An
    /// unreadable file counts as none.
    pub fn load_account(&self) -> AccountFile {
        std::fs::read_to_string(&self.account_file)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    /// Sets the account's default project. The key is stored in a 0600 file written
    /// atomically, and never returned or logged.
    pub fn set_default_env(
        &self,
        project_id: &str,
        pai_api_key: &str,
        base_url: Option<&str>,
    ) -> Result<()> {
        let project_id = project_id.trim();
        let pai_api_key = pai_api_key.trim();
        if pai_api_key.is_empty() {
            return Err(CoreError::Invalid("the PAI key is empty".into()));
        }
        if project_id.is_empty() {
            return Err(CoreError::Invalid("the project id is empty".into()));
        }
        let base_url = base_url
            .map(|url| url.trim().trim_end_matches('/').to_string())
            .filter(|url| !url.is_empty());
        let file = AccountFile {
            default_env: Some(AccountEnv {
                project_id: project_id.to_string(),
                pai_api_key: pai_api_key.to_string(),
                base_url,
            }),
        };
        let text = serde_json::to_string_pretty(&file)
            .map_err(|error| CoreError::Other(error.to_string()))?;
        write_private(&self.account_file, text.as_bytes())
    }

    /// Forgets the account's default project.
    pub fn clear_default_env(&self) -> Result<()> {
        match std::fs::remove_file(&self.account_file) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(CoreError::Other(format!(
                "could not remove {}: {}",
                self.account_file.display(),
                error.kind()
            ))),
        }
    }

    /// `account.status`: the default project without its key.
    pub fn account_status(&self) -> AccountStatusResult {
        AccountStatusResult {
            default_env: self
                .load_account()
                .default_env
                .map(|env| AccountDefaultEnv {
                    project_id: env.project_id,
                    base_url: env.base_url,
                }),
        }
    }

    /// `providers.json` for changing it: a file that exists but does not parse is an
    /// error rather than an empty list, so saving never wipes it.
    fn load_for_edit(&self) -> Result<ProvidersFile> {
        match std::fs::read_to_string(&self.file) {
            Ok(text) => serde_json::from_str(&text).map_err(|error| {
                CoreError::Invalid(format!(
                    "{} is not valid ({error}); fix or remove it first",
                    self.file.display()
                ))
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(ProvidersFile::default())
            }
            Err(error) => Err(CoreError::Other(format!(
                "could not read {}: {}",
                self.file.display(),
                error.kind()
            ))),
        }
    }

    fn store(&self, file: &ProvidersFile) -> Result<()> {
        let text = serde_json::to_string_pretty(file)
            .map_err(|error| CoreError::Other(error.to_string()))?;
        write_private(&self.file, text.as_bytes())
    }

    /// `providers.save`: adds a profile or changes one; returns its id. The file stays
    /// 0600 and the key is never returned or logged. Changing the host of a profile
    /// needs its key again, so a stored key is never sent to a new address.
    pub fn save_profile(&self, params: &ProvidersSaveParams) -> Result<String> {
        let base_url = normalize_base_url(&params.base_url)?;
        let key = params
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty());
        let models: Vec<String> = params
            .models
            .iter()
            .map(|model| model.trim().to_string())
            .filter(|model| !model.is_empty())
            .collect();
        let name = match params.name.trim() {
            "" => host_of(&base_url),
            name => name.to_string(),
        };
        let _edit = self.edits.lock().unwrap();
        let mut file = self.load_for_edit()?;
        let id = match &params.id {
            Some(id) => {
                let profile = file
                    .profiles
                    .iter_mut()
                    .find(|profile| &profile.id == id)
                    .ok_or_else(|| CoreError::NotFound(format!("provider profile {id}")))?;
                if key.is_none()
                    && !profile.api_key.is_empty()
                    && host_of(&profile.base_url) != host_of(&base_url)
                {
                    return Err(CoreError::Invalid(
                        "the address moved to another host; enter the key again".into(),
                    ));
                }
                profile.name = name;
                profile.base_url = base_url;
                profile.protocol = params.protocol.into();
                if let Some(key) = key {
                    profile.api_key = key.to_string();
                    profile.api_key_env.clear();
                }
                profile.models = models;
                id.clone()
            }
            None => {
                let id = d1v_core::new_id("prov");
                file.profiles.push(Profile {
                    id: id.clone(),
                    name,
                    base_url,
                    protocol: params.protocol.into(),
                    auth: KeyHeader::default(),
                    api_key: key.unwrap_or_default().to_string(),
                    api_key_env: String::new(),
                    models,
                    context_window: default_context_window(),
                    max_output_tokens: default_max_output(),
                    replay_reasoning: false,
                });
                id
            }
        };
        match params.make_default {
            Some(true) => file.default = Some(id.clone()),
            Some(false) if file.default.as_ref() == Some(&id) => file.default = None,
            _ => {}
        }
        self.store(&file)?;
        Ok(id)
    }

    /// `providers.remove`: forgets a profile and its key. Sessions that named it fail to
    /// resolve until another model is chosen.
    pub fn remove_profile(&self, id: &str) -> Result<()> {
        let _edit = self.edits.lock().unwrap();
        let mut file = self.load_for_edit()?;
        let before = file.profiles.len();
        file.profiles.retain(|profile| profile.id != id);
        if file.profiles.len() == before {
            return Err(CoreError::NotFound(format!("provider profile {id}")));
        }
        if file.default.as_deref() == Some(id) {
            file.default = None;
        }
        self.store(&file)
    }

    /// `providers.test`: asks the endpoint for its models, bypassing the cache.
    pub async fn test_profile(&self, params: &ProvidersTestParams) -> ProvidersTestResult {
        let failed = |error: String| ProvidersTestResult {
            ok: false,
            error: Some(error),
            ..ProvidersTestResult::default()
        };
        let base_url = match normalize_base_url(&params.base_url) {
            Ok(url) => url,
            Err(error) => return failed(error.to_string()),
        };
        let typed = params
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty());
        let key = match (typed, &params.id) {
            (Some(key), _) => key.to_string(),
            (None, Some(id)) => {
                let file = self.load();
                match file.profiles.iter().find(|profile| &profile.id == id) {
                    // The stored key goes only to the host it was saved for.
                    Some(profile) if host_of(&profile.base_url) == host_of(&base_url) => {
                        profile.key()
                    }
                    Some(_) => String::new(),
                    None => return failed(format!("provider profile {id} not found")),
                }
            }
            (None, None) => String::new(),
        };
        let wire = select_protocol(params.protocol.into(), &base_url, "");
        let api = match wire {
            Wire::Anthropic => CatalogApi::Anthropic {
                bearer: params.bearer,
            },
            _ => CatalogApi::OpenAi,
        };
        match list_models(&base_url, &key, api, PROVIDER_TEST_TIMEOUT).await {
            Ok(listed) => ProvidersTestResult {
                ok: true,
                models: listed
                    .into_iter()
                    .map(|model| entry(&model.id, model.name))
                    .collect(),
                protocol: Some(model_protocol(wire)),
                error: None,
            },
            Err(error) => ProvidersTestResult {
                protocol: Some(model_protocol(wire)),
                ..failed(error)
            },
        }
    }

    /// A PAI endpoint with the given key.
    fn resolve_pai(
        &self,
        base_url: &str,
        key: &str,
        session: &SessionInfo,
        label: &str,
    ) -> ResolvedModel {
        let model = if session.model.is_empty() {
            self.pai_default_model.clone()
        } else {
            session.model.clone()
        };
        let kind = self.kind(Protocol::Auto, base_url, &model, false, KeyHeader::ApiKey);
        // PAI is in the cloud: offline, say so at once instead of retrying for an hour.
        let client: Arc<dyn LlmClient> = Arc::new(CloudEndpoint {
            base_url: base_url.to_string(),
            inner: self.client(base_url, key, kind),
        });
        ResolvedModel {
            client,
            model,
            context_window: default_context_window(),
            max_output_tokens: default_max_output(),
            profile: label.into(),
        }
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

    async fn resolve_profile(
        &self,
        profile: &Profile,
        session: &SessionInfo,
    ) -> Result<ResolvedModel> {
        let key = profile.key();
        let model = if !session.model.is_empty() {
            session.model.clone()
        } else {
            self.profile_default_model(profile).await?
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

pub(crate) fn entry(id: &str, name: Option<String>) -> ModelEntry {
    ModelEntry {
        id: id.to_string(),
        name,
        supports_effort: supports_effort(id),
        free: false,
    }
}

/// What is offered when an endpoint's model list cannot be fetched: only the model a
/// session would use anyway, when there is one. No model ids are built in.
fn only_model(first: &str) -> Vec<ModelEntry> {
    if first.is_empty() {
        Vec::new()
    } else {
        vec![entry(first, None)]
    }
}

/// PAI's picker list. `listed` is what the key may call (`GET {base}/models`), `public`
/// the catalog with each model's kind and series. Shown are text chat models, the newest
/// of each series, plus `first` (the default model) and anything the catalog does not
/// know. Without `listed` the catalog itself is the list; without both, only `first`.
fn pai_picker_models(
    listed: Option<Vec<ModelEntry>>,
    public: Option<&[PublicModel]>,
    first: &str,
) -> Vec<ModelEntry> {
    let shown = |model: &PublicModel| model.chat && (model.latest || model.id == first);
    match (listed, public) {
        (Some(listed), Some(public)) => {
            let known: HashMap<&str, &PublicModel> = public
                .iter()
                .map(|model| (model.id.as_str(), model))
                .collect();
            listed
                .into_iter()
                .filter(|model| {
                    known
                        .get(model.id.as_str())
                        .is_none_or(|public| shown(public))
                })
                .map(|mut model| {
                    model.free = known.get(model.id.as_str()).is_some_and(|m| m.free);
                    model
                })
                .collect()
        }
        (Some(listed), None) => listed,
        (None, Some(public)) => {
            let models: Vec<ModelEntry> = public
                .iter()
                .filter(|model| shown(model))
                .map(|model| ModelEntry {
                    free: model.free,
                    ..entry(&model.id, None)
                })
                .collect();
            if models.is_empty() {
                only_model(first)
            } else {
                models
            }
        }
        (None, None) => only_model(first),
    }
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
    /// answer gives only `first` (nothing when it is empty) and is not cached.
    pub async fn catalog(
        &self,
        base_url: &str,
        key: &str,
        api: CatalogApi,
        first: &str,
    ) -> Vec<ModelEntry> {
        self.listed(base_url, key, api)
            .await
            .unwrap_or_else(|| only_model(first))
    }

    /// PAI's public catalog for `base_url`, from the cache when fresh; `None` when it
    /// did not answer, which is remembered for a minute so that an endpoint without a
    /// catalog is not asked on every listing.
    async fn public_models(&self, base_url: &str) -> Option<Vec<PublicModel>> {
        if let Some((at, models)) = self.public_catalog.lock().unwrap().get(base_url) {
            let ttl = match models {
                Some(_) => self.catalog_ttl,
                None => self.catalog_ttl.min(PUBLIC_CATALOG_MISS_TTL),
            };
            if at.elapsed() < ttl {
                return models.clone();
            }
        }
        let models = match list_public_models(base_url, CATALOG_TIMEOUT).await {
            Ok(models) if !models.is_empty() => Some(models),
            Ok(_) => None,
            Err(error) => {
                tracing::debug!(base_url, %error, "could not read the public model catalog");
                None
            }
        };
        self.public_catalog
            .lock()
            .unwrap()
            .insert(base_url.to_string(), (Instant::now(), models.clone()));
        models
    }

    /// PAI's models for the picker: what the key may call, narrowed by the public
    /// catalog to text chat models and the newest of each series; see
    /// [`pai_picker_models`].
    pub async fn pai_models(&self, base_url: &str, key: &str, first: &str) -> Vec<ModelEntry> {
        let (listed, public) = tokio::join!(
            self.listed(base_url, key, CatalogApi::OpenAi),
            self.public_models(base_url)
        );
        pai_picker_models(listed, public.as_deref(), first)
    }

    /// The models the endpoint itself lists, from the cache when fresh; `None` when it
    /// did not answer with a non-empty list and had no earlier answer either. On a transient
    /// failure the last good list is kept rather than falling back to the default model alone.
    async fn listed(&self, base_url: &str, key: &str, api: CatalogApi) -> Option<Vec<ModelEntry>> {
        let cache_key = (base_url.to_string(), key_hash(key), api);
        let cached = self.catalog.lock().unwrap().get(&cache_key).cloned();
        if let Some((at, models)) = &cached
            && at.elapsed() < self.catalog_ttl
        {
            return Some(models.clone());
        }
        let stale = cached.map(|(_, models)| models);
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
                Some(models)
            }
            Ok(_) => stale,
            Err(error) => {
                // The key is never part of the message.
                tracing::debug!(base_url, %error, "could not list the endpoint's models");
                stale
            }
        }
    }

    /// The model of a session on `profile` that names none: the first pinned model, else
    /// the first the endpoint lists (a local server such as Ollama, added without a model
    /// list, serves whatever it has pulled), as `models.list` shows it.
    async fn profile_default_model(&self, profile: &Profile) -> Result<String> {
        if let Some(first) = profile.models.first() {
            return Ok(first.clone());
        }
        let wire = select_protocol(profile.protocol, &profile.base_url, "");
        let api = match wire {
            Wire::Anthropic => CatalogApi::Anthropic {
                bearer: profile.auth == KeyHeader::Bearer,
            },
            _ => CatalogApi::OpenAi,
        };
        self.listed(&profile.base_url, &profile.key(), api)
            .await
            .and_then(|models| models.into_iter().next())
            .map(|model| model.id)
            .ok_or_else(|| {
                CoreError::Unavailable(format!(
                    "profile {} lists no model, and {} did not answer with its models; \
                     is the server running?",
                    profile.name, profile.base_url
                ))
            })
    }

    /// Providers and their models for the app's picker; see `models.list`.
    pub async fn list(self: &Arc<Self>, cwd: Option<&str>) -> ModelsListResult {
        let file = self.load();
        let mut jobs = tokio::task::JoinSet::new();

        // The project's PAI key.
        let env = cwd
            .map(|cwd| project_env(Path::new(cwd)))
            .unwrap_or_default();
        let folder_key = env.get(PAI_KEY_ENV).filter(|key| !key.is_empty()).cloned();
        let folder_has_key = folder_key.is_some();
        let folder_base = env
            .get(PAI_BASE_URL_ENV)
            .filter(|url| !url.is_empty())
            .cloned()
            .unwrap_or_else(|| PAI_BASE_URL.to_string());
        // Without a folder key, the account's default project stands in.
        let (pai_key, pai_base, account_default) = match folder_key {
            Some(key) => (Some(key), folder_base, false),
            None => match self.load_account().default_env {
                Some(account) => (Some(account.pai_api_key.clone()), account.base_url(), true),
                None => (None, folder_base, false),
            },
        };
        let pai = ProviderModels {
            id: None,
            name: "PAI".into(),
            kind: ProviderKind::Pai,
            available: pai_key.is_some(),
            account_default,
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
            base_url: None,
            requested_protocol: None,
            pinned_models: Vec::new(),
            is_default: false,
        };
        let me = self.clone();
        jobs.spawn(async move {
            let mut pai = pai;
            pai.models = match pai_key {
                Some(key) => me.pai_models(&pai_base, &key, &me.pai_default_model).await,
                // Not usable without a key: only the model a session would default to.
                None => only_model(&me.pai_default_model),
            };
            (0usize, pai)
        });

        for (index, profile) in file.profiles.iter().cloned().enumerate() {
            let me = self.clone();
            let is_default = file.default.as_deref() == Some(profile.id.as_str());
            jobs.spawn(async move {
                let key = profile.key();
                let missing_env = key.is_empty() && !profile.api_key_env.is_empty();
                let first = profile.models.first().cloned().unwrap_or_default();
                let wire = select_protocol(profile.protocol, &profile.base_url, &first);
                let models = if !profile.models.is_empty() {
                    profile.models.iter().map(|id| entry(id, None)).collect()
                } else if missing_env {
                    Vec::new()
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
                    account_default: false,
                    base_url: Some(profile.base_url.clone()),
                    requested_protocol: Some(profile.protocol.into()),
                    pinned_models: profile.models.clone(),
                    is_default,
                };
                (index + 1, entry)
            });
        }

        let mut providers: Vec<(usize, ProviderModels)> = jobs.join_all().await;
        providers.sort_by_key(|(index, _)| *index);
        let providers: Vec<ProviderModels> =
            providers.into_iter().map(|(_, entry)| entry).collect();

        // The same order the resolver uses for a session that names nothing: the
        // folder's key, the default profile, then the account's default project.
        let default_profile = file
            .default
            .as_ref()
            .and_then(|id| providers.iter().find(|p| p.id.as_ref() == Some(id)));
        let default = match default_profile {
            Some(profile) if !folder_has_key => DefaultModel {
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
        if let Some(id) = session
            .provider
            .as_deref()
            .and_then(|p| p.strip_prefix("agent:"))
        {
            return crate::local_agents::resolve(id, session);
        }
        let file = self.load();
        if let Some(id) = &session.provider {
            let profile = file
                .profiles
                .iter()
                .find(|profile| &profile.id == id)
                .ok_or_else(|| CoreError::NotFound(format!("provider profile {id}")))?;
            return self.resolve_profile(profile, session).await;
        }
        // A bare session does not let the folder choose the endpoint its prompts go to.
        let env = if session.bare {
            HashMap::new()
        } else {
            project_env(Path::new(&session.cwd))
        };
        if let Some(key) = env.get(PAI_KEY_ENV).filter(|key| !key.is_empty()) {
            let base_url = env
                .get(PAI_BASE_URL_ENV)
                .filter(|url| !url.is_empty())
                .cloned()
                .unwrap_or_else(|| PAI_BASE_URL.to_string());
            return Ok(self.resolve_pai(&base_url, key, session, "PAI"));
        }
        if let Some(profile) = file
            .default
            .as_ref()
            .and_then(|id| file.profiles.iter().find(|p| &p.id == id))
        {
            return self.resolve_profile(profile, session).await;
        }
        if let Some(account) = self.load_account().default_env {
            return Ok(self.resolve_pai(
                &account.base_url(),
                &account.pai_api_key,
                session,
                ACCOUNT_DEFAULT_LABEL,
            ));
        }
        if session.bare {
            return Err(CoreError::Unavailable(
                "no model is configured outside the project, and a bare session does not \
                 read the project's .env: choose a provider profile"
                    .into(),
            ));
        }
        Err(CoreError::Unavailable(
            "no model is configured for this directory: create a project environment \
             (a D1V_PAI_API_KEY in .env) or choose a provider profile"
                .into(),
        ))
    }
}

/// D1V's cloud model endpoint (PAI). A request that cannot reach it at all (no network
/// path, connection refused) fails at once with [`LlmError::Unreachable`] and a message
/// pointing at local models, instead of the agent's hour of unreachable retries. Anything
/// else (rate limits, server errors, a dropped stream) passes through unchanged.
pub struct CloudEndpoint {
    pub base_url: String,
    pub inner: Arc<dyn LlmClient>,
}

/// The message of a session whose cloud model cannot be reached.
pub fn cloud_unreachable_message(base_url: &str, detail: &str) -> String {
    let host = host_of(base_url);
    format!(
        "D1V's model service ({host}) can't be reached, so this Mac seems to be offline \
         ({detail}). To keep working offline, choose a local or LAN model in the model \
         menu, or add one in Settings > Model Providers, for example Ollama at \
         http://localhost:11434/v1 or LM Studio at http://localhost:1234/v1."
    )
}

#[async_trait]
impl LlmClient for CloudEndpoint {
    async fn chat(
        &self,
        request: ChatRequest,
        deltas: UnboundedSender<(StreamChannel, String)>,
        cancel: CancellationToken,
    ) -> std::result::Result<ChatResponse, LlmError> {
        match self.inner.chat(request, deltas, cancel).await {
            Err(error) if cannot_connect(&error) => {
                let detail = match &error {
                    LlmError::Transport(message) => message.clone(),
                    other => other.to_string(),
                };
                tracing::info!(base_url = %self.base_url, %error, "the cloud model endpoint cannot be reached");
                Err(LlmError::Unreachable(cloud_unreachable_message(
                    &self.base_url,
                    &detail,
                )))
            }
            other => other,
        }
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

/// Writes `bytes` to `path` with mode 0600: a temporary file in the same directory,
/// synced, then renamed over the target. Errors name the path, never the content.
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let fail = |error: std::io::Error| {
        CoreError::Other(format!(
            "could not write {}: {}",
            path.display(),
            error.kind()
        ))
    };
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(fail)?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp = dir.join(format!(".{name}.{}.tmp", d1v_core::new_id("w")));
    let written = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temp)?;
        // Windows: owner-only before the key is written (the rename keeps it).
        #[cfg(windows)]
        d1v_core::secure::make_private(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        // Windows cannot rename a file that is still open without delete sharing.
        #[cfg(windows)]
        drop(file);
        std::fs::rename(&temp, path)
    })();
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temp);
        return Err(fail(error));
    }
    Ok(())
}

/// How long `providers.test` waits for an endpoint.
pub const PROVIDER_TEST_TIMEOUT: Duration = Duration::from_secs(15);

/// An `http(s)://` URL without its trailing slash.
fn normalize_base_url(url: &str) -> Result<String> {
    let url = url.trim().trim_end_matches('/');
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"));
    match rest {
        Some(rest)
            if !rest.is_empty()
                && !rest.starts_with('/')
                && !rest.contains(char::is_whitespace) =>
        {
            Ok(url.to_string())
        }
        _ => Err(CoreError::Invalid(
            "the address must start with http:// or https:// and name a host".into(),
        )),
    }
}

/// The host (and port) of a URL, lowercased, without user info.
fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    authority
        .rsplit('@')
        .next()
        .unwrap_or(authority)
        .to_ascii_lowercase()
}

impl From<ProfileProtocol> for Protocol {
    fn from(protocol: ProfileProtocol) -> Self {
        match protocol {
            ProfileProtocol::Auto => Protocol::Auto,
            ProfileProtocol::Chat => Protocol::Chat,
            ProfileProtocol::Responses => Protocol::Responses,
            ProfileProtocol::Anthropic => Protocol::Anthropic,
        }
    }
}

impl From<Protocol> for ProfileProtocol {
    fn from(protocol: Protocol) -> Self {
        match protocol {
            Protocol::Auto => ProfileProtocol::Auto,
            Protocol::Chat => ProfileProtocol::Chat,
            Protocol::Responses => ProfileProtocol::Responses,
            Protocol::Anthropic => ProfileProtocol::Anthropic,
        }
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

    /// Mode 0600 on Unix; the owner-only DACL on Windows.
    fn assert_private(path: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        assert!(d1v_core::secure::is_private(path).unwrap());
    }

    fn save(models: &Models, params: ProvidersSaveParams) -> Result<String> {
        models.save_profile(&params)
    }

    #[test]
    fn saving_profiles_keeps_keys_private_and_safe() {
        let dir = tempfile::tempdir().unwrap();
        let models = Models::new(dir.path().join("providers.json"), "m".into());
        let id = save(
            &models,
            ProvidersSaveParams {
                name: " ".into(),
                base_url: "https://api.example.com/v1/".into(),
                api_key: Some(" sk-one ".into()),
                make_default: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        assert_private(&dir.path().join("providers.json"));
        let file = models.load();
        assert_eq!(file.default.as_deref(), Some(id.as_str()));
        let profile = &file.profiles[0];
        assert_eq!(profile.name, "api.example.com");
        assert_eq!(profile.base_url, "https://api.example.com/v1");
        assert_eq!(profile.api_key, "sk-one");

        // An edit without a key keeps it; a new key replaces it.
        let edit = |base: &str, key: Option<&str>| ProvidersSaveParams {
            id: Some(id.clone()),
            name: "Example".into(),
            base_url: base.into(),
            api_key: key.map(str::to_string),
            models: vec!["a".into(), " ".into()],
            ..Default::default()
        };
        save(&models, edit("https://api.example.com/v2", None)).unwrap();
        let profile = &models.load().profiles[0];
        assert_eq!(
            (profile.name.as_str(), profile.api_key.as_str()),
            ("Example", "sk-one")
        );
        assert_eq!(profile.models, vec!["a".to_string()]);
        // Another host needs the key again, so the stored one never goes there.
        let moved = save(&models, edit("https://evil.example.net/v1", None));
        assert!(matches!(moved, Err(CoreError::Invalid(_))), "{moved:?}");
        save(
            &models,
            edit("https://other.example.net/v1", Some("sk-two")),
        )
        .unwrap();
        assert_eq!(models.load().profiles[0].api_key, "sk-two");

        assert!(
            save(
                &models,
                ProvidersSaveParams {
                    base_url: "ftp://x".into(),
                    ..Default::default()
                }
            )
            .is_err()
        );
        assert!(matches!(
            models.remove_profile("nope"),
            Err(CoreError::NotFound(_))
        ));
        models.remove_profile(&id).unwrap();
        let file = models.load();
        assert!(file.profiles.is_empty() && file.default.is_none());
    }

    #[test]
    fn a_broken_providers_file_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("providers.json");
        std::fs::write(&path, "{ not json").unwrap();
        let models = Models::new(path.clone(), "m".into());
        let saved = save(
            &models,
            ProvidersSaveParams {
                base_url: "https://api.example.com".into(),
                ..Default::default()
            },
        );
        assert!(matches!(saved, Err(CoreError::Invalid(_))));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json");
    }

    #[test]
    fn save_params_never_print_the_key() {
        let params = ProvidersSaveParams {
            base_url: "https://x".into(),
            api_key: Some("sk-secret".into()),
            ..Default::default()
        };
        assert!(!format!("{params:?}").contains("sk-secret"));
        let test = ProvidersTestParams {
            api_key: Some("sk-secret".into()),
            ..Default::default()
        };
        assert!(!format!("{test:?}").contains("sk-secret"));
    }

    #[tokio::test]
    async fn testing_a_provider_lists_its_models_or_says_why_not() {
        let body = r#"{"data":[{"id":"m1"},{"id":"m2"}]}"#;
        let ok = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let denied =
            "HTTP/1.1 401 Unauthorized\r\ncontent-length: 2\r\nconnection: close\r\n\r\nno"
                .to_string();
        let (base, server) = serve(vec![ok, denied]).await;
        let dir = tempfile::tempdir().unwrap();
        let models = Models::new(dir.path().join("providers.json"), "m".into());
        let params = ProvidersTestParams {
            base_url: base.clone(),
            api_key: Some("sk-test".into()),
            ..Default::default()
        };
        let result = models.test_profile(&params).await;
        assert!(result.ok, "{result:?}");
        let ids: Vec<&str> = result.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["m1", "m2"]);
        assert_eq!(result.protocol, Some(ModelProtocol::Chat));
        let result = models.test_profile(&params).await;
        assert!(!result.ok);
        let error = result.error.unwrap();
        assert!(!error.contains("sk-test"), "{error}");
        let lines = server.await.unwrap();
        assert!(
            lines.iter().all(|line| line.starts_with("GET /v1/models")),
            "{lines:?}"
        );

        let bad = models
            .test_profile(&ProvidersTestParams {
                base_url: "nope".into(),
                ..Default::default()
            })
            .await;
        assert!(!bad.ok && bad.error.is_some());
    }

    /// Answers every request with the same error.
    struct Failing(LlmError);

    #[async_trait]
    impl LlmClient for Failing {
        async fn chat(
            &self,
            _request: ChatRequest,
            _deltas: UnboundedSender<(StreamChannel, String)>,
            _cancel: CancellationToken,
        ) -> std::result::Result<ChatResponse, LlmError> {
            Err(self.0.clone())
        }
    }

    async fn through_cloud_endpoint(error: LlmError) -> LlmError {
        let endpoint = CloudEndpoint {
            base_url: PAI_BASE_URL.into(),
            inner: Arc::new(Failing(error)),
        };
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        endpoint
            .chat(ChatRequest::default(), tx, CancellationToken::new())
            .await
            .unwrap_err()
    }

    #[tokio::test]
    async fn an_offline_cloud_endpoint_fails_at_once_and_points_at_local_models() {
        for transport in [
            "error sending request: dns error: failed to lookup address information: nodename nor servname provided, or not known",
            "error sending request: client error (Connect): tcp connect error: Network is unreachable (os error 51)",
            "error sending request: client error (Connect): tcp connect error: Connection refused (os error 61)",
        ] {
            let error = through_cloud_endpoint(LlmError::Transport(transport.into())).await;
            let LlmError::Unreachable(message) = &error else {
                panic!("expected Unreachable, got {error:?}");
            };
            assert!(!error.is_retryable());
            assert!(message.contains("pai.d1v.ai"), "{message}");
            assert!(message.contains("Model Providers"), "{message}");
            assert!(message.contains("http://localhost:11434/v1"), "{message}");
        }
    }

    #[tokio::test]
    async fn other_cloud_errors_pass_through() {
        let error = through_cloud_endpoint(LlmError::Http {
            status: 500,
            body: "boom".into(),
        })
        .await;
        assert!(matches!(error, LlmError::Http { status: 500, .. }));
        let error = through_cloud_endpoint(LlmError::Transport("stream ended early".into())).await;
        assert!(matches!(error, LlmError::Transport(_)));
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
            messages: vec![d1v_core::ChatMessage::user("x")],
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
        // A failure gives only the first model (no built-in list) and is not cached.
        let fallback = models
            .catalog(&base, "k3", CatalogApi::OpenAi, "kimi-k2.6")
            .await;
        assert_eq!(fallback, vec![entry("kimi-k2.6", None)]);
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

    #[tokio::test]
    async fn a_failed_refresh_keeps_the_last_good_model_list() {
        let list = r#"{"data":[{"id":"gpt-5"},{"id":"kimi-k2.6","name":"Kimi"}]}"#;
        let ok = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{list}",
            list.len()
        );
        let fail =
            "HTTP/1.1 500 Oops\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string();
        let (base, server) = serve(vec![ok, fail]).await;
        let dir = tempfile::tempdir().unwrap();
        let mut models = Models::new(dir.path().join("providers.json"), "kimi-k2.6".into());
        Arc::get_mut(&mut models).unwrap().catalog_ttl = Duration::ZERO;
        let expected = vec![
            entry("gpt-5", None),
            entry("kimi-k2.6", Some("Kimi".into())),
        ];
        assert_eq!(
            models.catalog(&base, "k1", CatalogApi::OpenAi, "").await,
            expected
        );
        // The refresh fails: the previous list stays instead of one default model.
        assert_eq!(
            models
                .catalog(&base, "k1", CatalogApi::OpenAi, "kimi-k2.6")
                .await,
            expected
        );
        assert_eq!(server.await.unwrap().len(), 2);
    }

    #[test]
    fn pai_picker_shows_the_newest_text_models() {
        let public = |id: &str, chat: bool, latest: bool| PublicModel {
            id: id.into(),
            chat,
            latest,
            free: id == "kimi-k2.6",
        };
        let catalog = vec![
            public("claude-opus-4-7", true, false),
            public("claude-opus-5-5", true, true),
            public("kimi-k2.6", true, false),
            public("kling-3.0", false, true),
        ];
        let ids = |models: Vec<ModelEntry>| -> Vec<String> {
            models.into_iter().map(|model| model.id).collect()
        };
        let listed = || {
            Some(vec![
                entry("claude-opus-4-7", None),
                entry("claude-opus-5-5", Some("Opus".into())),
                entry("kimi-k2.6", None),
                entry("kling-3.0", None),
                entry("@d1v/private-model", None),
            ])
        };
        // What the key may call, without older versions and non-text models; the default
        // model and models the catalog does not know stay.
        assert_eq!(
            ids(pai_picker_models(listed(), Some(&catalog), "kimi-k2.6")),
            ["claude-opus-5-5", "kimi-k2.6", "@d1v/private-model"]
        );
        // The catalog's free models are marked, in both shapes of the list.
        let free = |models: Vec<ModelEntry>| -> Vec<(String, bool)> {
            models.into_iter().map(|m| (m.id, m.free)).collect()
        };
        assert_eq!(
            free(pai_picker_models(listed(), Some(&catalog), "kimi-k2.6")),
            [
                ("claude-opus-5-5".to_string(), false),
                ("kimi-k2.6".to_string(), true),
                ("@d1v/private-model".to_string(), false)
            ]
        );
        // No catalog: the key's list as it is.
        assert_eq!(pai_picker_models(listed(), None, "").len(), 5);
        // No list from the key: the catalog itself.
        assert_eq!(
            ids(pai_picker_models(None, Some(&catalog), "")),
            ["claude-opus-5-5"]
        );
        // Neither: only the default model, and nothing when there is none.
        assert_eq!(ids(pai_picker_models(None, None, "m")), ["m"]);
        assert!(pai_picker_models(None, None, "").is_empty());
    }

    #[tokio::test]
    async fn the_public_catalog_is_read_without_a_key_and_cached() {
        let catalog = r#"{"data":[{"id":"a-1","kind":"text","apis":["chat"],"latest":false},{"id":"a-2","kind":"text","apis":["chat"],"latest":true},{"id":"img","kind":"image","apis":["images"],"latest":true}]}"#;
        let ok = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{catalog}",
            catalog.len()
        );
        let (base, server) = serve(vec![ok]).await;
        let dir = tempfile::tempdir().unwrap();
        let models = Models::new(dir.path().join("providers.json"), "a-1".into());
        // Fetched once, then served from the cache.
        let mut public = Vec::new();
        for _ in 0..3 {
            public = models.public_models(&base).await.expect("catalog");
        }
        let lines = server.await.unwrap();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("GET /api/public/models"), "{lines:?}");
        // The newest of the series, plus the default model; no image model.
        let listed = pai_picker_models(None, Some(&public), "a-1");
        let ids: Vec<&str> = listed.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, ["a-1", "a-2"]);
        // An endpoint that does not answer gives nothing, remembered as a miss.
        let missing = "http://127.0.0.1:1/v1";
        assert!(models.public_models(missing).await.is_none());
        let cache = models.public_catalog.lock().unwrap();
        assert!(cache[missing].1.is_none());
        assert!(cache[&base].1.is_some());
    }

    fn session(cwd: &Path, provider: Option<&str>, model: &str) -> SessionInfo {
        serde_json::from_value(serde_json::json!({
            "id": "ses_1", "title": "t", "cwd": cwd.to_string_lossy(),
            "state": "idle", "preset": "ask", "engine": "native",
            "provider": provider, "model": model,
            "color": 0, "last_seq": 0, "created_at": 0, "updated_at": 0,
        }))
        .unwrap()
    }

    /// A home with `providers.json` (profiles `a` and `b`, optionally `a` as default)
    /// and a folder that is its own repository, optionally with a PAI key.
    fn setup(default_profile: bool, folder_key: bool) -> (tempfile::TempDir, PathBuf, Arc<Models>) {
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join("folder");
        std::fs::create_dir_all(folder.join(".git")).unwrap();
        if folder_key {
            std::fs::write(folder.join(".env"), "D1V_PAI_API_KEY=folder-key\n").unwrap();
        }
        let profile = |id: &str| {
            serde_json::json!({"id": id, "name": id.to_uppercase(),
                "base_url": "http://127.0.0.1:1/v1", "api_key": "k", "models": ["pm"]})
        };
        std::fs::write(
            home.path().join("providers.json"),
            serde_json::json!({
                "default": default_profile.then_some("a"),
                "profiles": [profile("a"), profile("b")],
            })
            .to_string(),
        )
        .unwrap();
        let models = Models::new(home.path().join("providers.json"), "pai-default".into());
        (home, folder, models)
    }

    const ACCOUNT_KEY: &str = "sk-fake-account-key-0123456789";

    #[tokio::test]
    async fn resolution_order_ends_with_the_account_default() {
        let label = |resolved: Result<ResolvedModel>| {
            resolved
                .map(|model| (model.profile, model.model))
                .map_err(|error| error.to_string())
        };
        // Nothing configured: the no-model error.
        let (_home, folder, models) = setup(false, false);
        let error = label(models.resolve(&session(&folder, None, "")).await).unwrap_err();
        assert!(error.contains("no model is configured"), "{error}");

        // Only the account default: PAI on its key, with the PAI default model.
        models
            .set_default_env("prj_1", ACCOUNT_KEY, Some("http://127.0.0.1:1/v1/"))
            .unwrap();
        assert_eq!(
            label(models.resolve(&session(&folder, None, "")).await).unwrap(),
            (ACCOUNT_DEFAULT_LABEL.to_string(), "pai-default".to_string())
        );
        assert_eq!(
            label(models.resolve(&session(&folder, None, "gpt-4.1")).await).unwrap(),
            (ACCOUNT_DEFAULT_LABEL.to_string(), "gpt-4.1".to_string())
        );
        // A session's own profile wins over everything.
        assert_eq!(
            label(models.resolve(&session(&folder, Some("b"), "")).await).unwrap(),
            ("B".to_string(), "pm".to_string())
        );

        // A global default profile comes before the account default.
        let (_home, folder, models) = setup(true, false);
        models.set_default_env("prj_1", ACCOUNT_KEY, None).unwrap();
        assert_eq!(
            label(models.resolve(&session(&folder, None, "")).await)
                .unwrap()
                .0,
            "A"
        );

        // The folder's key comes before both.
        let (_home, folder, models) = setup(true, true);
        models.set_default_env("prj_1", ACCOUNT_KEY, None).unwrap();
        assert_eq!(
            label(models.resolve(&session(&folder, None, "")).await)
                .unwrap()
                .0,
            "PAI"
        );

        // Cleared: back to the error.
        let (_home, folder, models) = setup(false, false);
        models.set_default_env("prj_1", ACCOUNT_KEY, None).unwrap();
        models.clear_default_env().unwrap();
        models.clear_default_env().unwrap();
        assert!(
            label(models.resolve(&session(&folder, None, "")).await)
                .unwrap_err()
                .contains("no model is configured")
        );
    }

    #[test]
    fn the_account_file_is_private_and_status_hides_the_key() {
        let (home, _folder, models) = setup(false, false);
        assert_eq!(models.account_status(), AccountStatusResult::default());
        assert_eq!(
            serde_json::to_value(models.account_status()).unwrap(),
            serde_json::json!({"default_env": null})
        );
        for empty in ["", "  "] {
            let error = models.set_default_env("prj_1", empty, None).unwrap_err();
            assert!(matches!(error, CoreError::Invalid(_)), "{error}");
        }
        assert!(!home.path().join("account.json").exists());

        models.set_default_env("prj_1", ACCOUNT_KEY, None).unwrap();
        let path = home.path().join("account.json");
        assert_private(&path);
        let status = serde_json::to_value(models.account_status()).unwrap();
        assert_eq!(
            status,
            serde_json::json!({"default_env": {"project_id": "prj_1"}})
        );
        assert!(!format!("{:?}", models.load_account()).contains(ACCOUNT_KEY));

        // Replaced atomically: no temporary file is left behind.
        models
            .set_default_env("prj_2", ACCOUNT_KEY, Some("http://x.test/v1"))
            .unwrap();
        let names: Vec<String> = std::fs::read_dir(home.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains("account"))
            .collect();
        assert_eq!(names, vec!["account.json".to_string()]);
        assert_eq!(
            serde_json::to_value(models.account_status()).unwrap(),
            serde_json::json!({"default_env": {"project_id": "prj_2", "base_url": "http://x.test/v1"}})
        );
    }

    #[tokio::test]
    async fn list_offers_pai_through_the_account_default() {
        let pai = |list: &ModelsListResult| list.providers[0].clone();
        let (_home, folder, models) = setup(false, false);
        let cwd = folder.to_string_lossy().into_owned();

        // Nothing: PAI unavailable, with a reason.
        let list = models.list(Some(&cwd)).await;
        assert!(!pai(&list).available && pai(&list).reason.is_some());
        assert!(!pai(&list).account_default);
        let json = serde_json::to_value(&list).unwrap();
        assert!(
            json["providers"][0].get("account_default").is_none(),
            "{json}"
        );

        // The account default makes PAI available and the default.
        models
            .set_default_env("prj_1", ACCOUNT_KEY, Some("http://127.0.0.1:1/v1"))
            .unwrap();
        for cwd in [Some(cwd.as_str()), None] {
            let list = models.list(cwd).await;
            assert!(pai(&list).available && pai(&list).account_default);
            assert_eq!(pai(&list).reason, None);
            assert!(!pai(&list).models.is_empty());
            assert_eq!(list.default.provider, None);
            assert_eq!(list.default.model, "pai-default");
            let json = serde_json::to_value(&list).unwrap();
            assert_eq!(json["providers"][0]["account_default"], true);
            assert!(!json.to_string().contains(ACCOUNT_KEY));
        }

        // A default profile still comes first; PAI stays available on the account key.
        let (_home, folder, models) = setup(true, false);
        models
            .set_default_env("prj_1", ACCOUNT_KEY, Some("http://127.0.0.1:1/v1"))
            .unwrap();
        let list = models.list(Some(&folder.to_string_lossy())).await;
        assert_eq!(list.default.provider.as_deref(), Some("a"));
        assert!(pai(&list).available && pai(&list).account_default);

        // The folder's key: PAI, not through the account.
        let (_home, folder, models) = setup(true, true);
        models.set_default_env("prj_1", ACCOUNT_KEY, None).unwrap();
        std::fs::write(
            folder.join(".env"),
            "D1V_PAI_API_KEY=folder-key\nD1V_PAI_BASE_URL=http://127.0.0.1:1/v1\n",
        )
        .unwrap();
        let list = models.list(Some(&folder.to_string_lossy())).await;
        assert!(pai(&list).available && !pai(&list).account_default);
        assert_eq!(list.default.provider, None);
    }
}

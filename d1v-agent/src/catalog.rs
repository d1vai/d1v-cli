//! The model list of an endpoint (`GET {base}/models`), for the app's model picker.
//!
//! One request, no retries and no caching here: the daemon caches the result. The key
//! is sent as the endpoint expects it and never appears in an error.

use std::time::Duration;

use serde_json::Value;

/// How the list is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CatalogApi {
    /// OpenAI-compatible: `GET {base}/models` with `Authorization: Bearer`.
    OpenAi,
    /// Anthropic: `GET {base}/v1/models` (`{base}/models` when the base ends in `/v1`),
    /// the key in `x-api-key`, or as a bearer token when `bearer` is set.
    Anthropic { bearer: bool },
}

/// A model the endpoint lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedModel {
    pub id: String,
    /// `display_name` (Anthropic) or `name`, when the endpoint gives one.
    pub name: Option<String>,
}

fn models_url(base_url: &str, api: CatalogApi) -> String {
    let base = base_url.trim_end_matches('/');
    match api {
        CatalogApi::OpenAi => format!("{base}/models"),
        CatalogApi::Anthropic { .. } if base.ends_with("/v1") => format!("{base}/models"),
        CatalogApi::Anthropic { .. } => format!("{base}/v1/models"),
    }
}

/// Lists the models of an endpoint. Errors are short descriptions without the key.
pub async fn list_models(
    base_url: &str,
    api_key: &str,
    api: CatalogApi,
    timeout: Duration,
) -> Result<Vec<ListedModel>, String> {
    let mut builder = reqwest::Client::builder()
        .timeout(timeout)
        .connect_timeout(timeout);
    // A server on this Mac or the LAN is never behind the system proxy.
    if crate::address::is_local_address(base_url) {
        builder = builder.no_proxy();
    }
    let http = builder
        .build()
        .map_err(|error| format!("could not build the HTTP client: {error}"))?;
    let mut request = http.get(models_url(base_url, api));
    match api {
        CatalogApi::OpenAi => {
            if !api_key.is_empty() {
                request = request.bearer_auth(api_key);
            }
        }
        CatalogApi::Anthropic { bearer } => {
            request = request.header(
                "anthropic-version",
                crate::anthropic::DEFAULT_ANTHROPIC_VERSION,
            );
            if !api_key.is_empty() {
                request = if bearer {
                    request.bearer_auth(api_key)
                } else {
                    request.header("x-api-key", api_key)
                };
            }
        }
    }
    // `without_url`: reqwest errors name the URL, which is fine, but never the headers.
    let response = request
        .send()
        .await
        .map_err(|error| format!("request failed: {}", error.without_url()))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("the endpoint answered {}", status.as_u16()));
    }
    let body: Value = response
        .json()
        .await
        .map_err(|_| "the endpoint did not answer with JSON".to_string())?;
    parse_models(&body).ok_or_else(|| "the endpoint did not answer with a model list".into())
}

/// `{"data": [{"id": ..., "display_name"|"name": ...}]}`; also a bare array.
pub fn parse_models(body: &Value) -> Option<Vec<ListedModel>> {
    let items = body
        .get("data")
        .or_else(|| body.get("models"))
        .unwrap_or(body)
        .as_array()?;
    let mut models: Vec<ListedModel> = items
        .iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?.trim();
            if id.is_empty() {
                return None;
            }
            let name = ["display_name", "name"]
                .iter()
                .find_map(|field| item.get(*field).and_then(Value::as_str))
                .map(str::trim)
                .filter(|name| !name.is_empty() && *name != id)
                .map(str::to_string);
            Some(ListedModel {
                id: id.to_string(),
                name,
            })
        })
        .collect();
    let mut seen = std::collections::HashSet::new();
    models.retain(|model| seen.insert(model.id.clone()));
    Some(models)
}

/// A model in PAI's public catalog (`GET {origin}/api/public/models`, no key).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicModel {
    pub id: String,
    /// A text model that answers chat requests (not image, video, audio or embeddings).
    pub chat: bool,
    /// The newest of its series (`claude-opus-5-5`, not `claude-opus-4-7`).
    pub latest: bool,
    /// Listed as free of charge (`"free": true`).
    pub free: bool,
}

/// `https://pai.d1v.ai/v1` gives `https://pai.d1v.ai/api/public/models`.
pub fn public_models_url(base_url: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    let origin = base.strip_suffix("/v1").unwrap_or(base);
    format!("{origin}/api/public/models")
}

/// PAI's public catalog: every model it offers, with its kind and whether it is the
/// newest of its series. Needs no key.
pub async fn list_public_models(
    base_url: &str,
    timeout: Duration,
) -> Result<Vec<PublicModel>, String> {
    let mut builder = reqwest::Client::builder()
        .timeout(timeout)
        .connect_timeout(timeout);
    if crate::address::is_local_address(base_url) {
        builder = builder.no_proxy();
    }
    let http = builder
        .build()
        .map_err(|error| format!("could not build the HTTP client: {error}"))?;
    let response = http
        .get(public_models_url(base_url))
        .send()
        .await
        .map_err(|error| format!("request failed: {}", error.without_url()))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("the catalog answered {}", status.as_u16()));
    }
    let body: Value = response
        .json()
        .await
        .map_err(|_| "the catalog did not answer with JSON".to_string())?;
    parse_public_models(&body).ok_or_else(|| "the catalog did not answer with a model list".into())
}

/// `{"data": [{"id", "kind", "apis", "latest"}]}`. A missing `kind` is text, a missing
/// `apis` answers chat and a missing `latest` is the newest, as older catalogs had none.
pub fn parse_public_models(body: &Value) -> Option<Vec<PublicModel>> {
    const CHAT_APIS: [&str; 3] = ["chat", "responses", "messages"];
    let items = body.get("data")?.as_array()?;
    let mut models: Vec<PublicModel> = items
        .iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?.trim();
            if id.is_empty() {
                return None;
            }
            let text = item
                .get("kind")
                .and_then(Value::as_str)
                .is_none_or(|kind| kind == "text");
            let answers_chat = item
                .get("apis")
                .and_then(Value::as_array)
                .is_none_or(|apis| {
                    apis.is_empty()
                        || apis
                            .iter()
                            .filter_map(Value::as_str)
                            .any(|api| CHAT_APIS.contains(&api))
                });
            Some(PublicModel {
                id: id.to_string(),
                chat: text && answers_chat,
                latest: item.get("latest").and_then(Value::as_bool) != Some(false),
                free: item.get("free").and_then(Value::as_bool) == Some(true),
            })
        })
        .collect();
    let mut seen = std::collections::HashSet::new();
    models.retain(|model| seen.insert(model.id.clone()));
    Some(models)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn public_catalog_url_and_fields() {
        assert_eq!(
            public_models_url("https://pai.d1v.ai/v1/"),
            "https://pai.d1v.ai/api/public/models"
        );
        assert_eq!(
            public_models_url("http://127.0.0.1:8799"),
            "http://127.0.0.1:8799/api/public/models"
        );
        let body = json!({"data":[
            {"id":"claude-opus-4-7","kind":"text","apis":["chat","messages"],"latest":false},
            {"id":"claude-opus-5-5","kind":"text","apis":["chat","messages"],"latest":true},
            {"id":"kling-3.0","kind":"video","apis":["videos"],"latest":true},
            {"id":"embed-x","kind":"text","apis":["embeddings"]},
            {"id":"old-catalog-model"},
            {"id":"claude-opus-5-5"},
            {"id":" "}
        ]});
        let models = parse_public_models(&body).unwrap();
        let summary: Vec<(&str, bool, bool)> = models
            .iter()
            .map(|m| (m.id.as_str(), m.chat, m.latest))
            .collect();
        assert_eq!(
            summary,
            [
                ("claude-opus-4-7", true, false),
                ("claude-opus-5-5", true, true),
                ("kling-3.0", false, true),
                ("embed-x", false, true),
                ("old-catalog-model", true, true),
            ]
        );
        let free = parse_public_models(&json!({"data":[
            {"id":"a","free":true},{"id":"b","free":false},{"id":"c"}
        ]}))
        .unwrap();
        assert_eq!(
            free.iter().map(|m| m.free).collect::<Vec<_>>(),
            [true, false, false]
        );
        assert!(parse_public_models(&json!({"error":"x"})).is_none());
        assert!(parse_public_models(&json!([{"id":"a"}])).is_none());
    }

    #[test]
    fn urls_per_api() {
        assert_eq!(
            models_url("https://pai.d1v.ai/v1/", CatalogApi::OpenAi),
            "https://pai.d1v.ai/v1/models"
        );
        assert_eq!(
            models_url(
                "https://api.anthropic.com",
                CatalogApi::Anthropic { bearer: false }
            ),
            "https://api.anthropic.com/v1/models"
        );
        assert_eq!(
            models_url(
                "https://x.test/anthropic/v1",
                CatalogApi::Anthropic { bearer: true }
            ),
            "https://x.test/anthropic/v1/models"
        );
    }

    #[test]
    fn parses_openai_and_anthropic_lists() {
        let openai = json!({"object":"list","data":[{"id":"gpt-5","object":"model"},{"id":"gpt-5"},{"id":""}]});
        assert_eq!(
            parse_models(&openai).unwrap(),
            vec![ListedModel {
                id: "gpt-5".into(),
                name: None
            }]
        );
        let anthropic = json!({"data":[{"id":"claude-opus-4-6","display_name":"Claude Opus 4.6"}],"has_more":false});
        assert_eq!(
            parse_models(&anthropic).unwrap()[0].name.as_deref(),
            Some("Claude Opus 4.6")
        );
        assert!(parse_models(&json!({"error":"nope"})).is_none());
    }
}

/// Whether a model accepts pictures in its input. A conservative guess from the name: a
/// text-only model rejects the whole request when it is sent one, so unknown names get none.
pub fn supports_images(model: &str) -> bool {
    let name = model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase();
    name.starts_with("claude")
        || name.starts_with("gemini")
        || name.starts_with("gpt-4o")
        || name.starts_with("gpt-4.1")
        || name.starts_with("gpt-5")
        || name.starts_with("gpt-6")
        || name.starts_with("o1")
        || name.starts_with("o3")
        || name.starts_with("o4")
        || name.contains("vision")
        || name.contains("-vl")
        // What Claude Code calls its models, and the choice of a local agent itself. One that
        // cannot take a picture says so to the model instead of sending it.
        || matches!(name.as_str(), "sonnet" | "opus" | "haiku" | "default")
}

/// Models known to read PDF documents sent inline (Claude, Gemini and OpenAI's
/// multimodal families); others get a note instead.
pub fn supports_pdf(model: &str) -> bool {
    let name = model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase();
    supports_images(model) && !name.contains("vision") && !name.contains("-vl")
}

#[cfg(test)]
mod image_tests {
    use super::supports_images;

    #[test]
    fn only_known_multimodal_families_get_pictures() {
        for model in [
            "claude-sonnet-4-5",
            "anthropic/claude-opus-4-1",
            "gpt-5.1",
            "gpt-6-luna",
            "sonnet",
            "default",
            "o4-mini",
            "gemini-2.5-pro",
            "qwen-vl-max",
        ] {
            assert!(supports_images(model), "{model}");
        }
        for model in [
            "kimi-k2.6",
            "deepseek-chat",
            "d1v-coder",
            "qwen3-coder",
            "fake-model",
        ] {
            assert!(!supports_images(model), "{model}");
        }
    }
}

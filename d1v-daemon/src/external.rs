//! Tools offered by connected clients: Chrome, the simulator, desktop control.
//!
//! Providers in [`INTERNAL_PROVIDERS`] serve the daemon itself (the app's on-device
//! title generator): their tools are never offered to, or callable by, a model.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use d1v_agent::title::TITLER_PROVIDER;
use d1v_core::{CoreError, ExternalTools, Result};
use d1v_proto::{ProviderCall, ProviderResult, ProvidersRegisterParams, ToolDescriptor, provider};
use serde_json::{Value, json};

use crate::hub::Hub;

/// Providers whose tools only the daemon calls.
pub const INTERNAL_PROVIDERS: &[&str] = &[TITLER_PROVIDER];

/// The argument that picks one of several instances, offered only when there are several.
const PICK: &str = "browser";

struct Registered {
    conn_id: u64,
    /// Stays the same when the instance connects again.
    id: String,
    /// What the user calls it, e.g. "Microsoft Edge"; empty for a provider that is alone.
    label: String,
    tools: Vec<ToolDescriptor>,
}

pub struct Externals {
    hub: Arc<Hub>,
    /// Every connection of each provider, the one used most recently last.
    providers: Mutex<HashMap<String, Vec<Registered>>>,
    /// The instance each session is working in, as (id, label) by (session, provider): a
    /// task stays in one browser, whose tabs it knows.
    bound: Mutex<HashMap<(String, String), (String, String)>>,
    timeout: Duration,
}

impl Externals {
    pub fn new(hub: Arc<Hub>) -> Arc<Self> {
        Arc::new(Self {
            hub,
            providers: Mutex::default(),
            bound: Mutex::default(),
            timeout: Duration::from_secs(120),
        })
    }

    /// Registers, or registers again, one connection's tools. Several connections of a
    /// provider live side by side; registering makes one the most recently used.
    pub fn register(&self, conn_id: u64, params: ProvidersRegisterParams) {
        let mut providers = self.providers.lock().unwrap();
        let entries = providers.entry(params.provider).or_default();
        // The same browser connecting again replaces what it left behind.
        let id = params
            .instance_id
            .unwrap_or_else(|| format!("connection {conn_id}"));
        entries.retain(|entry| entry.conn_id != conn_id && entry.id != id);
        entries.push(Registered {
            conn_id,
            id,
            label: params.instance.unwrap_or_default(),
            tools: params.tools,
        });
    }

    /// The connected instances of `provider`, by the names a model picks them by.
    pub fn instances(&self, provider: &str) -> Vec<String> {
        let providers = self.providers.lock().unwrap();
        let entries: Vec<&Registered> = providers.get(provider).into_iter().flatten().collect();
        let mut names: Vec<String> = labels(&entries).into_iter().map(|(_, name)| name).collect();
        let unnamed = entries.len() - names.len();
        names.extend(std::iter::repeat_n("Browser".to_string(), unnamed));
        names
    }

    /// True when `provider` is registered and offers `tool`.
    pub fn has_tool(&self, provider: &str, tool: &str) -> bool {
        self.providers
            .lock()
            .unwrap()
            .get(provider)
            .into_iter()
            .flatten()
            .any(|entry| entry.tools.iter().any(|known| known.name == tool))
    }

    /// Calls a tool of one named provider, internal ones included, with its own timeout.
    pub async fn call_provider(
        &self,
        provider: &str,
        call: ProviderCall,
        timeout: Duration,
    ) -> Result<ProviderResult> {
        let conn_id = {
            let providers = self.providers.lock().unwrap();
            providers
                .get(provider)
                .into_iter()
                .flatten()
                .rev()
                .find(|entry| entry.tools.iter().any(|tool| tool.name == call.tool))
                .map(|entry| entry.conn_id)
        };
        self.send(conn_id, call, timeout).await
    }

    async fn send(
        &self,
        conn_id: Option<u64>,
        call: ProviderCall,
        timeout: Duration,
    ) -> Result<ProviderResult> {
        let conn = conn_id
            .and_then(|id| self.hub.get(id))
            .ok_or_else(|| CoreError::Unavailable(format!("{} is not connected", call.tool)))?;
        let params = serde_json::to_value(&call).map_err(|e| CoreError::Other(e.to_string()))?;
        let value = conn.request(provider::CALL, params, timeout).await?;
        serde_json::from_value(value).map_err(|e| CoreError::Other(e.to_string()))
    }

    pub fn drop_connection(&self, conn_id: u64) {
        self.providers.lock().unwrap().retain(|_, entries| {
            entries.retain(|entry| entry.conn_id != conn_id);
            !entries.is_empty()
        });
    }

    /// The connection that serves `call`: the instance the call names, else the one the
    /// session is in, else the most recently used. When the session's own has gone the
    /// call fails instead of acting in another browser, where its tabs and element refs
    /// mean something else; the next call starts over.
    fn route(&self, call: &mut ProviderCall) -> Result<Option<u64>> {
        let wanted = call
            .arguments
            .as_object_mut()
            .and_then(|arguments| arguments.remove(PICK))
            .and_then(|value| value.as_str().map(str::to_lowercase))
            .filter(|value| !value.is_empty());
        let providers = self.providers.lock().unwrap();
        let mut bound = self.bound.lock().unwrap();
        for (provider, entries) in providers.iter() {
            if INTERNAL_PROVIDERS.contains(&provider.as_str()) {
                continue;
            }
            let offering: Vec<&Registered> = entries
                .iter()
                .filter(|entry| entry.tools.iter().any(|tool| tool.name == call.tool))
                .collect();
            let Some(latest) = offering.last() else {
                continue;
            };
            let key = (call.session_id.to_string(), provider.clone());
            let names = labels(&offering);
            let chosen = if let Some(wanted) = wanted {
                let lower: Vec<String> =
                    names.iter().map(|(_, name)| name.to_lowercase()).collect();
                let found = lower
                    .iter()
                    .position(|name| *name == wanted)
                    .or_else(|| lower.iter().position(|name| name.contains(&wanted)));
                match found {
                    Some(index) => names[index].0,
                    None => {
                        let known: Vec<&str> =
                            names.iter().map(|(_, name)| name.as_str()).collect();
                        return Err(CoreError::Unavailable(format!(
                            "no connected browser is called \"{wanted}\"; connected: {}",
                            known.join(", ")
                        )));
                    }
                }
            } else if let Some((id, label)) = bound.get(&key).cloned() {
                match offering.iter().find(|entry| entry.id == id) {
                    Some(entry) => entry,
                    None => {
                        bound.remove(&key);
                        return Err(CoreError::Unavailable(format!(
                            "{label}, where this task was working, is no longer connected, so \
                             nothing was done. The next call starts in {}: list its tabs first.",
                            latest.label
                        )));
                    }
                }
            } else {
                latest
            };
            bound.insert(key, (chosen.id.clone(), chosen.label.clone()));
            return Ok(Some(chosen.conn_id));
        }
        Ok(None)
    }
}

#[async_trait]
impl ExternalTools for Externals {
    fn browser_connected(&self) -> bool {
        let providers = self.providers.lock().unwrap();
        providers.contains_key(crate::chrome::PROVIDER)
    }

    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let providers = self.providers.lock().unwrap();
        providers
            .iter()
            .filter(|(name, _)| !INTERNAL_PROVIDERS.contains(&name.as_str()))
            .flat_map(|(_, entries)| {
                let offering: Vec<&Registered> = entries
                    .iter()
                    .filter(|entry| !entry.tools.is_empty())
                    .collect();
                let names: Vec<String> = labels(&offering)
                    .into_iter()
                    .map(|(_, name)| name)
                    .collect();
                let mut tools = offering
                    .last()
                    .map(|entry| entry.tools.clone())
                    .unwrap_or_default();
                if names.len() > 1 {
                    tools.iter_mut().for_each(|tool| offer_pick(tool, &names));
                }
                tools
            })
            .collect()
    }

    async fn call(&self, mut call: ProviderCall) -> Result<ProviderResult> {
        let conn_id = self.route(&mut call)?;
        self.send(conn_id, call, self.timeout).await
    }
}

/// The named instances with a name of their own each ("Google Chrome", "Google Chrome 2"
/// for a second profile), in an order that does not change as the user switches windows.
fn labels<'a>(entries: &[&'a Registered]) -> Vec<(&'a Registered, String)> {
    let mut named: Vec<&Registered> = entries
        .iter()
        .copied()
        .filter(|entry| !entry.label.is_empty())
        .collect();
    named.sort_by(|a, b| (&a.label, &a.id).cmp(&(&b.label, &b.id)));
    let mut out: Vec<(&Registered, String)> = Vec::new();
    for entry in named {
        let same = out
            .iter()
            .filter(|(other, _)| other.label == entry.label)
            .count();
        let name = match same {
            0 => entry.label.clone(),
            n => format!("{} {}", entry.label, n + 1),
        };
        out.push((entry, name));
    }
    out
}

fn offer_pick(tool: &mut ToolDescriptor, names: &[String]) {
    if let Some(properties) = tool
        .parameters
        .get_mut("properties")
        .and_then(Value::as_object_mut)
    {
        properties.insert(
            PICK.into(),
            json!({
                "type": "string",
                "enum": names,
                "description": "Only when the user names a browser. Otherwise leave it out: the task stays in the one it started in.",
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool() -> Vec<ToolDescriptor> {
        vec![ToolDescriptor {
            name: "chrome_click".into(),
            description: String::new(),
            parameters: json!({"type": "object", "properties": {}}),
            read_only: false,
        }]
    }

    fn call(session: &str, arguments: Value) -> ProviderCall {
        ProviderCall {
            session_id: session.into(),
            tool: "chrome_click".into(),
            arguments,
        }
    }

    #[test]
    fn a_task_stays_in_its_browser_and_new_ones_start_in_the_latest() {
        let externals = Externals::new(Hub::new());
        let register = |conn, id: &str, name: &str| {
            externals.register(
                conn,
                ProvidersRegisterParams {
                    provider: "chrome".into(),
                    tools: tool(),
                    instance: Some(name.into()),
                    instance_id: Some(id.into()),
                },
            )
        };
        let used = |session: &str, arguments: Value| {
            let mut call = call(session, arguments);
            let conn = externals
                .route(&mut call)
                .map_err(|error| error.to_string());
            assert!(call.arguments.get(PICK).is_none());
            conn.map(Option::unwrap)
        };
        let offered = || externals.descriptors()[0].parameters["properties"][PICK]["enum"].clone();

        register(1, "c", "Google Chrome");
        assert!(offered().is_null(), "one browser: nothing to pick");
        assert_eq!(used("a", json!({})), Ok(1));
        register(2, "e", "Microsoft Edge");
        assert_eq!(offered(), json!(["Google Chrome", "Microsoft Edge"]));
        assert_eq!(used("a", json!({})), Ok(1), "the task moved by itself");
        assert_eq!(used("b", json!({})), Ok(2));
        assert_eq!(used("a", json!({"browser": "edge"})), Ok(2));
        assert_eq!(used("a", json!({})), Ok(2));
        assert!(used("a", json!({"browser": "safari"})).is_err());

        // Focusing Chrome makes it the one new tasks start in, and changes no tool.
        register(1, "c", "Google Chrome");
        assert_eq!(offered(), json!(["Google Chrome", "Microsoft Edge"]));
        assert_eq!(used("c", json!({})), Ok(1));

        // Edge connecting again is still the same browser.
        externals.drop_connection(2);
        register(3, "e", "Microsoft Edge");
        assert_eq!(used("a", json!({})), Ok(3));

        // Edge closing never makes a call act in Chrome unasked.
        externals.drop_connection(3);
        assert!(used("a", json!({})).unwrap_err().contains("Microsoft Edge"));
        assert_eq!(used("a", json!({})), Ok(1));

        // A second profile gets a name of its own.
        register(4, "d", "Google Chrome");
        assert_eq!(offered(), json!(["Google Chrome", "Google Chrome 2"]));
        assert_eq!(used("a", json!({"browser": "google chrome 2"})), Ok(4));
        assert_eq!(used("a", json!({})), Ok(4));
    }
}

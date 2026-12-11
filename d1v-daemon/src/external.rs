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
use d1v_proto::{ProviderCall, ProviderResult, ToolDescriptor, provider};

use crate::hub::Hub;

/// Providers whose tools only the daemon calls.
pub const INTERNAL_PROVIDERS: &[&str] = &[TITLER_PROVIDER];

struct Registered {
    conn_id: u64,
    tools: Vec<ToolDescriptor>,
}

pub struct Externals {
    hub: Arc<Hub>,
    providers: Mutex<HashMap<String, Registered>>,
    timeout: Duration,
}

impl Externals {
    pub fn new(hub: Arc<Hub>) -> Arc<Self> {
        Arc::new(Self {
            hub,
            providers: Mutex::default(),
            timeout: Duration::from_secs(120),
        })
    }

    /// The newest registration of a provider replaces the previous one.
    pub fn register(&self, conn_id: u64, provider: String, tools: Vec<ToolDescriptor>) {
        self.providers
            .lock()
            .unwrap()
            .insert(provider, Registered { conn_id, tools });
    }

    /// True when `provider` is registered and offers `tool`.
    pub fn has_tool(&self, provider: &str, tool: &str) -> bool {
        self.providers
            .lock()
            .unwrap()
            .get(provider)
            .is_some_and(|entry| entry.tools.iter().any(|known| known.name == tool))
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
                .filter(|entry| entry.tools.iter().any(|tool| tool.name == call.tool))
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
        self.providers
            .lock()
            .unwrap()
            .retain(|_, entry| entry.conn_id != conn_id);
    }
}

#[async_trait]
impl ExternalTools for Externals {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let providers = self.providers.lock().unwrap();
        providers
            .iter()
            .filter(|(name, _)| !INTERNAL_PROVIDERS.contains(&name.as_str()))
            .flat_map(|(_, entry)| entry.tools.iter().cloned())
            .collect()
    }

    async fn call(&self, call: ProviderCall) -> Result<ProviderResult> {
        let conn_id = {
            let providers = self.providers.lock().unwrap();
            providers
                .iter()
                .filter(|(name, _)| !INTERNAL_PROVIDERS.contains(&name.as_str()))
                .find(|(_, entry)| entry.tools.iter().any(|tool| tool.name == call.tool))
                .map(|(_, entry)| entry.conn_id)
        };
        self.send(conn_id, call, self.timeout).await
    }
}

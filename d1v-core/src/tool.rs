use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

use async_trait::async_trait;
use d1v_proto::{PermissionPreset, SessionId, ToolDescriptor, ToolStatus, TurnId};
use serde_json::Value;

use crate::{CancellationToken, ImagePart, Services};

/// What one tool call knows about where it runs.
#[derive(Clone)]
pub struct ToolContext {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    /// `["main"]`, or `["main", "explore#2"]` inside a subagent.
    pub agent_path: Vec<String>,
    pub cwd: PathBuf,
    pub preset: PermissionPreset,
    /// False for read-only subagents: tools that change anything must refuse.
    pub may_write: bool,
    pub cancel: CancellationToken,
    pub services: Services,
}

impl ToolContext {
    /// The session's permission preset as stored now, so a change the user makes during
    /// a turn applies to the next tool call. Falls back to the preset the call started
    /// with when the session cannot be read.
    pub fn current_preset(&self) -> PermissionPreset {
        self.services
            .store
            .session(&self.session_id)
            .map(|session| session.preset)
            .unwrap_or(self.preset)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolOutput {
    pub status: ToolStatus,
    /// What the model sees.
    pub output: String,
    /// Structured extras for clients; never shown to the model. A `truncated` key
    /// (true or false) says the tool already fitted its output to the model and the
    /// generic output cap leaves it alone.
    pub detail: Option<Value>,
    /// A picture or PDF for the model, attached to the result when the model accepts it.
    pub image: Option<ImagePart>,
}

impl ToolOutput {
    pub fn ok(output: impl Into<String>) -> Self {
        Self {
            status: ToolStatus::Ok,
            output: output.into(),
            detail: None,
            image: None,
        }
    }

    pub fn error(output: impl Into<String>) -> Self {
        Self {
            status: ToolStatus::Error,
            output: output.into(),
            detail: None,
            image: None,
        }
    }

    pub fn denied(output: impl Into<String>) -> Self {
        Self {
            status: ToolStatus::Denied,
            output: output.into(),
            detail: None,
            image: None,
        }
    }

    pub fn with_detail(mut self, detail: Value) -> Self {
        self.detail = Some(detail);
        self
    }

    pub fn with_image(mut self, image: ImagePart) -> Self {
        self.image = Some(image);
        self
    }
}

/// One capability the model can call. A tool asks for approval itself, through
/// `ctx.services.approver`, before it has any effect; the registry does not.
#[async_trait]
pub trait Tool: Send + Sync {
    fn descriptor(&self) -> ToolDescriptor;
    /// Never panics and never returns an error type: a failure is a `ToolOutput` the
    /// model can read and act on.
    async fn call(&self, ctx: &ToolContext, arguments: Value) -> ToolOutput;
}

/// The tools of one agent, by name.
#[derive(Clone, Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.descriptor().name, tool);
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    pub fn descriptors(&self) -> Vec<ToolDescriptor> {
        self.tools.values().map(|tool| tool.descriptor()).collect()
    }

    /// A copy holding only the tools `keep` accepts.
    pub fn filtered(&self, keep: impl Fn(&ToolDescriptor) -> bool) -> Self {
        Self {
            tools: self
                .tools
                .iter()
                .filter(|(_, tool)| keep(&tool.descriptor()))
                .map(|(name, tool)| (name.clone(), tool.clone()))
                .collect(),
        }
    }
}

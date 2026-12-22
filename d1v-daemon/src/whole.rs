//! What an agent that runs whole turns of its own has to bring for [`crate::acp_agents`]: how it
//! is started and, if it does not serve the Agent Client Protocol, how its frames translate.
use d1v_proto::PermissionPreset;
use serde_json::Value;
use std::path::Path;

/// How one process of an agent is started.
pub struct Launch<'a> {
    /// The session's folder.
    pub cwd: &'a Path,
    pub preset: PermissionPreset,
    /// A folder for what the agent would keep: nobody continues that conversation.
    pub aside: Option<&'a Path>,
    /// `default` for the agent's own choice.
    pub model: &'a str,
    /// The conversation it goes on with, for agents that need to know when they start.
    pub resume: Option<&'a str>,
    /// D1V's tools as servers of the Model Context Protocol, in the form of `session/new`:
    /// `{"name","command","args":[],"env":[{"name","value"}]}`. Sent there as well.
    pub tools: &'a [Value],
}

/// Frames to pass on after one has been translated.
#[derive(Debug, Default, PartialEq)]
pub struct Frames {
    pub to_agent: Vec<Value>,
    pub to_client: Vec<Value>,
}

/// One connection's translation between an agent's own protocol and the Agent Client Protocol.
pub trait Dialect: Send {
    /// A frame for the agent. For `session/cancel` the first frame returned stops the turn.
    fn outgoing(&mut self, frame: Value) -> Frames;
    /// A frame from the agent.
    fn incoming(&mut self, frame: Value) -> Frames;
}

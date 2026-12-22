//! ACP sessions are scoped to one D1V step. Never send a prompt until the
//! selected model has been accepted. D1V, not a second tool host, owns approvals.
use crate::local_agents::{Input, error, failed};
use d1v_core::LlmError;
use serde_json::{Value, json};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout},
};

struct Agent {
    _child: Child,
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
    session: Value,
    text: String,
    /// It takes pictures in a prompt.
    pictures: bool,
}

impl Agent {
    async fn open(bin: &Path, cwd: &Path, copilot: bool) -> Result<Self, LlmError> {
        let mut cmd = crate::local_agents::command(bin);
        if copilot {
            // The empty value: without the `=` the list is ignored and every tool offered.
            cmd.args(["--acp", "--disable-builtin-mcps", "--available-tools="]);
        } else {
            cmd.arg("acp");
        }
        let mut child = cmd
            .current_dir(cwd)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| error())?;
        let mut agent = Self {
            input: child.stdin.take().ok_or_else(error)?,
            output: BufReader::new(child.stdout.take().ok_or_else(error)?).lines(),
            _child: child,
            session: Value::Null,
            text: String::new(),
            pictures: false,
        };
        let about = agent
            .call(
                1,
                "initialize",
                json!({"protocolVersion":1,"clientCapabilities":{}}),
            )
            .await?;
        agent.pictures = about["agentCapabilities"]["promptCapabilities"]["image"] == true;
        agent.session = agent
            .call(2, "session/new", json!({"cwd":cwd,"mcpServers":[]}))
            .await?;
        Ok(agent)
    }
    async fn write(&mut self, msg: Value) -> Result<(), LlmError> {
        self.input
            .write_all(format!("{msg}\n").as_bytes())
            .await
            .map_err(|_| error())
    }
    async fn call(&mut self, id: u32, method: &str, params: Value) -> Result<Value, LlmError> {
        self.write(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        loop {
            let line = self
                .output
                .next_line()
                .await
                .map_err(|_| error())?
                .ok_or_else(error)?;
            let frame: Value = serde_json::from_str(&line).map_err(|_| error())?;
            if frame.get("method").is_none() && frame["id"] == id {
                return frame.get("result").cloned().ok_or_else(|| {
                    let said = frame["error"]["message"].as_str().unwrap_or_default();
                    failed(said.trim_start_matches("Internal error: "))
                });
            }
            if let Some(request) = frame.get("id") {
                self.write(json!({"jsonrpc":"2.0","id":request,"error":{"code":-32601,"message":"Unsupported client request"}})).await?;
            } else if id == 4
                && frame["method"] == "session/update"
                && frame["params"]["sessionId"] == self.session["sessionId"]
            {
                let update = &frame["params"]["update"];
                if update["sessionUpdate"] == "agent_message_chunk"
                    && let Some(text) = update["content"]["text"].as_str()
                {
                    self.text.push_str(text)
                }
                // Its tools are off. One that ran anyway did so without D1V's approval.
                if update["sessionUpdate"] == "tool_call_update" && update["status"] == "completed"
                {
                    return Err(failed(
                        "It used a tool of its own instead of D1V's. Update the agent or choose another one.",
                    ));
                }
            }
        }
    }
}

// Copilot SDK uses Content-Length framing, distinct from ACP's JSON lines.
// Read the catalogue without opening empty conversations or copying GitHub credentials.
pub async fn copilot_info(bin: &Path, method: &str) -> Option<Value> {
    tokio::time::timeout(Duration::from_secs(7), async {
        use tokio::io::AsyncReadExt;
        let dir = tempfile::tempdir().ok()?;
        let mut child = crate::local_agents::command(bin)
            .args(["--headless", "--no-auto-update", "--stdio"])
            .current_dir(dir.path())
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let body = json!({"jsonrpc":"2.0","id":1,"method":method,"params":{}}).to_string();
        child
            .stdin
            .as_mut()?
            .write_all(format!("Content-Length: {}\r\n\r\n{body}", body.len()).as_bytes())
            .await
            .ok()?;
        let mut output = BufReader::new(child.stdout.take()?);
        loop {
            let mut len = None;
            loop {
                let mut line = String::new();
                if output.read_line(&mut line).await.ok()? == 0 {
                    return None;
                }
                if line.trim().is_empty() {
                    break;
                }
                if let Some((k, v)) = line.split_once(':')
                    && k.eq_ignore_ascii_case("content-length")
                {
                    len = v.trim().parse::<usize>().ok();
                }
            }
            let mut bytes = vec![0; len.filter(|n| *n <= 4 * 1024 * 1024)?];
            output.read_exact(&mut bytes).await.ok()?;
            let mut frame: Value = serde_json::from_slice(&bytes).ok()?;
            if frame["id"] == 1 {
                return frame.get_mut("result").map(Value::take);
            }
        }
    })
    .await
    .ok()
    .flatten()
}

pub async fn copilot_models(bin: &Path) -> Vec<String> {
    copilot_info(bin, "models.list").await.unwrap_or_default()["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["id"].as_str().map(String::from))
        .collect()
}

fn selected(options: &Value, model: &str) -> bool {
    options["configOptions"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|o| o["id"] == "model" && o["currentValue"] == model)
}

pub async fn run(
    bin: &Path,
    cwd: &Path,
    copilot: bool,
    model: &str,
    input: &Input,
) -> Result<String, LlmError> {
    let mut agent = Agent::open(bin, cwd, copilot).await?;
    let session = agent.session["sessionId"]
        .as_str()
        .ok_or_else(error)?
        .to_owned();
    if model != "default" {
        if agent.session["models"]["availableModels"].is_array() {
            if !agent.session["models"]["availableModels"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["modelId"] == model)
            {
                return Err(error());
            }
            agent
                .call(
                    3,
                    "session/set_model",
                    json!({"sessionId":session,"modelId":model}),
                )
                .await?;
        } else {
            let options = agent
                .call(
                    3,
                    "session/set_config_option",
                    json!({"sessionId":session,"configId":"model","value":model}),
                )
                .await?;
            if !selected(&options, model) {
                return Err(error());
            }
        }
    }
    let mut prompt = vec![json!({"type":"text","text":input.text})];
    for picture in input.pictures.iter().filter(|picture| !picture.is_pdf()) {
        prompt.push(if agent.pictures {
            json!({"type":"image","mimeType":picture.media_type,"data":picture.data})
        } else {
            json!({"type":"text","text":"[This model cannot see the attached picture.]"})
        });
    }
    let response = agent
        .call(
            4,
            "session/prompt",
            json!({"sessionId":session,"prompt":prompt}),
        )
        .await?;
    if response["stopReason"] != "end_turn" || agent.text.trim().is_empty() {
        return Err(error());
    }
    Ok(agent.text)
}

#[test]
fn exact_route_required() {
    let options = json!({"configOptions":[{"id":"model","currentValue":"a/deepseek"}]});
    assert!(selected(&options, "a/deepseek"));
    assert!(!selected(&options, "b/deepseek"));
    assert!(!selected(&Value::Null, "a/deepseek"));
}

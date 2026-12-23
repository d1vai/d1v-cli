//! What Copilot tells about its models and quota.
use serde_json::{Value, json};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

// Copilot SDK uses Content-Length framing, distinct from ACP's JSON lines.
// Read the catalogue without opening empty conversations or copying GitHub credentials.
pub async fn copilot_info(bin: &Path, method: &str) -> Option<Value> {
    // Listing its models takes 5 to 11 seconds, longer on a busy machine.
    tokio::time::timeout(Duration::from_secs(20), async {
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

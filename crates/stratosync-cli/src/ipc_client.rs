//! One request to the running daemon.
use std::path::Path;

use anyhow::{Context, Result};
use stratosync_core::ipc::{IpcRequest, IpcResponse};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

/// Waits as long as the daemon needs; use a timeout where that matters.
pub async fn request(socket: &Path, req: &IpcRequest) -> Result<serde_json::Value> {
    let mut stream = UnixStream::connect(socket).await.with_context(|| format!(
        "daemon is not running (no socket at {}); start it with `stratosync daemon start`",
        socket.display()
    ))?;
    let mut line = serde_json::to_vec(req)?;
    line.push(b'\n');
    stream.write_all(&line).await?;
    let mut answer = String::new();
    BufReader::new(stream).read_line(&mut answer).await?;
    anyhow::ensure!(!answer.is_empty(), "the daemon closed the connection without an answer");
    let resp: IpcResponse = serde_json::from_str(answer.trim()).context("malformed IPC response")?;
    if !resp.ok {
        let e = resp.error.unwrap_or_default();
        anyhow::ensure!(!e.starts_with("unknown op"),
            "the running daemon is older than this command; restart it with `stratosync daemon restart`");
        anyhow::bail!("{e}");
    }
    resp.data.context("the daemon sent an empty answer")
}

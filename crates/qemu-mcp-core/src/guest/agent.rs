//! Commands and files through the QEMU guest agent. It runs as SYSTEM or root and needs no
//! network, but programs it starts are invisible to the signed-in user.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};

use super::Output;
use crate::backend::{Backend, on};

const CHUNK: usize = 512 * 1024;

#[derive(Clone)]
pub struct Agent(pub Arc<dyn Backend>);

impl Agent {
    async fn call(&self, command: &'static str, arguments: Value) -> Result<Value> {
        on(&self.0, move |b| b.agent(command, arguments, 30)).await
    }

    pub async fn ping(&self) -> bool {
        on(&self.0, |b| b.agent("guest-ping", Value::Null, 3)).await.is_ok()
    }

    pub async fn set_clock(&self) -> Result<()> {
        let now = chrono::Utc::now().timestamp_nanos_opt().context("the clock of this computer is wrong")?;
        self.call("guest-set-time", json!({ "time": now })).await.map(drop)
    }

    /// Runs a program and waits for its end. Output only arrives when it has ended.
    pub async fn exec(&self, program: &str, args: &[String], timeout: Option<Duration>) -> Result<Output> {
        let started = self
            .call("guest-exec", json!({ "path": program, "arg": args, "capture-output": true }))
            .await
            .with_context(|| format!("could not start {program}"))?;
        let pid = started["pid"].as_i64().context("the guest agent returned no process")?;
        let begin = Instant::now();
        let mut pause = Duration::from_millis(100);
        loop {
            let status = self.call("guest-exec-status", json!({ "pid": pid })).await?;
            if status["exited"].as_bool() == Some(true) {
                let bytes = |key: &str| STANDARD.decode(status[key].as_str().unwrap_or_default()).unwrap_or_default();
                let mut output = bytes("out-data");
                output.extend(bytes("err-data"));
                // A process that crashed or was killed has a signal instead of an exit code.
                let code = status["exitcode"].as_i64().or_else(|| Some(128 + status["signal"].as_i64()?));
                return Ok(Output { code: code.unwrap_or(-1) as i32, bytes: output });
            }
            if timeout.is_some_and(|t| begin.elapsed() > t) {
                bail!("{program} still runs in the VM (process {pid}) after {} s", begin.elapsed().as_secs());
            }
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(Duration::from_secs(2));
        }
    }

    pub async fn read(&self, path: &str, mut each: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        let handle = self.call("guest-file-open", json!({ "path": path, "mode": "rb" })).await?;
        let result = async {
            loop {
                let part = self.call("guest-file-read", json!({ "handle": handle, "count": CHUNK })).await?;
                each(&STANDARD.decode(part["buf-b64"].as_str().unwrap_or_default())?)?;
                if part["eof"].as_bool() == Some(true) || part["count"].as_u64() == Some(0) {
                    return Ok(());
                }
            }
        }
        .await;
        let _ = self.call("guest-file-close", json!({ "handle": handle })).await;
        result
    }

    /// `next` fills the buffer and returns 0 at the end.
    pub async fn write(&self, path: &str, mut next: impl FnMut(&mut [u8]) -> Result<usize>) -> Result<()> {
        let handle = self.call("guest-file-open", json!({ "path": path, "mode": "wb" })).await?;
        let result = async {
            let mut buffer = vec![0; CHUNK];
            loop {
                let filled = next(&mut buffer)?;
                if filled == 0 {
                    return Ok(());
                }
                let mut rest = &buffer[..filled];
                while !rest.is_empty() {
                    let done = self
                        .call("guest-file-write", json!({ "handle": handle, "buf-b64": STANDARD.encode(rest) }))
                        .await?;
                    match done["count"].as_u64() {
                        Some(n) if n > 0 => rest = &rest[(n as usize).min(rest.len())..],
                        _ => bail!("the guest could not write to {path}"),
                    }
                }
            }
        }
        .await;
        let closed = self.call("guest-file-close", json!({ "handle": handle })).await;
        result.and(closed.map(drop))
    }
}

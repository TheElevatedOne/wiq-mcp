//! Commands and files through the QEMU guest agent. It runs as SYSTEM or root and needs no
//! network, but programs it starts are invisible to the signed-in user.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};

use super::{Output, Part};
use crate::backend::{Backend, on};

const READ_AT_ONCE: u64 = 512 * 1024;
const WRITE_AT_ONCE: usize = 64 * 1024;
/// Of the output of a command this much is kept.
const MOST_OUTPUT: u64 = 64 << 20;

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

    /// Runs a program that says little, and waits for its end.
    pub async fn exec(&self, program: &str, args: &[String]) -> Result<Output> {
        let pid = self.spawn(program, args, true).await?;
        self.wait(pid).await
    }

    /// Runs a program that writes its output to `file`, and waits for its end. The agent could
    /// collect the output itself, but libvirt has no room for an answer of more than 3 MB, and
    /// after one of 10 MB it does not talk to the agent again until the VM is started anew.
    ///
    /// If nobody waits any more, the program and what it has started are ended. On Linux it has
    /// to lead a process group for that. `litter` is deleted afterwards.
    pub async fn run(&self, program: &str, args: &[String], file: &str, litter: &str, windows: bool) -> Result<Output> {
        let mut leash = Leash { agent: self.clone(), windows, running: None, litter: litter.to_owned() };
        let pid = self.spawn(program, args, false).await?;
        leash.running = Some(pid);
        let ended = self.wait(pid).await?;
        leash.running = None;
        let mut bytes = Vec::new();
        let keep = |part: &[u8]| {
            bytes.extend_from_slice(part);
            Ok(())
        };
        self.read(file, Part::First(MOST_OUTPUT), keep).await?;
        if bytes.len() as u64 == MOST_OUTPUT {
            bytes.extend_from_slice(b"\n[the rest of the output was left out]\n");
        }
        Ok(Output { code: ended.code, bytes })
    }

    async fn spawn(&self, program: &str, args: &[String], capture: bool) -> Result<i64> {
        let started = self
            .call("guest-exec", json!({ "path": program, "arg": args, "capture-output": capture }))
            .await
            .with_context(|| format!("could not start {program}"))?;
        started["pid"].as_i64().context("the guest agent returned no process")
    }

    async fn wait(&self, pid: i64) -> Result<Output> {
        let mut pause = Duration::from_millis(20);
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
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(Duration::from_secs(2));
        }
    }

    pub(super) async fn read(&self, path: &str, part: Part, mut each: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        let handle = self.call("guest-file-open", json!({ "path": path, "mode": "rb" })).await?;
        let seek = async |offset: u64, whence: &str| {
            let place = json!({ "handle": handle, "offset": offset, "whence": whence });
            let now = self.call("guest-file-seek", place).await?;
            now["position"].as_u64().context("the guest agent returned no position")
        };
        let result = async {
            let mut left = u64::MAX;
            match part {
                Part::All => {}
                Part::First(max) => left = max,
                Part::Last(max) => {
                    let size = seek(0, "end").await?;
                    seek(size.saturating_sub(max) & !1, "set").await?;
                }
            }
            while left > 0 {
                let count = left.min(READ_AT_ONCE);
                let part = self.call("guest-file-read", json!({ "handle": handle, "count": count })).await?;
                let bytes = STANDARD.decode(part["buf-b64"].as_str().unwrap_or_default())?;
                each(&bytes)?;
                left = left.saturating_sub(bytes.len() as u64);
                if part["eof"].as_bool() == Some(true) || bytes.is_empty() {
                    break;
                }
            }
            Ok(())
        }
        .await;
        let _ = self.call("guest-file-close", json!({ "handle": handle })).await;
        result
    }

    /// `next` fills the buffer and returns 0 at the end.
    pub async fn write(&self, path: &str, mut next: impl FnMut(&mut [u8]) -> Result<usize>) -> Result<()> {
        let handle = self.call("guest-file-open", json!({ "path": path, "mode": "wb" })).await?;
        let result = async {
            let mut buffer = vec![0; WRITE_AT_ONCE];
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

/// Tidies up in the guest after a command, whatever became of the one who waited for it.
struct Leash {
    agent: Agent,
    windows: bool,
    /// The program, as long as it has not ended.
    running: Option<i64>,
    litter: String,
}

impl Drop for Leash {
    fn drop(&mut self) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
        let (program, args) = if self.windows {
            let end = self.running.map(|pid| format!("taskkill /t /f /pid {pid} & ")).unwrap_or_default();
            ("cmd.exe", ["/d".to_owned(), "/c".into(), format!("{end}del /q {}", self.litter)].to_vec())
        } else {
            let end = |pid| format!("kill -s TERM -- -{pid}; sleep 2; kill -s KILL -- -{pid}; ");
            let end = self.running.map(end).unwrap_or_default();
            ("/bin/sh", ["-c".to_owned(), format!("{end}rm -f {}", self.litter)].to_vec())
        };
        let agent = self.agent.clone();
        runtime.spawn(async move { agent.exec(program, &args).await.map(drop) });
    }
}

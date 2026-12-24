//! Lines of JSON between the daemon and its clients, over a Unix socket.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::mpsc;

use crate::reply::Reply;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Who calls.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub cwd: PathBuf,
    /// Variables for the hooks.
    pub env: BTreeMap<String, String>,
    /// An MCP server that stays connected as long as its session lives. Commands in a
    /// terminal connect once per call.
    pub lasting: bool,
}

impl Session {
    /// The session of this process, told apart by `session_env`, or by the terminal.
    pub fn current(session_env: &str, pass_env: &[String], lasting: bool) -> Self {
        let id = std::env::var(session_env).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| {
            // SAFETY: getppid and getsid have no preconditions.
            let sid = unsafe { libc::getsid(0) };
            if lasting { format!("mcp-{}", std::process::id()) } else { format!("terminal-{sid}") }
        });
        let env = pass_env.iter().filter_map(|k| Some((k.clone(), std::env::var(k).ok()?))).collect();
        Self { id, cwd: std::env::current_dir().unwrap_or_default(), env, lasting }
    }

    /// How another session is told about this one.
    pub fn describe(&self) -> String {
        format!("session {} in {}", self.id, self.cwd.display())
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToDaemon {
    Hello {
        version: String,
        session: Session,
    },
    Call {
        id: u64,
        tool: String,
        args: Value,
    },
    /// The user's answer to [`FromDaemon::Confirm`].
    Answer {
        id: u64,
        yes: bool,
    },
    Cancel {
        id: u64,
    },
    /// Ends a daemon that has nothing to do, so that a newer one can take over.
    Quit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FromDaemon {
    Hello { version: String, busy: bool },
    Progress { id: u64, text: String },
    Confirm { id: u64, question: String },
    Done { id: u64, reply: Reply },
}

pub fn socket_path() -> PathBuf {
    crate::runtime_dir().join("daemon.sock")
}

type Pending = Arc<Mutex<HashMap<u64, mpsc::UnboundedSender<FromDaemon>>>>;

/// A connection that several calls can share.
pub struct Client {
    outgoing: mpsc::UnboundedSender<ToDaemon>,
    pending: Pending,
    next: AtomicU64,
    alive: Arc<AtomicBool>,
}

impl Client {
    /// Connects to the daemon and starts it if needed.
    pub async fn connect(session: Session) -> Result<Self> {
        for _ in 0..3 {
            let stream = match UnixStream::connect(socket_path()).await {
                Ok(stream) => stream,
                Err(_) => {
                    start_daemon().await?;
                    wait_for_socket().await?
                }
            };
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            send(&mut write, &ToDaemon::Hello { version: VERSION.into(), session: session.clone() }).await?;
            let Some(line) = lines.next_line().await? else { continue };
            let FromDaemon::Hello { version, busy } = serde_json::from_str(&line)? else {
                bail!("unexpected greeting from the daemon");
            };
            if version != VERSION && !busy {
                send(&mut write, &ToDaemon::Quit).await?;
                while UnixStream::connect(socket_path()).await.is_ok() {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                continue;
            }

            let (outgoing, mut queue) = mpsc::unbounded_channel::<ToDaemon>();
            let pending: Pending = Arc::default();
            let alive = Arc::new(AtomicBool::new(true));
            let (to, still) = (pending.clone(), alive.clone());
            tokio::spawn(async move {
                while let Ok(Some(line)) = lines.next_line().await {
                    let Ok(message) = serde_json::from_str::<FromDaemon>(&line) else { continue };
                    let id = match &message {
                        FromDaemon::Hello { .. } => continue,
                        FromDaemon::Progress { id, .. }
                        | FromDaemon::Confirm { id, .. }
                        | FromDaemon::Done { id, .. } => *id,
                    };
                    if let Some(to) = to.lock().unwrap().get(&id) {
                        let _ = to.send(message);
                    }
                }
                still.store(false, Ordering::Release);
                to.lock().unwrap().clear();
            });
            tokio::spawn(async move {
                while let Some(message) = queue.recv().await {
                    if send(&mut write, &message).await.is_err() {
                        break;
                    }
                }
            });
            return Ok(Self { outgoing, pending, next: AtomicU64::new(1), alive });
        }
        bail!("the daemon does not start. Look at `journalctl --user -t qemu-mcp`")
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    pub fn call(&self, tool: &str, args: Value) -> Result<Call> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, incoming) = mpsc::unbounded_channel();
        self.pending.lock().unwrap().insert(id, tx);
        let call = Call { id, incoming, outgoing: self.outgoing.clone(), pending: self.pending.clone(), done: false };
        call.send(ToDaemon::Call { id, tool: tool.into(), args })?;
        Ok(call)
    }
}

/// A call that is running in the daemon. Dropping it cancels it.
pub struct Call {
    id: u64,
    incoming: mpsc::UnboundedReceiver<FromDaemon>,
    outgoing: mpsc::UnboundedSender<ToDaemon>,
    pending: Pending,
    done: bool,
}

pub enum Step {
    Progress(String),
    Confirm(String),
    Done(Reply),
}

impl Call {
    pub async fn next(&mut self) -> Result<Step> {
        match self.incoming.recv().await {
            Some(FromDaemon::Progress { text, .. }) => Ok(Step::Progress(text)),
            Some(FromDaemon::Confirm { question, .. }) => Ok(Step::Confirm(question)),
            Some(FromDaemon::Done { reply, .. }) => {
                self.done = true;
                Ok(Step::Done(reply))
            }
            _ => {
                self.done = true;
                bail!("the daemon ended during this call. vm_status shows the state of the VM")
            }
        }
    }

    pub fn answer(&self, yes: bool) -> Result<()> {
        self.send(ToDaemon::Answer { id: self.id, yes })
    }

    fn send(&self, message: ToDaemon) -> Result<()> {
        self.outgoing.send(message).map_err(|_| anyhow!("the daemon is gone"))
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        self.pending.lock().unwrap().remove(&self.id);
        if !self.done {
            let _ = self.outgoing.send(ToDaemon::Cancel { id: self.id });
        }
    }
}

async fn send(write: &mut (impl AsyncWriteExt + Unpin), message: &ToDaemon) -> Result<()> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    write.write_all(&line).await?;
    Ok(())
}

/// The daemon must outlive the session that needs it first, because it may still have to
/// save the VM. A unit of the user's systemd does; a detached process is the fallback.
async fn start_daemon() -> Result<()> {
    let program = std::env::current_exe().context("where is this program?")?;
    let unit = format!("--unit=qemu-mcp-{}", std::process::id());
    let mut command = tokio::process::Command::new("systemd-run");
    command.args(["--user", "--collect", "--quiet", &unit, "--description=qemu-mcp daemon"]);
    command.args(["--property=SyslogIdentifier=qemu-mcp", "--property=Restart=on-failure"]);
    if let Some(config) = std::env::var_os("QEMU_MCP_CONFIG") {
        let mut setting = std::ffi::OsString::from("--setenv=QEMU_MCP_CONFIG=");
        setting.push(config);
        command.arg(setting);
    }
    command.arg(&program).arg("daemon");
    let status = command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().await;
    if status.is_ok_and(|s| s.success()) {
        return Ok(());
    }
    let mut command = tokio::process::Command::new(&program);
    command.arg("daemon").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // SAFETY: setsid is safe between fork and exec.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    command.spawn().context("could not start the daemon")?;
    Ok(())
}

async fn wait_for_socket() -> Result<UnixStream> {
    for _ in 0..100 {
        if let Ok(stream) = UnixStream::connect(socket_path()).await {
            return Ok(stream);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    bail!("the daemon did not start within 5 s. Look at `journalctl --user -t qemu-mcp`")
}

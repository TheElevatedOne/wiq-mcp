//! Lines of JSON between the daemon and its clients, over a Unix socket.

use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{ErrorKind, IsTerminal};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::reply::{Reply, hinted};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Seconds without work after which the daemon ends. For tests, that cannot wait for minutes.
pub const LINGER_ENV: &str = "QEMU_MCP_LINGER";

/// Variables that decide where the daemon finds its files and programs. systemd does not
/// know the ones of the calling session.
const PASS_ON: [&str; 7] =
    ["QEMU_MCP_CONFIG", LINGER_ENV, "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME", "XDG_STATE_HOME", "XDG_DATA_HOME", "PATH"];

/// A daemon that is not stuck answers a greeting at once.
const GREETING: Duration = Duration::from_secs(20);
/// A new daemon may have to wait for the end of the one before.
const START: Duration = Duration::from_secs(20);

/// When this program was built, in ms since 1970. Tells two builds of one version apart.
pub fn built() -> u64 {
    // The link leads to the running program even when an update has replaced its file.
    let changed = std::fs::metadata("/proc/self/exe").and_then(|m| m.modified()).ok();
    changed.and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis() as u64)
}

/// Whether this program is newer than a daemon. An older program must not replace a newer
/// daemon, or two versions would end each other's in turn.
fn is_newer_than(version: &str, their_build: u64) -> bool {
    is_newer((VERSION, built()), (version, their_build))
}

fn is_newer(this: (&str, u64), that: (&str, u64)) -> bool {
    let key = |(version, built): (&str, u64)| {
        (version.split(['.', '-', '+']).map_while(|n| n.parse().ok()).collect::<Vec<u64>>(), built)
    };
    key(this) > key(that)
}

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
    /// Somebody at a terminal, who may decide about the VMs of all sessions.
    #[serde(default)]
    pub person: bool,
}

impl Session {
    /// The session of this process, told apart by `session_env`, or by the terminal.
    pub fn current(session_env: &str, pass_env: &[String], lasting: bool) -> Self {
        let told = std::env::var(session_env).ok().filter(|v| !v.is_empty());
        // Commands of Claude have no terminal, and they inherit one variable at least.
        let person = !lasting
            && told.is_none()
            && std::env::var_os("CLAUDECODE").is_none()
            && std::io::stdin().is_terminal()
            && std::io::stderr().is_terminal();
        let id = told.unwrap_or_else(|| {
            // SAFETY: getppid and getsid have no preconditions.
            let sid = unsafe { libc::getsid(0) };
            if lasting { format!("mcp-{}", std::process::id()) } else { format!("terminal-{sid}") }
        });
        let env = pass_env.iter().filter_map(|k| Some((k.clone(), std::env::var(k).ok()?))).collect();
        Self { id, cwd: std::env::current_dir().unwrap_or_default(), env, lasting, person }
    }

    /// Without a name of its own: the user, or a script.
    pub fn is_terminal(&self) -> bool {
        self.id.starts_with("terminal-")
    }

    /// How another session is told about this one.
    pub fn describe(&self) -> String {
        format!("{}{} in {}", if self.is_terminal() { "" } else { "session " }, self.id, self.cwd.display())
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
    Hello {
        version: String,
        /// See [`built`]. The first daemons did not say it, and they do not send `Begun` either.
        #[serde(default)]
        built: u64,
        busy: bool,
    },
    /// From here on the call must not be repeated.
    Begun {
        id: u64,
    },
    Progress {
        id: u64,
        text: String,
    },
    Confirm {
        id: u64,
        question: String,
    },
    Done {
        id: u64,
        reply: Reply,
    },
}

pub fn socket_path() -> PathBuf {
    crate::runtime_dir().join("daemon.sock")
}

/// The running calls, or nothing after the connection has ended.
type Pending = Arc<Mutex<Option<HashMap<u64, mpsc::UnboundedSender<FromDaemon>>>>>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// The daemon has ended without having begun with a call, so the call can be repeated.
#[derive(Debug)]
pub struct NotBegun;

impl fmt::Display for NotBegun {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the daemon ended before this call began")
    }
}

impl std::error::Error for NotBegun {}

/// A connection that several calls can share.
pub struct Client {
    outgoing: mpsc::UnboundedSender<ToDaemon>,
    pending: Pending,
    next: AtomicU64,
    /// Version of the daemon, if it is older than this program.
    older: Option<String>,
    says_begun: bool,
}

impl Client {
    /// Connects to the daemon and starts it if needed.
    pub async fn connect(session: Session) -> Result<Self> {
        for _ in 0..3 {
            if let Some(client) = Self::open(&session).await? {
                return Ok(client);
            }
        }
        bail!("the daemon ends as soon as it has started. `journalctl --user -t qemu-mcp` says why")
    }

    /// Gives nothing if the daemon has ended meanwhile.
    async fn open(session: &Session) -> Result<Option<Self>> {
        let stream = match dial().await? {
            Some(stream) => stream,
            None => {
                start_daemon().await?;
                wait_for_socket().await?
            }
        };
        let process = stream.peer_cred().ok().and_then(|c| c.pid()).unwrap_or(0);
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let hello = ToDaemon::Hello { version: VERSION.into(), session: session.clone() };
        let greeting = async {
            send(&mut write, &hello).await?;
            anyhow::Ok(lines.next_line().await?)
        };
        let line = match timeout(GREETING, greeting).await {
            Ok(Ok(Some(line))) => line,
            Ok(_) => return Ok(None),
            Err(_) => {
                return Err(hinted(
                    format!("the daemon (process {process}) does not answer"),
                    format!(
                        "report it to the user. After `kill -9 {process}` the next call starts a new daemon, which \
                         takes over a running VM"
                    ),
                ));
            }
        };
        let greeting = serde_json::from_str(&line).with_context(|| format!("unexpected greeting: {line}"))?;
        let FromDaemon::Hello { version, built, busy } = greeting else { bail!("unexpected greeting: {line}") };
        let older = is_newer_than(&version, built);
        if older && !busy {
            send(&mut write, &ToDaemon::Quit).await?;
            // It closes the connection when it ends. It stays if it has got work meanwhile.
            if timeout(Duration::from_secs(10), lines.next_line()).await.is_ok() {
                return Ok(None);
            }
        }

        let (outgoing, mut queue) = mpsc::unbounded_channel::<ToDaemon>();
        let pending: Pending = Arc::new(Mutex::new(Some(HashMap::new())));
        let to = pending.clone();
        tokio::spawn(async move {
            let read = async {
                while let Ok(Some(line)) = lines.next_line().await {
                    let Ok(message) = serde_json::from_str::<FromDaemon>(&line) else { continue };
                    let id = match &message {
                        FromDaemon::Hello { .. } => continue,
                        FromDaemon::Begun { id }
                        | FromDaemon::Progress { id, .. }
                        | FromDaemon::Confirm { id, .. }
                        | FromDaemon::Done { id, .. } => *id,
                    };
                    if let Some(to) = lock(&to).as_ref().and_then(|calls| calls.get(&id)) {
                        let _ = to.send(message);
                    }
                }
            };
            let write = async {
                while let Some(message) = queue.recv().await {
                    if send(&mut write, &message).await.is_err() {
                        break;
                    }
                }
            };
            tokio::select! {
                () = read => {}
                () = write => {}
            }
            // Ends every call that still waits for an answer.
            lock(&to).take();
        });
        let older = older.then_some(version);
        Ok(Some(Self { outgoing, pending, next: AtomicU64::new(1), older, says_begun: built > 0 }))
    }

    /// Whether a call can still be made. The calls end a moment before the queue is closed.
    pub fn is_alive(&self) -> bool {
        lock(&self.pending).is_some()
    }

    /// Waits until the daemon has ended.
    pub async fn ended(&self) {
        self.outgoing.closed().await;
    }

    pub fn call(&self, tool: &str, args: Value) -> Result<Call> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, incoming) = mpsc::unbounded_channel();
        lock(&self.pending).as_mut().ok_or(NotBegun)?.insert(id, tx);
        let call = Call {
            id,
            incoming,
            outgoing: self.outgoing.clone(),
            pending: self.pending.clone(),
            older: self.older.clone(),
            begun: !self.says_begun,
            done: false,
        };
        call.send(ToDaemon::Call { id, tool: tool.into(), args });
        Ok(call)
    }
}

/// A call that is running in the daemon. Dropping it cancels it.
pub struct Call {
    id: u64,
    incoming: mpsc::UnboundedReceiver<FromDaemon>,
    outgoing: mpsc::UnboundedSender<ToDaemon>,
    pending: Pending,
    older: Option<String>,
    begun: bool,
    done: bool,
}

pub enum Step {
    Progress(String),
    Confirm(String),
    Done(Reply),
}

impl Call {
    /// The next message about this call. Fails with [`NotBegun`] if it has to be repeated.
    pub async fn next(&mut self) -> Result<Step> {
        loop {
            match self.incoming.recv().await {
                Some(FromDaemon::Begun { .. }) => self.begun = true,
                Some(FromDaemon::Progress { text, .. }) => return Ok(Step::Progress(text)),
                Some(FromDaemon::Confirm { question, .. }) => return Ok(Step::Confirm(question)),
                Some(FromDaemon::Done { mut reply, .. }) => {
                    self.done = true;
                    if let Some(version) = self.older.as_ref().filter(|_| reply.failed) {
                        reply = reply.and_text(format!(
                            "Note: a daemon of an earlier build ({version}) still looks after a VM and has answered \
                             this. It is replaced as soon as no VM is in use."
                        ));
                    }
                    return Ok(Step::Done(reply));
                }
                Some(FromDaemon::Hello { .. }) => {}
                None => {
                    self.done = true;
                    if !self.begun {
                        return Err(NotBegun.into());
                    }
                    return Err(hinted(
                        "the daemon ended during this call",
                        "call vm_status: it starts a new daemon, which takes over a running VM, and shows how far it came",
                    ));
                }
            }
        }
    }

    pub fn answer(&self, yes: bool) {
        self.send(ToDaemon::Answer { id: self.id, yes });
    }

    fn send(&self, message: ToDaemon) {
        // `next` finds the words for a connection that has ended.
        let _ = self.outgoing.send(message);
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        if let Some(calls) = lock(&self.pending).as_mut() {
            calls.remove(&self.id);
        }
        if !self.done {
            self.send(ToDaemon::Cancel { id: self.id });
        }
    }
}

async fn send(write: &mut (impl AsyncWriteExt + Unpin), message: &ToDaemon) -> Result<()> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    write.write_all(&line).await?;
    Ok(())
}

/// Connects, or gives nothing if no daemon is there.
async fn dial() -> Result<Option<UnixStream>> {
    // Reset: a daemon was there and is ending in this very moment.
    const NOBODY: [ErrorKind; 3] = [ErrorKind::NotFound, ErrorKind::ConnectionRefused, ErrorKind::ConnectionReset];
    let path = socket_path();
    match UnixStream::connect(&path).await {
        Ok(stream) => Ok(Some(stream)),
        Err(e) if NOBODY.contains(&e.kind()) => Ok(None),
        Err(e) => Err(e).with_context(|| format!("cannot reach the daemon at {}", path.display())),
    }
}

/// The daemon must outlive the session that needs it first, because it may still have to
/// save the VM. A unit of the user's systemd does; a detached process is the fallback.
async fn start_daemon() -> Result<()> {
    let program = program()?;
    let environment = PASS_ON.iter().filter_map(|name| {
        let value = std::env::var_os(name).filter(|v| !v.is_empty())?;
        // The daemon has a folder of its own.
        let value = if *name == "QEMU_MCP_CONFIG" { std::path::absolute(value).ok()?.into() } else { value };
        Some((*name, value))
    });
    let environment: Vec<(&str, OsString)> = environment.collect();

    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_millis());
    let mut command = Command::new("systemd-run");
    command.args(["--user", "--collect", "--quiet", "--description=qemu-mcp daemon"]);
    command.arg(format!("--unit=qemu-mcp-{}-{now}", std::process::id()));
    for property in [
        "SyslogIdentifier=qemu-mcp",
        // One that has crashed must come back by itself: it may have a VM to save.
        "Restart=on-failure",
        "StartLimitIntervalSec=300",
        "StartLimitBurst=5",
        // It ends its captures by itself and may need some time for a save.
        "KillMode=mixed",
        "TimeoutStopSec=95",
    ] {
        command.arg(format!("--property={property}"));
    }
    for (name, value) in &environment {
        let mut setting = OsString::from(format!("--setenv={name}="));
        setting.push(value);
        command.arg(setting);
    }
    command.arg(&program).arg("daemon").kill_on_drop(true);
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    if timeout(Duration::from_secs(20), command.status()).await.is_ok_and(|s| s.is_ok_and(|s| s.success())) {
        return Ok(());
    }

    let mut command = Command::new(&program);
    command.arg("daemon").envs(environment).current_dir("/").stdin(Stdio::null());
    match log_file() {
        Ok((out, err)) => command.stdout(out).stderr(err),
        Err(_) => command.stdout(Stdio::null()).stderr(Stdio::null()),
    };
    // SAFETY: setsid is safe between fork and exec.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    command.spawn().with_context(|| format!("could not start the daemon {}", program.display()))?;
    Ok(())
}

/// Messages of a daemon without a journal.
fn log_path() -> PathBuf {
    crate::state_dir().join("daemon.log")
}

fn log_file() -> std::io::Result<(std::fs::File, std::fs::File)> {
    let path = log_path();
    crate::private_dir(&crate::state_dir())?;
    let large = std::fs::metadata(&path).is_ok_and(|m| m.len() > 1 << 20);
    let mut options = std::fs::OpenOptions::new();
    let file = options.create(true).append(!large).write(true).truncate(large).open(path)?;
    Ok((file.try_clone()?, file))
}

/// The file of this program. After an update the running one has no name any more, and the
/// new one lies in its place.
fn program() -> Result<PathBuf> {
    let path = std::env::current_exe().context("where is this program?")?;
    match path.as_os_str().as_bytes().strip_suffix(b" (deleted)") {
        Some(name) if !path.exists() => Ok(PathBuf::from(OsStr::from_bytes(name))),
        _ => Ok(path),
    }
}

async fn wait_for_socket() -> Result<UnixStream> {
    let begin = tokio::time::Instant::now();
    while begin.elapsed() < START {
        if let Some(stream) = dial().await? {
            return Ok(stream);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    bail!(
        "the daemon did not start within {} s. `journalctl --user -t qemu-mcp` or {} says why",
        START.as_secs(),
        log_path().display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_newer_program_replaces_the_daemon() {
        assert!(is_newer(("0.2.0", 0), ("0.1.9", 5)));
        assert!(is_newer(("0.10.0", 0), ("0.9.0", 5)));
        assert!(is_newer(("0.1.0", 6), ("0.1.0", 5)));
        assert!(!is_newer(("0.1.0", 5), ("0.1.0", 5)));
        assert!(!is_newer(("0.1.0", 9), ("0.2.0", 5)));
        assert!(built() > 1_700_000_000_000);
    }

    #[test]
    fn a_connection_is_dead_as_soon_as_its_calls_are() {
        let (outgoing, _queue) = mpsc::unbounded_channel();
        let pending = Arc::new(Mutex::new(Some(HashMap::new())));
        let client = Client { outgoing, pending, next: AtomicU64::new(1), older: None, says_begun: true };
        assert!(client.is_alive() && client.call("vm_status", Value::Null).is_ok());
        lock(&client.pending).take();
        assert!(!client.is_alive() && client.call("vm_status", Value::Null).is_err_and(|e| e.is::<NotBegun>()));
    }

    #[test]
    fn the_first_daemons_are_understood() {
        let hello = serde_json::from_str(r#"{"type":"hello","version":"0.1.0","busy":true}"#).unwrap();
        assert!(matches!(hello, FromDaemon::Hello { built: 0, busy: true, .. }));
    }
}

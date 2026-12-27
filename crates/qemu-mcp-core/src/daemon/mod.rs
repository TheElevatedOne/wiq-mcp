//! The background process. It owns the connection to the VMs, so that a save, a capture or
//! a USB device that changes its ID do not depend on the session that asked for them.

pub mod hooks;

use std::collections::HashMap;
use std::fs::Permissions;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use futures_util::{FutureExt, StreamExt};
use nusb::hotplug::HotplugEvent;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::{AbortHandle, JoinSet};

use crate::config::Config;
use crate::ipc::{FromDaemon, LINGER_ENV, Session, ToDaemon, VERSION, built, socket_path};
use crate::reply::{Reply, hinted};
use crate::tools::{self, Context as CallContext};
use crate::usb::Device;
use crate::vm::{self, Vm};

/// The daemon ends after this long without a VM in use.
const LINGER: Duration = Duration::from_secs(300);
/// A start or a save gets this long when the daemon has to end. systemd kills it after 95 s.
const LAST_WORK: Duration = Duration::from_secs(85);
/// And calls that are running get this long after it. A start ends with a picture of a screen
/// that stands still, which alone can take 4 s.
const LAST_CALLS: Duration = Duration::from_secs(10);

pub struct Daemon {
    config: Mutex<Option<(Option<SystemTime>, Arc<Config>)>>,
    vms: Mutex<HashMap<String, Arc<Vm>>>,
    /// Connected MCP servers per session.
    connected: Mutex<HashMap<String, usize>>,
    calls: AtomicUsize,
    last_active: Mutex<Instant>,
    /// An earlier daemon has left a VM that this one cannot take over, because no config
    /// knows it. So stay until somebody has repaired the config.
    orphans: AtomicBool,
    ending: AtomicBool,
    /// A client with a newer program wants to start its own daemon.
    quit: Notify,
}

/// A panic elsewhere must not keep the VMs from being saved.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl Daemon {
    fn new() -> Self {
        Self {
            config: Mutex::new(None),
            vms: Mutex::default(),
            connected: Mutex::default(),
            calls: AtomicUsize::new(0),
            last_active: Mutex::new(Instant::now()),
            orphans: AtomicBool::new(false),
            ending: AtomicBool::new(false),
            quit: Notify::new(),
        }
    }

    /// The config, read again when the file has changed.
    pub fn config(&self) -> Result<Arc<Config>> {
        let changed = Config::changed_at();
        let mut slot = lock(&self.config);
        if let Some((at, config)) = slot.as_ref()
            && *at == changed
        {
            return Ok(config.clone());
        }
        let config = Arc::new(Config::load()?);
        *slot = Some((changed, config.clone()));
        Ok(config)
    }

    /// A VM of the config. One that is in use keeps the config it was started with.
    pub fn vm(&self, name: Option<&str>) -> Result<Arc<Vm>> {
        let picked = self.config().and_then(|config| {
            let (name, vm) = config.pick(name)?;
            Ok((name, vm, config))
        });
        let mut vms = lock(&self.vms);
        let (name, vm_config, config) = match picked {
            Ok(picked) => picked,
            // A mistake in the file, or a section that is gone, must not keep a running VM
            // from being used and saved.
            Err(e) => {
                let mut in_use = vms.values().filter(|vm| vm.in_use() && name.is_none_or(|n| n == vm.name));
                return match (in_use.next(), in_use.next()) {
                    (Some(vm), None) => Ok(vm.clone()),
                    _ => Err(e),
                };
            }
        };
        // A VM that some call has in its hands may be in use a moment later. Two objects for
        // the same VM would know nothing of each other.
        if let Some(vm) = vms.get(&name)
            && (vm.in_use() || Arc::strong_count(vm) > 1 || Arc::ptr_eq(&vm.global, &config))
        {
            return Ok(vm.clone());
        }
        // The config may have given a running VM another name.
        let machine = vm_config.machine(&name);
        let twin = vms.values().find(|vm| vm.name != name && vm.config.machine(&vm.name) == machine && vm.in_use());
        if let Some(twin) = twin {
            bail!("{name} is the same virtual machine as {}, which is still in use under that name", twin.name);
        }
        let vm = Vm::new(name.clone(), vm_config, config)?;
        vms.insert(name, vm.clone());
        Ok(vm)
    }

    pub fn vms(&self) -> Vec<Arc<Vm>> {
        lock(&self.vms).values().cloned().collect()
    }

    /// Takes over the VMs that an earlier daemon has left running, with the config they were
    /// started with. The present file may be broken or say something else by now.
    fn take_over(&self) {
        let mut orphans = false;
        for left in vm::left_behind() {
            if lock(&self.vms).contains_key(&left.name) {
                continue;
            }
            let configs = [Config::parse(&left.config).map(Arc::new), self.config()];
            let found = configs.into_iter().flatten().find_map(|config| {
                let (name, vm) = config.pick(Some(&left.name)).ok()?;
                Vm::new(name, vm, config).ok()
            });
            match found {
                Some(vm) => drop(lock(&self.vms).insert(left.name, vm)),
                None => {
                    if !self.orphans.load(Ordering::Acquire) {
                        eprintln!("{} was left running, but no config knows it. Repair the config", left.name);
                    }
                    orphans = true;
                }
            }
        }
        self.orphans.store(orphans, Ordering::Release);
    }

    fn busy(&self) -> bool {
        self.calls.load(Ordering::Acquire) > 0 || self.vms().iter().any(|vm| vm.in_use())
    }

    fn is_connected(&self, session: &str) -> bool {
        lock(&self.connected).contains_key(session)
    }
}

pub async fn run() -> Result<()> {
    let dir = crate::runtime_dir();
    crate::private_dir(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    std::fs::set_permissions(&dir, Permissions::from_mode(0o700))?;
    let Some(_lock) = only_one(&dir).await? else { return Ok(()) };
    let _ = std::fs::remove_file(socket_path());
    let listener = UnixListener::bind(socket_path())
        .with_context(|| format!("cannot open the socket {}", socket_path().display()))?;
    std::fs::set_permissions(socket_path(), Permissions::from_mode(0o600))?;

    let daemon = Arc::new(Daemon::new());
    daemon.take_over();
    tokio::spawn(watch_usb(daemon.clone()));
    let linger = std::env::var(LINGER_ENV).ok().and_then(|s| s.parse().ok()).map_or(LINGER, Duration::from_secs);

    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut tick = tokio::time::interval(Duration::from_secs(5).min(linger.max(Duration::from_secs(1))));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => drop(tokio::spawn(serve(daemon.clone(), stream))),
                // Too many open files, for example. Trying again at once would only heat the room.
                Err(e) => {
                    eprintln!("cannot accept a client: {e}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            },
            _ = tick.tick() => {
                daemon.take_over();
                for vm in daemon.vms() {
                    let daemon = daemon.clone();
                    tokio::spawn(async move { vm.tick(|id| daemon.is_connected(id)).await });
                }
                let mut last = lock(&daemon.last_active);
                if daemon.busy() || daemon.orphans.load(Ordering::Acquire) {
                    *last = Instant::now();
                } else if last.elapsed() > linger {
                    break;
                }
            }
            _ = daemon.quit.notified() => if !daemon.busy() { break },
            _ = terminate.recv() => break,
            _ = interrupt.recv() => break,
        }
    }

    // A running VM stays as it is, and the next daemon takes over. But a start or a save that
    // has begun goes on to its end. Until then the socket is open, so that clients wait
    // instead of starting the next daemon beside this one.
    daemon.ending.store(true, Ordering::Release);
    let mut last_saves = JoinSet::new();
    if daemon.busy() && user_leaves().await {
        for vm in daemon.vms() {
            last_saves.spawn(async move { vm.save_for_good().await });
        }
    }
    let begin = Instant::now();
    let mut last_work = begin;
    loop {
        if !last_saves.is_empty() || daemon.vms().iter().any(|vm| vm.is_starting_or_saving()) {
            last_work = Instant::now();
        }
        // What was asked for the start or the save, and other calls that are nearly done.
        let calls = daemon.calls.load(Ordering::Acquire) > 0;
        if begin.elapsed() > LAST_WORK || last_work.elapsed() > if calls { LAST_CALLS } else { Duration::ZERO } {
            break;
        }
        tokio::select! {
            Ok((stream, _)) = listener.accept() => drop(tokio::spawn(serve(daemon.clone(), stream))),
            Some(_) = last_saves.join_next() => {}
            () = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
    }
    let _ = std::fs::remove_file(socket_path());
    // The last answers are on their way.
    tokio::time::sleep(Duration::from_millis(100)).await;
    Ok(())
}

/// Whether the user logs out. Then no daemon comes after this one, and none would know what
/// it has left: that is deleted with the runtime folder. When the computer shuts down,
/// systemd ends the VM at the same moment, and only libvirt-guests.service can save it.
async fn user_leaves() -> bool {
    let mut command = tokio::process::Command::new("systemctl");
    command.args(["--user", "is-system-running"]).stdin(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
    let answer = tokio::time::timeout(Duration::from_secs(5), command.output()).await;
    answer.is_ok_and(|a| a.is_ok_and(|a| a.stdout.starts_with(b"stopping")))
}

/// The lock that makes this the only daemon, or nothing if there is one at work already:
/// clients that come at the same time all start one.
async fn only_one(dir: &Path) -> Result<Option<std::fs::File>> {
    let path = dir.join("daemon.lock");
    let options = std::fs::OpenOptions::new().write(true).create(true).truncate(false).open(&path);
    let lock = options.with_context(|| format!("cannot open {}", path.display()))?;
    // One that is just ending holds the lock a little longer than its socket.
    for _ in 0..200 {
        // SAFETY: the descriptor belongs to `lock`, which lives until the end.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            // For people who look for the process.
            lock.set_len(0)?;
            writeln!(&lock, "{}", std::process::id())?;
            return Ok(Some(lock));
        }
        if UnixStream::connect(socket_path()).await.is_ok() {
            return Ok(None);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    bail!("another daemon holds {} and does not answer", path.display())
}

async fn watch_usb(daemon: Arc<Daemon>) {
    let mut events = match nusb::watch_devices() {
        Ok(events) => events,
        Err(e) => {
            eprintln!("USB devices cannot be watched: {e}");
            return;
        }
    };
    while let Some(event) = events.next().await {
        for vm in daemon.vms() {
            if vm.state().usb.is_empty() {
                continue;
            }
            let arrived = match &event {
                HotplugEvent::Connected(info) => Some(Device::from_info(info)),
                HotplugEvent::Disconnected(_) => None,
            };
            // One after another, in the order in which they happened.
            if tokio::time::timeout(Duration::from_secs(30), vm.usb_event(arrived)).await.is_err() {
                eprintln!("{}: a USB device could not be handed over within 30 s", vm.name);
            }
        }
    }
}

type Answers = Arc<Mutex<HashMap<u64, oneshot::Sender<bool>>>>;

/// A connected MCP server.
struct Presence {
    daemon: Arc<Daemon>,
    session: String,
}

impl Presence {
    fn new(daemon: &Arc<Daemon>, session: &str) -> Self {
        *lock(&daemon.connected).entry(session.to_owned()).or_default() += 1;
        Self { daemon: daemon.clone(), session: session.to_owned() }
    }
}

impl Drop for Presence {
    fn drop(&mut self) {
        let mut connected = lock(&self.daemon.connected);
        if let Some(count) = connected.get_mut(&self.session) {
            *count -= 1;
            if *count == 0 {
                connected.remove(&self.session);
            }
        }
    }
}

async fn serve(daemon: Arc<Daemon>, stream: UnixStream) {
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    // Whoever says nothing is not a client.
    let hello = tokio::time::timeout(Duration::from_secs(20), lines.next_line()).await;
    let Ok(Ok(Some(line))) = hello else { return };
    let session = match serde_json::from_str(&line) {
        Ok(ToDaemon::Hello { session, .. }) => Some(session),
        // A program of another version may greet differently. It still can ask this one to end.
        _ => None,
    };

    let (out, mut queue) = mpsc::unbounded_channel::<FromDaemon>();
    tokio::spawn(async move {
        while let Some(message) = queue.recv().await {
            let Ok(mut line) = serde_json::to_vec(&message) else { continue };
            line.push(b'\n');
            if write.write_all(&line).await.is_err() {
                break;
            }
        }
    });
    let _ = out.send(FromDaemon::Hello { version: VERSION.into(), built: built(), busy: daemon.busy() });
    let _presence = session.as_ref().filter(|s| s.lasting).map(|s| Presence::new(&daemon, &s.id));

    let answers: Answers = Arc::default();
    let mut running: HashMap<u64, AbortHandle> = HashMap::new();
    while let Ok(Some(line)) = lines.next_line().await {
        let message = match serde_json::from_str::<ToDaemon>(&line) {
            Ok(message) => message,
            Err(e) => {
                // Somebody may be waiting for the answer to it.
                let id = serde_json::from_str::<Value>(&line).ok().and_then(|v| v.get("id")?.as_u64());
                if let Some(id) = id {
                    let error = anyhow!("the daemon {VERSION} does not understand this request: {e}");
                    let _ = out.send(FromDaemon::Done { id, reply: Reply::failure(&error) });
                }
                continue;
            }
        };
        match message {
            ToDaemon::Hello { .. } => {}
            ToDaemon::Call { id, tool, args } => {
                let Some(session) = session.clone() else {
                    let error = anyhow!("this client has not said who it is");
                    let _ = out.send(FromDaemon::Done { id, reply: Reply::failure(&error) });
                    continue;
                };
                if daemon.ending.load(Ordering::Acquire) {
                    // The client repeats a call that has not begun when the connection ends.
                    let text = "Waiting for an earlier daemon to end".into();
                    let _ = out.send(FromDaemon::Progress { id, text });
                    continue;
                }
                let _ = out.send(FromDaemon::Begun { id });
                let lasting = tools::survives_its_caller(&tool);
                let call = call(daemon.clone(), session, id, tool, args, out.clone(), answers.clone());
                let task = tokio::spawn(call);
                if !lasting {
                    running.retain(|_, handle| !handle.is_finished());
                    running.insert(id, task.abort_handle());
                }
            }
            ToDaemon::Answer { id, yes } => {
                if let Some(waiting) = lock(&answers).remove(&id) {
                    let _ = waiting.send(yes);
                }
            }
            ToDaemon::Cancel { id } => {
                lock(&answers).remove(&id);
                if let Some(handle) = running.remove(&id) {
                    handle.abort();
                }
            }
            ToDaemon::Quit => daemon.quit.notify_one(),
        }
    }
    lock(&answers).clear();
    for handle in running.into_values() {
        handle.abort();
    }
}

/// Counts running calls, also those that are aborted.
struct Counted(Arc<Daemon>);

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.calls.fetch_sub(1, Ordering::AcqRel);
    }
}

async fn call(
    daemon: Arc<Daemon>,
    session: Session,
    id: u64,
    tool: String,
    args: Value,
    out: mpsc::UnboundedSender<FromDaemon>,
    answers: Answers,
) {
    daemon.calls.fetch_add(1, Ordering::AcqRel);
    let _counted = Counted(daemon.clone());
    let progress = {
        let out = out.clone();
        Arc::new(move |text: String| {
            let _ = out.send(FromDaemon::Progress { id, text });
        })
    };
    let confirm = {
        let out = out.clone();
        Arc::new(move |question: String| {
            let (tx, rx) = oneshot::channel();
            lock(&answers).insert(id, tx);
            let _ = out.send(FromDaemon::Confirm { id, question });
            rx
        })
    };
    let context = CallContext { daemon, session, progress, confirm, depth: 0 };
    // A mistake in a tool must not leave the session without an answer.
    let reply = AssertUnwindSafe(tools::call(&context, &tool, args)).catch_unwind().await;
    let reply = reply.unwrap_or_else(|_| {
        let text = format!("{tool} has crashed inside of the daemon");
        Reply::failure(&hinted(text, "the journal has the reason: journalctl --user -t qemu-mcp"))
    });
    let _ = out.send(FromDaemon::Done { id, reply });
}

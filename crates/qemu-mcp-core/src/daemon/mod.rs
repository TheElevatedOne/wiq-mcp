//! The background process. It owns the connection to the VMs, so that a save, a capture or
//! a USB device that changes its ID do not depend on the session that asked for them.

pub mod hooks;

use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use nusb::hotplug::HotplugEvent;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;

use crate::config::Config;
use crate::ipc::{FromDaemon, Session, ToDaemon, VERSION, socket_path};
use crate::tools::{self, Context as CallContext};
use crate::usb::Device;
use crate::vm::Vm;

/// The daemon ends after this long without a VM in use.
const LINGER: Duration = Duration::from_secs(300);

pub struct Daemon {
    config: Mutex<Option<(Option<SystemTime>, Arc<Config>)>>,
    vms: Mutex<HashMap<String, Arc<Vm>>>,
    /// Connected MCP servers per session.
    connected: Mutex<HashMap<String, usize>>,
    calls: AtomicUsize,
    last_active: Mutex<Instant>,
}

impl Daemon {
    /// The config, read again when the file has changed.
    pub fn config(&self) -> Result<Arc<Config>> {
        let changed = Config::changed_at();
        let mut slot = self.config.lock().unwrap();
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
        let config = match self.config() {
            Ok(config) => config,
            // A mistake in the file must not keep a running VM from being saved.
            Err(e) => {
                let vms = self.vms();
                let mut in_use = vms.iter().filter(|vm| vm.in_use() && name.is_none_or(|n| n == vm.name));
                return in_use.next().cloned().ok_or(e);
            }
        };
        let (name, vm_config) = config.pick(name)?;
        let mut vms = self.vms.lock().unwrap();
        if let Some(vm) = vms.get(&name)
            && (vm.in_use() || Arc::ptr_eq(&vm.global, &config))
        {
            return Ok(vm.clone());
        }
        let vm = Vm::new(name.clone(), vm_config, config)?;
        vms.insert(name, vm.clone());
        Ok(vm)
    }

    pub fn vms(&self) -> Vec<Arc<Vm>> {
        self.vms.lock().unwrap().values().cloned().collect()
    }

    fn busy(&self) -> bool {
        self.calls.load(Ordering::Acquire) > 0 || self.vms().iter().any(|vm| vm.in_use())
    }

    fn is_connected(&self, session: &str) -> bool {
        self.connected.lock().unwrap().contains_key(session)
    }
}

pub async fn run() -> Result<()> {
    let dir = crate::runtime_dir();
    std::fs::create_dir_all(&dir)?;
    std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    let lock = std::fs::File::create(dir.join("daemon.lock"))?;
    // SAFETY: the descriptor belongs to `lock`, which lives until the end.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        bail!("another daemon is running");
    }
    let _ = std::fs::remove_file(socket_path());
    let listener = UnixListener::bind(socket_path()).context("cannot open the socket")?;

    let daemon = Arc::new(Daemon {
        config: Mutex::new(None),
        vms: Mutex::default(),
        connected: Mutex::default(),
        calls: AtomicUsize::new(0),
        last_active: Mutex::new(Instant::now()),
    });
    // Creating the VMs takes over what an earlier daemon left running.
    match daemon.config() {
        Ok(config) => {
            for name in config.vm.keys() {
                if let Err(e) = daemon.vm(Some(name)) {
                    eprintln!("{name}: {e:#}");
                }
            }
        }
        Err(e) => eprintln!("{e:#}"),
    }
    tokio::spawn(watch_usb(daemon.clone()));

    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                if let Ok((stream, _)) = accepted {
                    tokio::spawn(serve(daemon.clone(), stream));
                }
            }
            _ = tick.tick() => {
                for vm in daemon.vms() {
                    let daemon = daemon.clone();
                    tokio::spawn(async move { vm.tick(|id| daemon.is_connected(id)).await });
                }
                let mut last = daemon.last_active.lock().unwrap();
                if daemon.busy() {
                    *last = Instant::now();
                } else if last.elapsed() > LINGER {
                    break;
                }
            }
            // A running VM stays as it is; the next daemon takes over.
            _ = terminate.recv() => break,
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    let _ = std::fs::remove_file(socket_path());
    Ok(())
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
            match &event {
                HotplugEvent::Connected(info) => {
                    let device = Device::from_info(info);
                    tokio::spawn(async move { vm.usb_arrived(device).await });
                }
                HotplugEvent::Disconnected(_) => {
                    tokio::spawn(async move { vm.usb_left().await });
                }
            }
        }
    }
}

type Answers = Arc<Mutex<HashMap<u64, oneshot::Sender<bool>>>>;

async fn serve(daemon: Arc<Daemon>, stream: UnixStream) {
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    let Ok(Some(line)) = lines.next_line().await else { return };
    let Ok(ToDaemon::Hello { session, .. }) = serde_json::from_str(&line) else { return };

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
    let _ = out.send(FromDaemon::Hello { version: VERSION.into(), busy: daemon.busy() });
    if session.lasting {
        *daemon.connected.lock().unwrap().entry(session.id.clone()).or_default() += 1;
    }

    let answers: Answers = Arc::default();
    let mut running: HashMap<u64, AbortHandle> = HashMap::new();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(message) = serde_json::from_str::<ToDaemon>(&line) else { continue };
        match message {
            ToDaemon::Hello { .. } => {}
            ToDaemon::Call { id, tool, args } => {
                let lasting = tools::survives_its_caller(&tool);
                let call = call(daemon.clone(), session.clone(), id, tool, args, out.clone(), answers.clone());
                let task = tokio::spawn(call);
                if !lasting {
                    running.retain(|_, handle| !handle.is_finished());
                    running.insert(id, task.abort_handle());
                }
            }
            ToDaemon::Answer { id, yes } => {
                if let Some(waiting) = answers.lock().unwrap().remove(&id) {
                    let _ = waiting.send(yes);
                }
            }
            ToDaemon::Cancel { id } => {
                answers.lock().unwrap().remove(&id);
                if let Some(handle) = running.remove(&id) {
                    handle.abort();
                }
            }
            ToDaemon::Quit => {
                if !daemon.busy() {
                    let _ = std::fs::remove_file(socket_path());
                    std::process::exit(0);
                }
            }
        }
    }
    answers.lock().unwrap().clear();
    for handle in running.into_values() {
        handle.abort();
    }
    if session.lasting {
        let mut connected = daemon.connected.lock().unwrap();
        if let Some(count) = connected.get_mut(&session.id) {
            *count -= 1;
            if *count == 0 {
                connected.remove(&session.id);
            }
        }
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
            answers.lock().unwrap().insert(id, tx);
            let _ = out.send(FromDaemon::Confirm { id, question });
            rx
        })
    };
    let context = CallContext { daemon, session, progress, confirm, depth: 0 };
    let reply = tools::call(&context, &tool, args).await;
    let _ = out.send(FromDaemon::Done { id, reply });
}

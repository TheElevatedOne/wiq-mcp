//! One virtual machine: who uses it, and starting and saving it.
//!
//! The saved state is used up the moment the VM starts. From then on the only thing that
//! brings it back is a save, so whatever happens in between, a VM that this program has
//! started must stay known until it is saved, and one that somebody else has started must
//! not be touched.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use image::RgbImage;
use qemu_mcp_proto::{Info, Op};
use serde::{Deserialize, Serialize};
use tokio::time::timeout;

use crate::backend::{self, Backend, Power, on};
use crate::capture::Capture;
use crate::config::{Channel, Config, NoSavedState, StartMode, StopMode, VmConfig, expand};
use crate::daemon::hooks;
use crate::guest::helper::Event;
use crate::guest::{Guest, Remote, hex};
use crate::ipc::Session;
use crate::reply::{hinted, human_size};
use crate::runlog::RunLog;
use crate::screen::{View, is_blank};
use crate::tools::{Forward, Pipe};
use crate::usb::{Attachment, Device, Watched};

/// A session that lost its connection may come back within this time.
const GRACE: Duration = Duration::from_secs(60);
/// After this long a save that failed is tried again.
const RETRY: Duration = Duration::from_secs(300);
/// Calls that go on without their session have to end within this time.
const LAST_CALLS: Duration = Duration::from_secs(30 * 60);
/// A state between on and off has to end within this time.
const SETTLE: Duration = Duration::from_secs(90);
/// For one capture, when the VM is about to be saved.
const STOP_CAPTURE: Duration = Duration::from_secs(300);
/// The hypervisor answers a question at once, unless it hangs.
const ANSWER: Duration = Duration::from_secs(30);
/// Reading or writing the memory of a large VM on a slow disk.
const WORK: Duration = Duration::from_secs(60 * 60);

/// Reports what is going on during a long call.
pub type Progress = Arc<dyn Fn(String) + Send + Sync>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Holder {
    pub session: Session,
    pub purpose: String,
    /// Unix time
    pub since: i64,
}

impl Holder {
    pub fn minutes(&self) -> i64 {
        ((chrono::Utc::now().timestamp() - self.since) / 60).max(0)
    }
}

pub struct Job {
    pub remote: Remote,
    pub command: String,
    pub started: Instant,
    /// Output up to here was already returned.
    pub seen: u64,
    pub finished: bool,
}

pub struct VmState {
    pub holder: Option<Holder>,
    /// Set while the VM runs because this program started it: which run of the VM that is.
    /// Empty as long as the hypervisor has not said it.
    pub ours: Option<String>,
    /// Counts the starts by this program.
    starts: u64,
    /// The VM is being saved or turned off, and no tool gets in any more.
    pub closing: bool,
    /// The sessions of all calls that are being worked on.
    calls: Vec<String>,
    pub last_used: Instant,
    renew_at: Instant,
    /// When the holder's MCP server disconnected.
    pub gone_since: Option<Instant>,
    /// When and why the last save failed.
    pub save_failed: Option<(Instant, String)>,
    /// Sessions that get an `after_save` at the end of this run.
    hooked: Vec<Session>,
    /// Sessions that had the VM before, and how that ended.
    farewells: BTreeMap<String, String>,
    /// The last trouble that went to the journal, so that it is not repeated every tick.
    trouble: String,
    pub usb: Vec<Attachment>,
    /// Things that happened between two calls. The next answer reports them.
    pub events: Vec<String>,
    pub jobs: BTreeMap<u32, Job>,
    pub next_job: u32,
    pub captures: BTreeMap<String, Capture>,
    /// The last picture of each session.
    pub views: HashMap<String, (View, RgbImage)>,
    pub log: Option<Arc<RunLog>>,
    pub forwards: BTreeMap<u16, Forward>,
    pub pipes: BTreeMap<String, Arc<Pipe>>,
}

pub struct Vm {
    pub name: String,
    pub config: VmConfig,
    pub global: Arc<Config>,
    pub backend: Arc<dyn Backend>,
    pub guest: Guest,
    pub watched: Watched,
    state: Mutex<VmState>,
    /// Held while the VM starts or saves.
    lifecycle: tokio::sync::Mutex<()>,
    /// Held while a USB device goes into the VM or out of it.
    hardware: tokio::sync::Mutex<()>,
}

/// What a restarted daemon has to know.
#[derive(Serialize, Deserialize)]
struct Saved {
    run_id: String,
    /// Somebody else started the VM; a session only uses it.
    #[serde(default)]
    foreign: bool,
    holder: Option<Holder>,
    #[serde(default)]
    hooked: Vec<Session>,
    log: Option<PathBuf>,
    usb: Vec<(Device, crate::backend::UsbAddress, crate::config::UsbPattern)>,
    /// The config the VM was started with, for a daemon that finds another one.
    #[serde(default)]
    config: String,
}

/// A VM that an earlier daemon has left running.
pub struct Left {
    pub name: String,
    pub config: String,
}

pub fn left_behind() -> Vec<Left> {
    let Ok(files) = std::fs::read_dir(crate::runtime_dir()) else { return Vec::new() };
    let left = files.flatten().filter_map(|file| {
        let name = file.file_name().to_str()?.strip_suffix(".json")?.to_owned();
        let saved: Saved = serde_json::from_slice(&std::fs::read(file.path()).ok()?).ok()?;
        Some(Left { name, config: saved.config })
    });
    left.collect()
}

/// Keeps tools out of a VM that is being saved.
struct Closing<'a>(&'a Vm);

impl Drop for Closing<'_> {
    fn drop(&mut self) {
        self.0.state().closing = false;
    }
}

/// A call that is being worked on. It counts as use of the VM until it ends.
pub struct Using {
    vm: Arc<Vm>,
    session: String,
}

impl Drop for Using {
    fn drop(&mut self) {
        let mut state = self.vm.state();
        if let Some(at) = state.calls.iter().position(|id| *id == self.session) {
            state.calls.swap_remove(at);
        }
        if state.holder.as_ref().is_some_and(|h| h.session.id == self.session) {
            state.last_used = Instant::now();
        }
    }
}

impl Vm {
    pub fn new(name: String, config: VmConfig, global: Arc<Config>) -> Result<Arc<Self>> {
        let backend = backend::open(&name, &config)?;
        Ok(Self::with_backend(name, config, global, backend))
    }

    pub fn with_backend(name: String, config: VmConfig, global: Arc<Config>, backend: Arc<dyn Backend>) -> Arc<Self> {
        let now = Instant::now();
        let vm = Arc::new(Self {
            guest: Guest::new(backend.clone(), config.clone()),
            state: Mutex::new(VmState {
                holder: None,
                ours: None,
                starts: 0,
                closing: false,
                calls: Vec::new(),
                last_used: now,
                renew_at: now,
                gone_since: None,
                save_failed: None,
                hooked: Vec::new(),
                farewells: BTreeMap::new(),
                trouble: String::new(),
                usb: Vec::new(),
                events: Vec::new(),
                jobs: BTreeMap::new(),
                next_job: 1,
                captures: BTreeMap::new(),
                views: HashMap::new(),
                log: None,
                forwards: BTreeMap::new(),
                pipes: BTreeMap::new(),
            }),
            name,
            config,
            global,
            backend,
            watched: Watched::default(),
            lifecycle: tokio::sync::Mutex::new(()),
            hardware: tokio::sync::Mutex::new(()),
        });
        vm.adopt();
        vm
    }

    /// For questions and small changes. Nothing may wait for ever for libvirt or QEMU.
    pub async fn ask<T: Send + 'static>(
        &self,
        question: impl FnOnce(&dyn Backend) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        timeout(ANSWER, on(&self.backend, question)).await.unwrap_or_else(|_| {
            Err(hinted(
                "the hypervisor does not answer",
                "report it to the user: libvirt or QEMU hangs. A VM runs on without libvirt",
            ))
        })
    }

    async fn work<T: Send + 'static>(
        &self,
        work: impl FnOnce(&dyn Backend) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        within(WORK, on(&self.backend, work)).await
    }

    pub fn state(&self) -> MutexGuard<'_, VmState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn log(&self) -> Option<Arc<RunLog>> {
        self.state().log.clone()
    }

    pub fn is_starting_or_saving(&self) -> bool {
        self.lifecycle.try_lock().is_err()
    }

    pub fn in_use(&self) -> bool {
        let state = self.state();
        // A VM that the config wants to keep running needs nobody to look after it.
        let to_save = state.ours.is_some() && self.config.lifecycle.stop != StopMode::LeaveRunning;
        state.holder.is_some() || to_save || self.is_starting_or_saving()
    }

    // ---------------------------------------------------------------- memory

    fn saved_path(&self) -> PathBuf {
        crate::runtime_dir().join(format!("{}.json", self.name))
    }

    /// Writes down what a new daemon needs if this one dies.
    pub fn remember(&self) {
        let path = self.saved_path();
        let state = self.state();
        if state.ours.is_none() && state.holder.is_none() {
            let _ = std::fs::remove_file(path);
            return;
        }
        let saved = Saved {
            run_id: state.ours.clone().unwrap_or_default(),
            foreign: state.ours.is_none(),
            holder: state.holder.clone(),
            hooked: state.hooked.clone(),
            log: state.log.as_ref().map(|l| l.dir.clone()),
            usb: state.usb.iter().filter_map(|a| Some((a.device.clone(), a.address.clone()?, a.pattern))).collect(),
            config: self.global.text.clone(),
        };
        let write = || -> Result<()> {
            // The old file stays until the new one is complete.
            let part = path.with_extension("part");
            let options = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&part);
            options?.write_all(&serde_json::to_vec(&saved)?)?;
            Ok(std::fs::rename(&part, &path)?)
        };
        if let Err(e) = write() {
            eprintln!("{}: cannot write {}: {e:#}", self.name, path.display());
        }
    }

    /// Takes over what an earlier daemon has left. Whether the VM still is in the same run
    /// shows the first look at it; until then it counts as ours, so that it is looked at.
    fn adopt(&self) {
        let path = self.saved_path();
        let Ok(text) = std::fs::read(&path) else { return };
        let saved: Saved = match serde_json::from_slice(&text) {
            Ok(saved) => saved,
            Err(e) => return eprintln!("{}: {} is unreadable: {e}", self.name, path.display()),
        };
        let mut state = self.state();
        state.hooked = saved.hooked;
        if state.hooked.is_empty() && !saved.foreign {
            state.hooked.extend(saved.holder.iter().map(|h| h.session.clone()));
        }
        state.ours = (!saved.foreign).then_some(saved.run_id);
        state.holder = saved.holder;
        state.log = saved.log.map(|dir| Arc::new(RunLog::reopen(dir)));
        state.usb = saved
            .usb
            .into_iter()
            .map(|(device, address, pattern)| Attachment {
                history: vec![device.id()],
                device,
                address: Some(address),
                pattern,
                gone_since: None,
            })
            .collect();
        drop(state);
        self.usb_changed();
    }

    /// Whether the VM still is in the run that this program has started. It may have ended
    /// and been started again by the user while nobody looked.
    pub async fn is_our_run(&self) -> Result<bool> {
        let Some(known) = self.state().ours.clone() else { return Ok(false) };
        let Some(now) = self.ask(|b| b.run_id()).await? else { return Ok(true) };
        let same = known.is_empty() || same_run(&known, &now);
        if same && !known.contains('@') && known != now {
            // Now it is known more exactly.
            self.state().ours = Some(now);
            self.remember();
        }
        Ok(same)
    }

    // ---------------------------------------------------------------- holder

    /// Fails unless `session` may use the VM now.
    pub fn check_holder(&self, session: &Session) -> Result<()> {
        let mut state = self.state();
        match &state.holder {
            Some(holder) if holder.session.id == session.id => {
                if state.closing {
                    return Err(hinted(
                        format!("{} is being saved or turned off right now", self.name),
                        "call vm_start to go on: it waits for the end of the save and continues the VM",
                    ));
                }
                state.last_used = Instant::now();
                Ok(())
            }
            Some(_) => Err(self.taken(&state, session)),
            None => Err(match state.farewells.get(&session.id) {
                Some(text) => hinted(
                    format!("this session does not use {} any more. {text}", self.name),
                    "call vm_start to go on",
                ),
                None => hinted(format!("this session does not use {} yet", self.name), "call vm_start first"),
            }),
        }
    }

    /// Fails if another session has the VM.
    fn check_free(&self, session: &Session) -> Result<()> {
        let state = self.state();
        match &state.holder {
            Some(holder) if holder.session.id != session.id => Err(self.taken(&state, session)),
            _ => Ok(()),
        }
    }

    /// The other session that has the VM.
    pub fn other_holder(&self, session: &Session) -> Option<Holder> {
        self.state().holder.clone().filter(|h| h.session.id != session.id)
    }

    /// The user takes the VM from the session that has it.
    pub fn take_from(&self, holder: &Holder, session: &Session) -> Result<()> {
        {
            let mut state = self.state();
            if state.holder.as_ref().is_none_or(|h| h.session.id != holder.session.id || h.since != holder.since) {
                bail!("{} has changed hands since the question was asked", self.name);
            }
            let text = "The user has taken it over in a terminal.".into();
            state.farewells.insert(holder.session.id.clone(), text);
            let purpose = "taken over in a terminal".into();
            state.holder = Some(Holder { session: session.clone(), purpose, since: chrono::Utc::now().timestamp() });
            state.last_used = Instant::now();
            state.gone_since = None;
            state.views.clear();
        }
        self.remember();
        Ok(())
    }

    fn taken(&self, state: &VmState, caller: &Session) -> anyhow::Error {
        let Some(holder) = &state.holder else { return anyhow::anyhow!("{} is not free", self.name) };
        let minutes = holder.minutes();
        let purpose = if holder.purpose.is_empty() { "no purpose given" } else { &holder.purpose };
        let text = format!("{} is in use by {} for {minutes} min: {purpose}", self.name, holder.session.describe());
        match state.gone_since {
            Some(gone) => hinted(
                format!("{text}. That session has ended {} s ago", gone.elapsed().as_secs()),
                format!("wait: the VM is saved {} s after the end of a session and free then", GRACE.as_secs()),
            ),
            None if caller.person => {
                hinted(text, "wait for it, or end its use with `qemu-mcp vm save`, which asks you first")
            }
            None if holder.session.is_terminal() => {
                hinted(text, "ask the user, who works with it in a terminal, or do other work first")
            }
            None => hinted(
                text,
                "ask that session to finish and call vm_save (SendMessage reaches it), or do other work first",
            ),
        }
    }

    fn claim(&self, session: &Session, purpose: &str) -> Result<()> {
        self.check_free(session)?;
        let mut state = self.state();
        let mut session = session.clone();
        let holder = match state.holder.take() {
            Some(before) => {
                // The command line of a session comes and goes, its MCP server stays.
                session.lasting |= before.session.lasting;
                let purpose = if purpose.is_empty() { before.purpose } else { purpose.to_owned() };
                Holder { session, purpose, since: before.since }
            }
            None => {
                state.events.clear();
                state.views.clear();
                let purpose = if purpose.is_empty() && !session.lasting { "used from a terminal" } else { purpose };
                Holder { session, purpose: purpose.to_owned(), since: chrono::Utc::now().timestamp() }
            }
        };
        state.farewells.remove(&holder.session.id);
        state.holder = Some(holder);
        state.last_used = Instant::now();
        state.gone_since = None;
        Ok(())
    }

    /// Gives the VM free without saving it.
    pub fn release(&self) {
        {
            let mut state = self.state();
            state.holder = None;
            state.gone_since = None;
            state.views.clear();
            state.last_used = Instant::now();
            if state.ours.is_none() {
                state.log = None;
            }
        }
        self.remember();
    }

    /// Notes that a call of `session` is being worked on.
    pub fn using(self: &Arc<Self>, session: &Session) -> Using {
        self.state().calls.push(session.id.clone());
        Using { vm: self.clone(), session: session.id.clone() }
    }

    /// Calls count as use, and some of them turn the VM off and on by themselves. One that
    /// never ends must not keep the VM awake for ever, though.
    fn has_running_call(&self) -> bool {
        let state = self.state();
        let Some(holder) = &state.holder else { return false };
        let limit = if state.gone_since.is_some() { LAST_CALLS } else { self.busy_limit() };
        state.calls.contains(&holder.session.id) && state.last_used.elapsed() < limit
    }

    fn busy_limit(&self) -> Duration {
        let defaults = &self.global.defaults;
        Duration::from_secs(defaults.busy_limit_minutes.max(defaults.idle_save_minutes).saturating_mul(60))
    }

    // ---------------------------------------------------------------- hooks

    async fn hook(&self, command: &str, session: &Session) -> Result<()> {
        hooks::run(command, session, &self.global.hooks.pass_env).await?;
        let mut state = self.state();
        if !state.hooked.iter().any(|s| s.id == session.id) {
            state.hooked.push(session.clone());
        }
        Ok(())
    }

    /// Tells every session that a hook has run for that the VM is off. A failure is only logged.
    async fn after_save(&self) {
        let hooked = self.state().hooked.clone();
        for session in hooked {
            if let Some(hook) = &self.global.hooks.after_save
                && let Err(e) = hooks::run(hook, &session, &self.global.hooks.pass_env).await
            {
                eprintln!("{}: the after_save hook failed: {e:#}", self.name);
            }
        }
        self.state().hooked.clear();
    }

    /// Runs the `renew` hook when it is time.
    async fn renew(&self) {
        let Some(hook) = &self.global.hooks.renew else { return };
        let session = {
            let mut state = self.state();
            if state.ours.is_none() || Instant::now() < state.renew_at {
                return;
            }
            state.renew_at = Instant::now() + Duration::from_secs(self.global.hooks.renew_minutes.max(1) * 60);
            // Between two sessions the last one still stands for the VM.
            state.holder.as_ref().map(|h| h.session.clone()).or_else(|| state.hooked.last().cloned())
        };
        let Some(session) = session else { return };
        if let Err(e) = self.hook(hook, &session).await {
            let text = format!("The renew hook failed: {e:#}");
            let mut state = self.state();
            state.renew_at = Instant::now() + RETRY;
            if state.holder.is_some() && !state.events.contains(&text) {
                state.events.push(text);
            }
        }
    }

    // ---------------------------------------------------------------- start

    /// Starts the VM and waits until it can be used. Returns lines about what happened.
    pub async fn start(self: &Arc<Self>, session: &Session, purpose: &str, progress: &Progress) -> Result<Vec<String>> {
        let _guard = match self.lifecycle.try_lock() {
            Ok(guard) => guard,
            Err(_) => {
                // After a save the VM is free. The start of another session is not worth waiting for.
                if !self.state().closing {
                    self.check_free(session)?;
                }
                progress(format!("{} is being started or saved, waiting", self.name));
                self.lifecycle.lock().await
            }
        };
        let had_it = self.state().holder.is_some();
        self.claim(session, purpose)?;
        self.remember();
        let result = self.start_locked(session, progress).await;
        if result.is_err() && !had_it && self.state().ours.is_none() {
            self.release();
        }
        self.remember();
        result
    }

    async fn start_locked(self: &Arc<Self>, session: &Session, progress: &Progress) -> Result<Vec<String>> {
        let mut lines = Vec::new();
        let begin = Instant::now();
        let resumed = loop {
            let power = self.ask(|b| b.power()).await?;
            let off = matches!(power, Power::Off { .. });
            if self.state().ours.is_some() && (off || !self.is_our_run().await?) {
                lines.push(format!("The last run of {} had ended without this program.", self.name));
                lines.extend(self.wind_down(&power, STOP_CAPTURE, progress).await);
                self.forget_run().await;
            }
            let trouble = match power {
                Power::Off { saved } => {
                    let (resumed, notes) = self.power_on(session, saved, progress).await?;
                    lines.extend(notes);
                    break resumed;
                }
                Power::Running if self.state().ours.is_some() => {
                    lines.push(format!("{} is already running.", self.name));
                    lines.extend(self.join_hooks(session).await);
                    break true;
                }
                Power::Running => {
                    lines.push(format!(
                        "{} was already running, so somebody else started it. It will not be saved or stopped by this program.",
                        self.name
                    ));
                    break true;
                }
                Power::Paused => self.ask(|b| b.pause(false)).await.err(),
                Power::Other(_) => None,
            };
            if begin.elapsed() > SETTLE {
                let text = format!("{} is {power} and does not go on", self.name);
                return Err(trouble.map_or_else(|| anyhow::anyhow!(text.clone()), |e| e.context(text.clone())));
            }
            progress(format!("{} is {power}, waiting", self.name));
            tokio::time::sleep(Duration::from_millis(500)).await;
        };
        if self.state().log.is_none() {
            match RunLog::create(&self.name) {
                Ok(log) => self.state().log = Some(Arc::new(log)),
                Err(e) => lines.push(format!("This run is not logged: {e:#}")),
            }
        }
        match self.wait_until_usable(resumed, progress).await {
            Ok(more) => lines.extend(more),
            Err(e) => {
                if matches!(self.ask(|b| b.power()).await, Ok(Power::Off { .. })) {
                    self.forget_run().await;
                }
                return Err(e);
            }
        }
        self.state().last_used = Instant::now();
        Ok(lines)
    }

    /// Returns whether the VM continues from its saved state, and lines about the start.
    async fn power_on(
        self: &Arc<Self>,
        session: &Session,
        saved: bool,
        progress: &Progress,
    ) -> Result<(bool, Vec<String>)> {
        // Two VMs that start at the same time must not both count the same free RAM.
        static ROOM: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        if !saved
            && self.config.lifecycle.start == StartMode::Resume
            && self.config.lifecycle.no_saved_state == NoSavedState::Refuse
        {
            return Err(hinted(
                format!("{} has no saved state, and the config refuses to boot it", self.name),
                "ask the user to start the VM once, or to set lifecycle.no_saved_state = \"boot\"",
            ));
        }
        let room = ROOM.lock().await;
        self.check_ram().await?;
        let hooks = &self.global.hooks;
        if let Some(hook) = &hooks.before_start {
            self.hook(hook, session).await.map_err(|e| {
                hinted(
                    format!("{} was not started: {e:#}", self.name),
                    "do what this message says, then call vm_start again",
                )
            })?;
        }
        progress(format!("{} {}", if saved { "Resuming" } else { "Booting" }, self.name));
        {
            // Written down before it happens: if this process dies now, the next one still
            // knows who has to save the VM.
            let mut state = self.state();
            state.ours = Some(String::new());
            state.starts += 1;
            state.hooked.retain(|s| s.id != session.id);
            state.hooked.push(session.clone());
            state.renew_at = Instant::now() + Duration::from_secs(hooks.renew_minutes.max(1) * 60);
            state.save_failed = None;
            state.log = None;
        }
        self.remember();
        let mut lines = Vec::new();
        if let Err(e) = self.work(|b| b.start()).await {
            lines.push(self.after_failed_start(saved, e).await?);
        }
        drop(room);
        // The user may have saved it while it was paused.
        if matches!(self.ask(|b| b.power()).await, Ok(Power::Paused)) {
            let _ = self.ask(|b| b.pause(false)).await;
        }
        self.drop_outdated_state().await;
        if let Err(e) = self.is_our_run().await {
            eprintln!("{}: the number of this run is not known yet: {e:#}", self.name);
        }
        let booted = self.ask(|b| b.has_booted()).await.unwrap_or(false);
        lines.push(match (saved, booted) {
            (true, false) => format!("{} continues from its saved state.", self.name),
            (true, true) => format!(
                "{} had a saved state, but it was incomplete, so the VM was booted. Programs that were open before are \
                 closed.",
                self.name
            ),
            (false, _) => format!(
                "{} had no saved state, so it was booted. Programs that were open before are closed.",
                self.name
            ),
        });
        if let Some(hook) = &hooks.after_start
            && let Err(e) = self.hook(hook, session).await
        {
            lines.push(format!("The after_start hook failed: {e:#}"));
        }
        Ok((saved && !booted, lines))
    }

    /// A start can fail and the VM run nevertheless, for example if libvirtd was restarted
    /// meanwhile. Returns a line about it, or the reason why the VM does not run.
    async fn after_failed_start(&self, saved: bool, error: anyhow::Error) -> Result<String> {
        let power = match self.ask(|b| b.power()).await {
            Ok(power) => power,
            // It stays ours until somebody can say what became of it.
            Err(_) => return Err(error.context(format!("{} may not have started", self.name))),
        };
        if power.is_on() && !format!("{error:#}").contains("already") {
            return Ok(format!("{} runs, although the start reported an error: {error:#}", self.name));
        }
        self.forget_run().await;
        Err(match power {
            Power::Off { saved: true } => hinted(
                format!("{} could not continue from its saved state: {error:#}", self.name),
                "the saved state was kept. Report this to the user; only they decide whether to discard it \
                 (vm_power with action discard_saved_state) and boot the VM anew",
            ),
            Power::Off { saved: false } if saved => error.context(format!(
                "{} could not be started, and the hypervisor has dropped its saved state as unusable",
                self.name
            )),
            power if power.is_on() => hinted(
                format!("somebody else has started {} at the same moment", self.name),
                "call vm_start again to use it. It will not be saved or stopped by this program then",
            ),
            _ => error.context(format!("{} could not be started", self.name)),
        })
    }

    /// A session that takes over a running VM has not run a hook yet.
    async fn join_hooks(&self, session: &Session) -> Option<String> {
        let hook = self.global.hooks.renew.as_ref()?;
        if self.state().hooked.iter().any(|s| s.id == session.id) {
            return None;
        }
        self.hook(hook, session).await.err().map(|e| format!("The renew hook failed: {e:#}"))
    }

    async fn check_ram(&self) -> Result<()> {
        let Some(needed) = self.ask(|b| b.memory_bytes()).await? else { return Ok(()) };
        let free = available_ram().unwrap_or(u64::MAX);
        let reserve = (self.global.defaults.min_free_ram_gb * (1u64 << 30) as f64) as u64;
        if free < needed.saturating_add(reserve) {
            return Err(hinted(
                format!(
                    "not enough RAM: {} needs {}, {} have to stay free, and only {} are available",
                    self.name,
                    human_size(needed),
                    human_size(reserve),
                    human_size(free)
                ),
                "wait until other programs have ended, or ask the user to close some",
            ));
        }
        Ok(())
    }

    /// Waits for the guest, then sets its clock and updates the helper. Problems end up in
    /// the answer; screenshots and keys still work without a helper. Fails only if the VM
    /// goes off again.
    async fn wait_until_usable(self: &Arc<Self>, resumed: bool, progress: &Progress) -> Result<Vec<String>> {
        let mut lines = Vec::new();
        let deadline = Instant::now() + self.config.start_timeout(resumed);
        let channel = self.config.channel();
        progress("Waiting for the guest".into());
        // Before `setup` nobody inside could answer.
        let deaf = channel == Channel::Helper && !self.has_helper_port().await;
        let ready = loop {
            if deaf {
                break false;
            }
            let ready = match channel {
                // Nobody inside answers, so the first picture has to do.
                Channel::None => self.ask(|b| b.screenshot()).await.is_ok_and(|p| !is_blank(&p)),
                _ => timeout(Duration::from_secs(60), self.guest.ready()).await.unwrap_or(false),
            };
            if ready || Instant::now() > deadline {
                break ready;
            }
            if let Ok(power @ Power::Off { .. }) = self.ask(|b| b.power()).await {
                bail!("{} went off again while it was starting. It is {power} now", self.name);
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        };
        if channel == Channel::None {
            return Ok(lines);
        }
        if !ready {
            let doctor = if deaf {
                format!("run `qemu-mcp setup {}` once", self.name)
            } else {
                format!("`qemu-mcp doctor {}` names what is missing", self.name)
            };
            lines.push(format!("The guest does not answer. Only screenshot, mouse and keyboard work; {doctor}."));
            return Ok(lines);
        }
        if self.config.lifecycle.sync_clock
            && let Err(e) = within(Duration::from_secs(60), self.guest.sync_clock()).await
        {
            lines.push(format!("The clock of the guest could not be set: {e:#}"));
        }
        if channel == Channel::Helper {
            match within(Duration::from_secs(180), self.update_helper()).await {
                Ok(true) => lines.push("The guest helper was updated.".into()),
                Ok(false) => {}
                Err(e) => lines.push(format!("The guest helper could not be updated: {e:#}")),
            }
        }
        Ok(lines)
    }

    /// Whether the running VM has the device through which the helper talks. Yes in doubt.
    async fn has_helper_port(&self) -> bool {
        let ports = self.ask(|b| b.libvirt().map(|l| l.channels(false)).transpose()).await;
        !matches!(ports, Ok(Some(ports)) if ports.iter().all(|p| p != qemu_mcp_proto::PORT_NAME))
    }

    /// Sends a newer helper into the guest. Returns whether it did.
    pub async fn update_helper(&self) -> Result<bool> {
        let Some(path) = self.helper_program() else { return Ok(false) };
        let bytes = std::fs::read(&path)?;
        let sha256 = hex(&<sha2::Sha256 as sha2::Digest>::digest(&bytes));
        let info: Info = self.guest.info().await?;
        if info.sha256 == sha256 {
            return Ok(false);
        }
        let mut exchange = self.guest.helper().await?.open(Op::Update { sha256: sha256.clone() }).await?;
        exchange.send(&bytes).await?;
        exchange.finish_sending().await?;
        while !matches!(exchange.next().await?, Event::Done(_)) {}
        drop(exchange);
        self.guest.disconnect().await;
        for _ in 0..15 {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if let Ok(info) = self.guest.info().await
                && info.sha256 == sha256
            {
                return Ok(true);
            }
        }
        bail!("the new helper did not start")
    }

    /// `qemu-mcp-guest.exe` on this computer.
    pub fn helper_program(&self) -> Option<PathBuf> {
        const NAME: &str = "qemu-mcp-guest.exe";
        if let Some(path) = &self.global.defaults.guest_helper {
            return Some(expand(path)).filter(|p| p.is_file());
        }
        let program = std::env::current_exe().ok()?;
        let dir = program.parent()?;
        [
            dir.join(NAME),
            dir.join("../lib/qemu-mcp").join(NAME),
            // Beside a build from source
            dir.join("../x86_64-pc-windows-gnu/release").join(NAME),
        ]
        .into_iter()
        .find(|p| p.is_file())
    }

    // ---------------------------------------------------------------- save

    /// Ends the use of the VM the way the config says. Runs to its end even if the session
    /// that asked for it is gone.
    pub async fn save(self: &Arc<Self>, session: &Session, progress: &Progress) -> Result<Vec<String>> {
        self.check_free(session)?;
        if self.is_starting_or_saving() {
            progress(format!("{} is being started or saved, waiting", self.name));
        }
        let _guard = self.lifecycle.lock().await;
        // While this waited, the VM may have been saved and started again by the next session.
        self.check_free(session)?;
        {
            let state = self.state();
            if state.holder.is_none() && state.ours.is_none() {
                let nothing = || format!("{} is not in use by this program, so there is nothing to save.", self.name);
                return Ok(vec![state.farewells.get(&session.id).cloned().unwrap_or_else(nothing)]);
            }
        }
        self.end(progress).await
    }

    /// The user logs out. Later nobody would save the VM.
    pub async fn save_for_good(self: &Arc<Self>) {
        let _guard = self.lifecycle.lock().await;
        if self.state().ours.is_none() {
            return;
        }
        match self.end(&quiet()).await {
            Ok(lines) => eprintln!("{}: {}", self.name, lines.join(" ")),
            Err(e) => eprintln!("{}: {e:#}", self.name),
        }
    }

    /// With `lifecycle` held.
    async fn end(self: &Arc<Self>, progress: &Progress) -> Result<Vec<String>> {
        let _closing = self.close();
        let power = self.ask(|b| b.power()).await.with_context(|| format!("{} was not saved", self.name))?;
        let off = matches!(power, Power::Off { .. });
        let ours = !off && self.is_our_run().await.with_context(|| format!("{} was not saved", self.name))?;
        let mut lines = self.wind_down(&power, STOP_CAPTURE, progress).await;
        if !ours {
            let text = match power {
                Power::Off { saved } => self.went_off(saved),
                _ => format!("{} is free again. It keeps running, because somebody else started it.", self.name),
            };
            lines.push(text.clone());
            self.finish(text).await;
            return Ok(lines);
        }
        let begin = Instant::now();
        let result = match self.config.lifecycle.stop {
            StopMode::LeaveRunning => {
                self.release();
                lines.push(format!("{} is free again and keeps running, as the config says.", self.name));
                return Ok(lines);
            }
            StopMode::Save => self
                .save_state(power == Power::Paused, progress)
                .await
                .map(|()| format!("{} was saved in {} s.", self.name, begin.elapsed().as_secs())),
            StopMode::Shutdown => self.shut_down(progress).await.map(|()| format!("{} was shut down.", self.name)),
        };
        match result {
            Ok(text) => {
                lines.push(text.clone());
                self.finish(text).await;
                Ok(lines)
            }
            Err(e) => {
                let still_runs = !matches!(self.ask(|b| b.power()).await, Ok(Power::Off { .. }));
                if still_runs {
                    self.drop_outdated_state().await;
                    self.state().save_failed = Some((Instant::now(), format!("{e:#}")));
                } else {
                    self.finish(format!("{} ended while it was being saved: {e:#}", self.name)).await;
                }
                Err(self.save_error(e, still_runs, &lines))
            }
        }
    }

    /// A VM that runs has changed its disk since the moment for which a saved state was written.
    /// If the hypervisor was interrupted and has left one, using it later would destroy the disk.
    async fn drop_outdated_state(&self) {
        match self.ask(|b| b.drop_outdated_state()).await {
            Ok(false) => {}
            Ok(true) => eprintln!("{}: deleted a saved state from before the present run", self.name),
            Err(e) => eprintln!("{}: cannot tell whether there is an outdated saved state: {e:#}", self.name),
        }
    }

    fn save_error(&self, error: anyhow::Error, still_runs: bool, lines: &[String]) -> anyhow::Error {
        if !still_runs {
            return error.context(format!("{} could not be saved", self.name));
        }
        let before = if lines.is_empty() { String::new() } else { format!(". Before that: {}", lines.join(" ")) };
        hinted(
            format!("{} could not be saved and still runs: {error:#}{before}", self.name),
            format!(
                "repair the cause and call vm_save again. Nothing in the VM is lost. Unused, it is tried again every \
                 {} min",
                RETRY.as_secs() / 60
            ),
        )
    }

    /// Keeps tools out from now on.
    fn close(&self) -> Closing<'_> {
        self.state().closing = true;
        Closing(self)
    }

    /// What to tell about a VM that is off although nobody here has turned it off.
    fn went_off(&self, saved: bool) -> String {
        match saved {
            _ if self.state().ours.as_deref() == Some("") => {
                format!("{} did not start. It is {}.", self.name, Power::Off { saved })
            }
            true => format!(
                "{} is off and has a saved state: somebody else has saved it, or a daemon that was ended meanwhile.",
                self.name
            ),
            false => format!(
                "{} is off, without a saved state: it was shut down from the inside or by somebody else, or it crashed. \
                 vm_start boots it.",
                self.name
            ),
        }
    }

    /// The VM is off or belongs to somebody else: nothing about this run matters any more.
    async fn forget_run(&self) {
        // First the hooks. If this process dies during them, the next one runs them again.
        self.after_save().await;
        {
            let mut state = self.state();
            state.ours = None;
            state.save_failed = None;
            state.usb.clear();
            state.jobs.clear();
            state.captures.clear();
            state.forwards.clear();
            state.pipes.clear();
        }
        self.usb_changed();
        self.remember();
    }

    /// The same, and the session that has the VM loses it.
    async fn finish(&self, farewell: String) {
        self.forget_run().await;
        {
            let mut state = self.state();
            if let Some(holder) = state.holder.take() {
                state.farewells.insert(holder.session.id, farewell);
            }
            state.events.clear();
        }
        self.release();
    }

    /// Stops captures, forwards and pipes, takes USB devices back, closes the channel.
    async fn wind_down(self: &Arc<Self>, power: &Power, limit: Duration, progress: &Progress) -> Vec<String> {
        let mut lines = Vec::new();
        let captures = std::mem::take(&mut self.state().captures);
        if !captures.is_empty() && *power == Power::Paused {
            // A frozen guest cannot end a recording.
            let _ = self.ask(|b| b.pause(false)).await;
        }
        for (name, capture) in captures {
            progress(format!("Stopping the capture {name}"));
            lines.push(match within(limit, capture.stop(self)).await {
                Ok(text) => text,
                Err(e) => format!("The capture {name} could not be stopped cleanly: {e:#}"),
            });
        }
        self.state().forwards.clear();
        self.state().pipes.clear();
        // A device that is on its way into the VM has to arrive before it can be taken out.
        let turn = timeout(Duration::from_secs(60), self.hardware.lock()).await;
        if power.is_on() {
            if !self.state().usb.is_empty() {
                progress("Taking USB devices back".into());
                lines.extend(self.usb_detach(None).await.unwrap_or_else(|e| vec![format!("{e:#}")]));
            }
            lines.extend(self.take_out_the_rest().await);
        } else {
            // QEMU has given them back when it ended.
            self.state().usb.clear();
        }
        drop(turn);
        let _ = timeout(Duration::from_secs(20), self.guest.disconnect()).await;
        lines
    }

    /// Devices can be in the VM although this process does not know it: an attempt to take
    /// one out has failed, or an earlier daemon has put it in. So ask the hypervisor.
    async fn take_out_the_rest(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for _ in 0..3 {
            let left = self.ask(|b| b.usb_attached()).await.unwrap_or_default();
            for device in left {
                let place = format!("USB device {}-{}", device.bus, device.device);
                let alias = device.alias.clone();
                if self.ask(move |b| b.usb_detach(&device)).await.is_ok() {
                    self.state().usb.retain(|a| a.address.as_ref().is_none_or(|address| address.alias != alias));
                    lines.push(format!("{place} was still in the VM and is out now"));
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        }
        lines
    }

    async fn save_state(&self, was_paused: bool, progress: &Progress) -> Result<()> {
        // A saved state looks for the devices in it when it continues, by their number on the
        // bus. By then the number can belong to another device, or to none.
        let left = self.ask(|b| b.usb_attached()).await?;
        if let Some(device) = left.first() {
            bail!("USB device {}-{} cannot be taken out of the VM", device.bus, device.device);
        }
        let result = self.save_with_progress(progress).await;
        // Look at the VM and not only at the answer: the connection can break during a save.
        match (self.ask(|b| b.power()).await, result) {
            (Ok(Power::Off { saved: true }), _) => Ok(()),
            (Ok(Power::Off { saved: false }), Ok(())) => bail!("it is off, but there is no saved state"),
            (Ok(Power::Off { saved: false }), Err(e)) => Err(e.context("it is off without a saved state")),
            (Ok(_), Ok(())) if !self.is_our_run().await.unwrap_or(true) => Ok(()),
            (Ok(power), Ok(())) => bail!("the save reported success, but the VM is still {power}"),
            (Ok(Power::Paused), Err(e)) if !was_paused => {
                let _ = self.ask(|b| b.pause(false)).await;
                Err(e)
            }
            (_, result) => result,
        }
    }

    async fn save_with_progress(&self, progress: &Progress) -> Result<()> {
        let saving = self.work(|b| b.save());
        tokio::pin!(saving);
        let mut tick = tokio::time::interval(Duration::from_secs(3));
        loop {
            tokio::select! {
                result = &mut saving => return result,
                _ = tick.tick() => {
                    let done = self.ask(|b| Ok(b.libvirt().and_then(|l| l.save_progress()))).await;
                    progress(match done {
                        Ok(Some((done, total))) => format!("Saving {}: {} of {}", self.name, human_size(done), human_size(total)),
                        _ => format!("Saving {}", self.name),
                    });
                }
            }
        }
    }

    async fn shut_down(&self, progress: &Progress) -> Result<()> {
        if matches!(self.ask(|b| b.power()).await, Ok(Power::Paused)) {
            // A frozen guest does not hear the request.
            self.ask(|b| b.pause(false)).await?;
        }
        self.ask(|b| b.shutdown()).await?;
        progress(format!("Shutting {} down", self.name));
        for _ in 0..180 {
            if matches!(self.ask(|b| b.power()).await, Ok(Power::Off { .. })) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        Err(hinted(
            format!("{} did not shut down within 3 minutes", self.name),
            "take a screenshot: a program may ask whether to save something",
        ))
    }

    // ---------------------------------------------------------------- power

    /// Shuts the guest down, or cuts its power. Everything that was open in it is lost.
    pub async fn turn_off(self: &Arc<Self>, session: &Session, cut: bool, progress: &Progress) -> Result<Vec<String>> {
        let _guard = self.lifecycle.lock().await;
        self.check_free(session)?;
        let _closing = self.close();
        let power = self.ask(|b| b.power()).await?;
        if let Power::Off { .. } = power {
            return Ok(vec![format!("{} is {power} already.", self.name)]);
        }
        // The power is often cut because the guest hangs, so do not wait long for it.
        let limit = if cut { Duration::from_secs(20) } else { STOP_CAPTURE };
        let mut lines = self.wind_down(&power, limit, progress).await;
        if cut {
            self.ask(|b| b.power_off()).await?;
        } else {
            self.shut_down(progress).await?;
        }
        let text = format!("{} is off, without a saved state. vm_start boots it.", self.name);
        lines.push(text.clone());
        self.finish(text).await;
        Ok(lines)
    }

    /// Puts the VM back to a checkpoint. It is off for a moment, which nobody may take for its end.
    pub async fn restore(self: &Arc<Self>, session: &Session, name: &str, progress: &Progress) -> Result<Vec<String>> {
        let _guard = self.lifecycle.lock().await;
        self.check_holder(session)?;
        let closing = self.close();
        let power = self.ask(|b| b.power()).await?;
        let mut lines = vec![format!("{} is back at the checkpoint {name}.", self.name)];
        // What it has changed is thrown away, so do not wait long for the guest.
        lines.extend(self.wind_down(&power, Duration::from_secs(20), progress).await);
        {
            let mut state = self.state();
            state.jobs.clear();
            // It becomes a new process with another number. As with a start, this is written
            // down before: if the daemon dies now, the next one must not take it for a stranger.
            state.ours = state.ours.take().map(|_| String::new());
        }
        self.remember();
        progress("Going back to the checkpoint".into());
        let id = name.to_owned();
        let notes = self
            .work(move |b| b.libvirt().context("checkpoints need backend = \"libvirt\"")?.checkpoint_restore(&id))
            .await;
        if let Err(e) = self.is_our_run().await {
            eprintln!("{}: the number of this run is not known yet: {e:#}", self.name);
        }
        lines.extend(notes.with_context(|| format!("{} did not go back to the checkpoint {name}", self.name))?);
        // If the VM was off with a saved state, that state belongs to a disk that is gone now.
        self.drop_outdated_state().await;
        drop(closing);
        lines.extend(self.wait_until_usable(true, progress).await?);
        self.state().last_used = Instant::now();
        Ok(lines)
    }

    /// How often this program has started the VM.
    pub fn starts(&self) -> u64 {
        self.state().starts
    }

    /// `starts` is the number from before the user was asked. The answer can take minutes,
    /// and it is about the saved state that existed then.
    pub async fn discard_saved_state(&self, session: &Session, starts: u64) -> Result<()> {
        let _guard = self.lifecycle.lock().await;
        self.check_free(session)?;
        let power = self.ask(|b| b.power()).await?;
        if power != (Power::Off { saved: true }) || self.starts() != starts {
            bail!("{} has been used since the question was asked, so nothing was deleted. It is {power}", self.name);
        }
        self.ask(|b| b.discard_saved_state()).await
    }

    // ---------------------------------------------------------------- USB

    /// Has to be held while a device goes into the VM or out of it. Not given while the VM
    /// is being saved, so that no device ends up in the saved state.
    pub async fn hardware(&self) -> Result<tokio::sync::MutexGuard<'_, ()>> {
        let turn = self.hardware.lock().await;
        if self.state().closing {
            bail!("{} is being saved or turned off", self.name);
        }
        Ok(turn)
    }

    /// A USB device has appeared on the host, or one has left it.
    pub async fn usb_event(self: &Arc<Self>, arrived: Option<Device>) {
        let Ok(_turn) = self.hardware().await else { return };
        match arrived {
            Some(device) => self.usb_arrived(device).await,
            None => self.usb_left().await,
        }
        self.remember();
    }

    // ---------------------------------------------------------------- idle

    /// Called every few seconds. `connected` says whether the MCP server of a session is there.
    pub async fn tick(self: &Arc<Self>, connected: impl Fn(&str) -> bool) {
        // Decide and save under one lock: a session that starts the VM right now must not see
        // it saved for reasons that are over.
        let Ok(_guard) = self.lifecycle.try_lock() else { return };
        let ours = {
            let state = self.state();
            if state.holder.is_none() && (state.ours.is_none() || self.config.lifecycle.stop == StopMode::LeaveRunning)
            {
                return;
            }
            state.ours.is_some()
        };
        self.look_at_connection(connected);
        self.renew().await;
        if self.has_running_call() {
            return;
        }
        let power = self.ask(|b| b.power()).await;
        let paused = matches!(power, Ok(Power::Paused));
        match power {
            Ok(power @ Power::Off { .. }) => return self.clean_up(&power).await,
            Ok(power) if ours => match self.is_our_run().await {
                Ok(true) => {}
                Ok(false) => return self.clean_up(&power).await,
                Err(e) => return self.report(format!("cannot tell which run this is: {e:#}")),
            },
            Ok(_) => {}
            // Without the hypervisor nothing can be saved. The VM runs on without it.
            Err(e) if ours => return self.report(format!("{e:#}")),
            Err(_) => {}
        }
        if !paused {
            self.look_at_jobs().await;
        }
        let Some(reason) = self.why_save(paused) else { return };
        if ours && self.ask(|b| Ok(b.has_viewer())).await.unwrap_or(false) {
            // The user is watching. Start counting anew.
            self.state().last_used = Instant::now();
            return;
        }
        self.report(format!("ending the use, because {reason}"));
        let holder = self.state().holder.as_ref().map(|h| h.session.id.clone());
        match self.end(&quiet()).await {
            Ok(lines) => {
                eprintln!("{}: {}", self.name, lines.join(" "));
                let mut state = self.state();
                if let Some(text) = holder.and_then(|id| state.farewells.get_mut(&id)) {
                    text.push_str(&format!(" That happened because {reason}."));
                }
            }
            Err(e) => self.report(format!("{e:#}")),
        }
    }

    /// The run is over, and this program has not ended it.
    async fn clean_up(self: &Arc<Self>, power: &Power) {
        let _closing = self.close();
        let mut lines = self.wind_down(power, STOP_CAPTURE, &quiet()).await;
        let text = match power {
            Power::Off { saved } => self.went_off(*saved),
            _ => format!("{} was turned off and started again by somebody else, and is theirs now.", self.name),
        };
        lines.push(text.clone());
        eprintln!("{}: {}", self.name, lines.join(" "));
        self.finish(text).await;
    }

    /// For the journal, once until something else happens.
    fn report(&self, text: String) {
        let mut state = self.state();
        if state.trouble != text {
            eprintln!("{}: {text}", self.name);
            state.trouble = text;
        }
    }

    fn look_at_connection(&self, connected: impl Fn(&str) -> bool) {
        let mut state = self.state();
        let Some(holder) = &mut state.holder else { return };
        if connected(&holder.session.id) {
            // It may have started the VM from its command line and connected later.
            holder.session.lasting = true;
            state.gone_since = None;
        } else if holder.session.lasting {
            state.gone_since.get_or_insert_with(Instant::now);
        }
    }

    /// A job counts as use until it ends, and maybe nobody has asked since. So ask the guest
    /// before the VM stays awake for it.
    async fn look_at_jobs(&self) {
        let idle = Duration::from_secs(self.global.defaults.idle_save_minutes.saturating_mul(60));
        let unfinished: Vec<(u32, Remote)> = {
            let state = self.state();
            if idle.is_zero() || state.last_used.elapsed() <= idle {
                return;
            }
            state.jobs.iter().filter(|(_, j)| !j.finished).map(|(n, j)| (*n, j.remote.clone())).collect()
        };
        for (number, remote) in unfinished {
            let asked = within(Duration::from_secs(20), self.guest.job_state(&remote, Duration::ZERO)).await;
            if asked.is_ok_and(|s| !s.running)
                && let Some(job) = self.state().jobs.get_mut(&number)
            {
                job.finished = true;
            }
        }
    }

    /// Why the use of the VM should end now.
    fn why_save(&self, paused: bool) -> Option<String> {
        let state = self.state();
        if state.save_failed.as_ref().is_some_and(|(at, _)| at.elapsed() < RETRY) {
            return None;
        }
        // The user may have watched or a call have gone on after the end of the session.
        if state.gone_since.is_some_and(|t| t.elapsed() > GRACE) && state.last_used.elapsed() > GRACE {
            return Some("its session has ended".into());
        }
        let defaults = &self.global.defaults;
        // Without a session nobody waits for the end of a job or a capture, and in a paused VM
        // none of them goes on.
        let busy = state.holder.is_some()
            && !paused
            && (!state.captures.is_empty() || state.jobs.values().any(|j| !j.finished));
        let limit =
            if busy { self.busy_limit() } else { Duration::from_secs(defaults.idle_save_minutes.saturating_mul(60)) };
        let idle = state.last_used.elapsed();
        (defaults.idle_save_minutes > 0 && idle > limit)
            .then(|| format!("nobody has used it for {} min", idle.as_secs() / 60))
    }
}

pub fn quiet() -> Progress {
    Arc::new(|_| {})
}

/// Nothing in the guest may hold up the start or the save of its VM for ever.
async fn within<T>(limit: Duration, work: impl Future<Output = Result<T>>) -> Result<T> {
    timeout(limit, work).await.with_context(|| format!("no end after {} s", limit.as_secs()))?
}

/// Whether two answers of [`Backend::run_id`] mean the same run. They look like
/// `3@1766864185`; the time is missing if nobody could see when the VM began.
fn same_run(known: &str, now: &str) -> bool {
    match (known.split_once('@'), now.split_once('@')) {
        (Some(_), Some(_)) | (None, None) => known == now,
        (Some((number, _)), None) => number == now,
        (None, Some((number, _))) => number == known,
    }
}

/// `MemAvailable`: free memory plus what the kernel can drop.
pub fn available_ram() -> Result<u64> {
    let text = std::fs::read_to_string("/proc/meminfo")?;
    let line = text.lines().find_map(|l| l.strip_prefix("MemAvailable:")).context("no MemAvailable")?;
    let kb: u64 = line.trim().trim_end_matches("kB").trim().parse()?;
    Ok(kb * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::UsbAddress;
    use crate::config::UsbPattern;
    use crate::testing::{Fake, folder, session, vm};

    const THERE: fn(&str) -> bool = |_| true;
    const GONE: fn(&str) -> bool = |_| false;

    fn ago(minutes: u64) -> Instant {
        Instant::now().checked_sub(Duration::from_secs(minutes * 60)).unwrap()
    }

    /// The session has ended, and nothing has happened since.
    fn gone(vm: &Vm, minutes: u64) {
        let mut state = vm.state();
        state.gone_since = Some(ago(minutes));
        state.last_used = ago(minutes);
    }

    /// A hook that writes a line into a file, and what has been written.
    struct Trace(PathBuf);

    impl Trace {
        fn new(name: &str) -> Self {
            std::fs::create_dir_all(folder()).unwrap();
            Self(folder().join(name))
        }

        fn hook(&self, word: &str) -> String {
            format!("echo {word} $CLAUDE_CODE_SESSION_ID >> {}", self.0.display())
        }

        fn lines(&self) -> Vec<String> {
            std::fs::read_to_string(&self.0).unwrap_or_default().lines().map(str::to_owned).collect()
        }
    }

    /// Waits until something has happened, however busy the computer is.
    async fn until(what: impl Fn() -> bool) {
        for _ in 0..2000 {
            if what() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("it did not happen");
    }

    fn asked(fake: &Fake, call: &str) -> bool {
        fake.calls().iter().any(|c| c == call)
    }

    async fn started(name: &str, fake: &Arc<Fake>, more: &str) -> Arc<Vm> {
        let vm = vm(name, fake, more);
        vm.start(&session("a", true), "work", &quiet()).await.unwrap();
        vm
    }

    /// Puts a device into the VM the way `usb_attach` does.
    fn plug_in(vm: &Vm, fake: &Fake) {
        let address = UsbAddress { bus: 9, device: 99, alias: format!("{}1", backend::USB_ALIAS) };
        fake.usb_attach(&address).unwrap();
        let (name, port) = ("pad".into(), "9-9".into());
        let device = Device { vendor: 1, product: 2, name, bus: 9, address: 99, port, hub: false };
        let pattern = UsbPattern { vendor: 1, product: None };
        let history = Vec::new();
        vm.state().usb.push(Attachment { device, address: Some(address), pattern, gone_since: None, history });
    }

    // ---------------------------------------------------------------- one session at a time

    #[tokio::test]
    async fn another_session_is_told_who_has_the_vm_and_cannot_touch_it() {
        let fake = Fake::saved();
        let vm = vm("holder", &fake, "");
        let (a, b) = (session("a", true), session("b", true));
        assert!(vm.check_holder(&a).unwrap_err().to_string().contains("does not use holder yet"));
        vm.start(&a, "driver work", &quiet()).await.unwrap();
        vm.state().holder.as_mut().unwrap().since -= 7 * 60;
        vm.check_holder(&a).unwrap();
        for error in [
            vm.check_holder(&b).unwrap_err(),
            vm.start(&b, "", &quiet()).await.unwrap_err(),
            vm.save(&b, &quiet()).await.unwrap_err(),
            vm.turn_off(&b, true, &quiet()).await.unwrap_err(),
            vm.discard_saved_state(&b, vm.starts()).await.unwrap_err(),
        ] {
            let text = error.to_string();
            assert!(text.contains("session a in") && text.contains("7 min: driver work"), "{text}");
        }
        assert_eq!(fake.calls(), ["start"]);
        assert_eq!(vm.state().holder.as_ref().unwrap().session.id, "a");
    }

    #[tokio::test]
    async fn the_user_can_take_the_vm_from_a_session() {
        let fake = Fake::saved();
        let vm = started("taken-over", &fake, "").await;
        let (a, b, user) = (session("a", true), session("b", true), session("terminal-1", false));
        let holder = vm.other_holder(&user).unwrap();
        vm.take_from(&holder, &user).unwrap();
        // The answer to a question that is out of date counts for nothing.
        assert!(vm.take_from(&holder, &b).unwrap_err().to_string().contains("changed hands"));
        assert!(vm.check_holder(&a).unwrap_err().to_string().contains("in use by terminal-1 in "));
        vm.save(&user, &quiet()).await.unwrap();
        assert!(fake.state().saved);
        let told = |s| vm.check_holder(s).unwrap_err().to_string();
        assert!(told(&a).contains("The user has taken it over in a terminal"));
        assert!(told(&user).contains("was saved") && told(&b).contains("does not use taken-over yet"));
    }

    #[tokio::test]
    async fn after_a_restore_that_fails_the_vm_is_still_ours() {
        let fake = Fake::saved();
        let vm = started("restore", &fake, "").await;
        plug_in(&vm, &fake);
        let a = session("a", true);
        // The fake machine has no checkpoints.
        let error = vm.restore(&a, "before", &quiet()).await.unwrap_err();
        assert!(format!("{error:#}").contains("did not go back to the checkpoint before"));
        assert_eq!(vm.state().ours.as_deref(), Some("1"));
        vm.check_holder(&a).unwrap();
        vm.save(&a, &quiet()).await.unwrap();
        assert!(fake.state().saved && fake.state().usb.is_empty());
    }

    #[tokio::test]
    async fn the_command_line_and_the_server_of_a_session_are_one_holder() {
        let fake = Fake::saved();
        let vm = vm("two-parts", &fake, "");
        vm.start(&session("a", false), "", &quiet()).await.unwrap();
        // The server of the same session is seen, and from then on its end counts.
        vm.tick(THERE).await;
        vm.check_holder(&session("a", true)).unwrap();
        vm.tick(GONE).await;
        assert!(vm.state().gone_since.is_some());
        // Another command of it does not make it a mere terminal again.
        vm.start(&session("a", false), "", &quiet()).await.unwrap();
        assert!(vm.state().holder.as_ref().unwrap().session.lasting);
    }

    #[tokio::test]
    async fn a_terminal_has_no_connection_that_could_end() {
        let fake = Fake::saved();
        let vm = vm("terminal", &fake, "");
        vm.start(&session("t", false), "", &quiet()).await.unwrap();
        vm.state().gone_since = None;
        vm.tick(GONE).await;
        assert!(vm.state().gone_since.is_none() && fake.state().on);
        vm.state().last_used = ago(16);
        vm.tick(GONE).await;
        assert!(fake.state().saved);
    }

    #[tokio::test]
    async fn a_session_that_ends_has_60_seconds_to_come_back() {
        let fake = Fake::saved();
        let vm = started("grace", &fake, "").await;
        vm.tick(GONE).await;
        assert!(fake.state().on && vm.state().gone_since.is_some());
        let text = vm.start(&session("b", true), "", &quiet()).await.unwrap_err();
        assert!(text.to_string().contains("has ended 0 s ago"), "{text}");
        // It comes back within the time.
        vm.state().gone_since = Instant::now().checked_sub(Duration::from_secs(50));
        vm.tick(GONE).await;
        vm.tick(THERE).await;
        assert!(fake.state().on && vm.state().gone_since.is_none());
        // It does not come back, but the user is watching, and has a minute after that too.
        plug_in(&vm, &fake);
        gone(&vm, 2);
        fake.state().viewer = true;
        vm.tick(GONE).await;
        fake.state().viewer = false;
        vm.tick(GONE).await;
        assert!(fake.state().on);
        vm.state().last_used = Instant::now().checked_sub(Duration::from_secs(61)).unwrap();
        vm.tick(GONE).await;
        assert!(fake.state().saved && !vm.in_use());
        assert_eq!(fake.calls(), ["start", "usb_attach", "usb_detach", "save"]);
        assert!(!vm.saved_path().exists());
        // The session learns it when it returns after all, and others get the VM.
        let text = vm.check_holder(&session("a", true)).unwrap_err().to_string();
        assert!(text.contains("was saved") && text.contains("its session has ended"), "{text}");
        vm.start(&session("b", true), "", &quiet()).await.unwrap();
    }

    #[tokio::test]
    async fn of_two_starts_at_the_same_time_one_wins_and_the_other_learns_it_at_once() {
        let fake = Fake::saved();
        fake.delay("start", Duration::from_millis(500));
        let vm = vm("race", &fake, "");
        let (sa, sb, progress) = (session("a", true), session("b", true), quiet());
        let (a, b) = tokio::join!(vm.start(&sa, "", &progress), async {
            until(|| asked(&fake, "start")).await;
            let result = vm.start(&sb, "", &progress).await;
            (result, fake.state().on)
        });
        a.unwrap();
        assert!(b.0.unwrap_err().to_string().contains("in use by session a"));
        assert!(!b.1, "told only after the start");
        assert_eq!(fake.calls(), ["start"]);
    }

    #[tokio::test]
    async fn the_same_session_can_start_twice_at_the_same_time() {
        let fake = Fake::saved();
        fake.delay("start", Duration::from_millis(100));
        let vm = vm("twice", &fake, "");
        let (s, progress) = (session("a", true), quiet());
        let (one, two) = tokio::join!(vm.start(&s, "", &progress), vm.start(&s, "", &progress));
        assert!(one.unwrap().join(" ").contains("continues"));
        assert!(two.unwrap().join(" ").contains("already running"));
        assert_eq!(fake.calls(), ["start"]);
    }

    #[tokio::test]
    async fn who_waits_for_a_save_gets_the_vm_and_keeps_it() {
        let fake = Fake::saved();
        let vm = started("next", &fake, "").await;
        fake.delay("save", Duration::from_millis(400));
        let (sa, sb, progress) = (session("a", true), session("b", true), quiet());
        let waiting = std::sync::atomic::AtomicBool::new(false);
        let (first, inside, next, second) = tokio::join!(
            vm.save(&sa, &progress),
            async {
                until(|| asked(&fake, "save")).await;
                (vm.check_holder(&sa), vm.hardware().await.map(drop))
            },
            async {
                until(|| asked(&fake, "save")).await;
                waiting.store(true, std::sync::atomic::Ordering::Release);
                vm.start(&sb, "", &progress).await
            },
            // The first session asks again while the next one is already waiting.
            async {
                until(|| waiting.load(std::sync::atomic::Ordering::Acquire)).await;
                vm.save(&sa, &progress).await
            }
        );
        first.unwrap();
        assert!(inside.0.unwrap_err().to_string().contains("being saved"));
        assert!(inside.1.is_err(), "a device could still get in");
        assert!(next.unwrap().join(" ").contains("continues"));
        assert!(second.unwrap_err().to_string().contains("in use by session b"));
        assert_eq!(fake.calls(), ["start", "save", "start"]);
    }

    // ---------------------------------------------------------------- save when idle

    #[tokio::test]
    async fn an_unused_vm_is_saved_but_not_while_a_job_a_call_or_a_viewer_needs_it() {
        let fake = Fake::saved();
        let vm = started("idle", &fake, "").await;
        vm.tick(THERE).await;
        assert!(fake.state().on);

        // A job of the guest nobody can ask about counts as running, up to the limit.
        let job = Job { remote: Remote::Helper(1), command: String::new(), started: ago(16), seen: 0, finished: false };
        vm.state().jobs.insert(1, job);
        vm.state().last_used = ago(16);
        vm.tick(THERE).await;
        assert!(fake.state().on, "a job runs");
        vm.state().jobs.get_mut(&1).unwrap().finished = true;

        let using = vm.using(&session("a", true));
        vm.state().last_used = ago(16);
        vm.tick(THERE).await;
        assert!(fake.state().on, "a call runs");
        drop(using);
        assert!(vm.state().last_used.elapsed() < Duration::from_secs(5), "its end counts as use");

        fake.state().viewer = true;
        vm.state().last_used = ago(16);
        vm.tick(THERE).await;
        assert!(fake.state().on, "somebody watches");
        assert!(vm.state().last_used.elapsed() < Duration::from_secs(5));

        fake.state().viewer = false;
        vm.state().last_used = ago(16);
        vm.tick(THERE).await;
        assert!(fake.state().saved);
        let text = vm.check_holder(&session("a", true)).unwrap_err().to_string();
        assert!(text.contains("nobody has used it for 16 min"), "{text}");
    }

    #[tokio::test]
    async fn jobs_and_calls_keep_the_vm_awake_only_up_to_the_limit() {
        for (name, by_call) in [("limit-job", false), ("limit-call", true)] {
            let fake = Fake::saved();
            // A limit below the idle time must not make the time shorter.
            let vm = started(name, &fake, "[defaults]\nbusy_limit_minutes = 5").await;
            let _using = by_call.then(|| vm.using(&session("a", true)));
            let job =
                Job { remote: Remote::Helper(1), command: String::new(), started: ago(9), seen: 0, finished: by_call };
            vm.state().jobs.insert(1, job);
            vm.state().last_used = ago(14);
            vm.tick(THERE).await;
            assert!(fake.state().on, "{name}: saved too early");
            vm.state().last_used = ago(16);
            vm.tick(THERE).await;
            assert!(fake.state().saved, "{name}: not saved");
        }
    }

    #[tokio::test]
    async fn a_job_that_has_ended_unseen_does_not_keep_the_vm_awake() {
        let fake = Fake::saved();
        let vm = started("ended-job", &fake, "").await;
        let ended = crate::guest::LocalJob { code: Some(0), ..Default::default() };
        let (_tx, state) = tokio::sync::watch::channel(ended);
        let stop = Arc::new(tokio::spawn(async {}).abort_handle());
        let remote = Remote::Local { state, stop };
        let job = Job { remote, command: String::new(), started: ago(16), seen: 0, finished: false };
        vm.state().jobs.insert(1, job);
        vm.state().last_used = ago(16);
        vm.tick(THERE).await;
        assert!(fake.state().saved);
    }

    #[tokio::test]
    async fn zero_minutes_turn_the_idle_save_off() {
        let fake = Fake::saved();
        let vm = started("never", &fake, "[defaults]\nidle_save_minutes = 0").await;
        vm.state().last_used = ago(10_000);
        vm.tick(THERE).await;
        assert!(fake.state().on);
    }

    #[tokio::test]
    async fn a_vm_that_somebody_else_has_started_is_never_saved_or_stopped() {
        let fake = Fake::running();
        let vm = started("foreign", &fake, "").await;
        assert!(vm.state().ours.is_none());
        plug_in(&vm, &fake);
        vm.state().last_used = ago(16);
        vm.tick(THERE).await;
        assert!(vm.state().holder.is_none(), "it is free again");
        let lines = vm.start(&session("b", true), "", &quiet()).await.unwrap().join(" ");
        assert!(lines.contains("somebody else started it"), "{lines}");
        gone(&vm, 2);
        vm.tick(GONE).await;
        vm.start(&session("c", true), "", &quiet()).await.unwrap();
        let lines = vm.save(&session("c", true), &quiet()).await.unwrap().join(" ");
        assert!(lines.contains("keeps running, because somebody else started it"), "{lines}");
        assert_eq!(fake.calls(), ["usb_attach", "usb_detach"]);
    }

    // ---------------------------------------------------------------- a save that fails

    #[tokio::test]
    async fn a_save_that_fails_loses_nothing_and_is_tried_again() {
        let fake = Fake::saved();
        let vm = started("disk-full", &fake, "").await;
        plug_in(&vm, &fake);
        fake.fail("save", "No space left on device");
        let error = crate::reply::Reply::failure(&vm.save(&session("a", true), &quiet()).await.unwrap_err()).plain();
        for part in ["still runs: No space left on device", "0001:0002 pad", "Next: repair the cause"] {
            assert!(error.contains(part), "{error}");
        }
        assert!(fake.state().on && fake.state().usb.is_empty(), "the device is back");
        assert!(vm.saved_path().exists() && vm.state().ours.is_some());
        vm.check_holder(&session("a", true)).unwrap();

        // Not every few seconds: each attempt writes gigabytes.
        gone(&vm, 2);
        vm.tick(GONE).await;
        assert_eq!(fake.calls().iter().filter(|c| *c == "save").count(), 1);
        vm.state().save_failed.as_mut().unwrap().0 = ago(6);
        fake.repair("save");
        vm.tick(GONE).await;
        assert!(fake.state().saved && !vm.in_use());
    }

    #[tokio::test]
    async fn a_state_that_a_failed_save_has_left_is_never_used() {
        let fake = Fake::saved();
        let vm = started("left-over", &fake, "").await;
        fake.delay("save", Duration::from_millis(200));
        fake.fail("save", "the connection is broken");
        let (s, progress) = (session("a", true), quiet());
        let (result, ()) = tokio::join!(vm.save(&s, &progress), async {
            until(|| asked(&fake, "save")).await;
            // The file is complete, but the VM goes on.
            fake.state().saved = true;
        });
        assert!(result.unwrap_err().to_string().contains("still runs"));
        assert!(fake.state().on && !fake.state().saved);
    }

    #[tokio::test]
    async fn a_vm_that_stays_frozen_after_a_failed_save_is_woken() {
        let fake = Fake::saved();
        let vm = started("frozen", &fake, "").await;
        fake.fail("save", "disk error");
        fake.delay("save", Duration::from_millis(200));
        let (s, progress) = (session("a", true), quiet());
        let (result, ()) = tokio::join!(vm.save(&s, &progress), async {
            until(|| asked(&fake, "save")).await;
            fake.state().paused = true;
        });
        assert!(result.is_err() && !fake.state().paused);
    }

    #[tokio::test]
    async fn the_vm_and_not_the_answer_decides_whether_a_save_has_worked() {
        // The connection broke, but the save went on to its end.
        let fake = Fake::saved();
        let vm = started("broke-off", &fake, "").await;
        fake.fail("save", "Cannot recv data: Connection reset by peer");
        fake.delay("save", Duration::from_millis(200));
        let (s, progress) = (session("a", true), quiet());
        let (result, ()) = tokio::join!(vm.save(&s, &progress), async {
            until(|| asked(&fake, "save")).await;
            fake.vanish();
            fake.state().saved = true;
        });
        assert!(result.unwrap().join(" ").contains("was saved"));
        assert!(!vm.in_use());

        // QEMU crashed while it was saved.
        let fake = Fake::saved();
        let vm = started("crashed-saving", &fake, "").await;
        fake.fail("save", "the monitor closed");
        fake.delay("save", Duration::from_millis(200));
        let (result, ()) = tokio::join!(vm.save(&s, &progress), async {
            until(|| asked(&fake, "save")).await;
            fake.vanish();
        });
        let text = format!("{:#}", result.unwrap_err());
        assert!(text.contains("off without a saved state") && !text.contains("still runs"), "{text}");
        assert!(!vm.in_use());
    }

    #[tokio::test]
    async fn a_vm_is_not_saved_with_a_device_in_it() {
        let fake = Fake::saved();
        let vm = started("stuck", &fake, "").await;
        plug_in(&vm, &fake);
        fake.fail("usb_detach", "device is busy");
        let error = vm.save(&session("a", true), &quiet()).await.unwrap_err().to_string();
        assert!(error.contains("USB device 9-99 cannot be taken out"), "{error}");
        assert!(fake.state().on && !fake.calls().contains(&"save".to_owned()));
        assert_eq!(vm.usb_detach(None).await.unwrap(), ["0001:0002 pad: could not be detached: device is busy"]);
        assert_eq!(vm.state().usb.len(), 1);
        // The next attempt finds it, even if this process does not know that it is there.
        fake.repair("usb_detach");
        vm.state().usb.clear();
        fake.fail("save", "no space left");
        let error = vm.save(&session("a", true), &quiet()).await.unwrap_err().to_string();
        assert!(error.contains("9-99 was still in the VM") && fake.state().usb.is_empty(), "{error}");
        fake.repair("save");
        vm.save(&session("a", true), &quiet()).await.unwrap();
        assert!(fake.state().saved);
    }

    // ---------------------------------------------------------------- start

    #[tokio::test]
    async fn a_vm_that_was_saved_while_it_was_paused_goes_on() {
        let fake = Fake::saved();
        fake.state().paused = true;
        started("saved-paused", &fake, "").await;
        assert!(fake.state().on && !fake.state().paused, "{:?}", fake.calls());
    }

    #[tokio::test]
    async fn a_saved_state_that_cannot_be_resumed_is_kept() {
        let fake = Fake::saved();
        let trace = Trace::new("no-resume");
        let hooks = format!(
            "[hooks]\nbefore_start = '{}'\nafter_start = '{}'\nafter_save = '{}'",
            trace.hook("claim"),
            trace.hook("shrink"),
            trace.hook("done")
        );
        let vm = vm("no-resume", &fake, &hooks);
        fake.fail("start", "guest CPU doesn't match specification");
        let error = vm.start(&session("a", true), "", &quiet()).await.unwrap_err();
        let text = crate::reply::Reply::failure(&error).plain();
        assert!(text.contains("CPU doesn't match") && text.contains("the saved state was kept"), "{text}");
        assert!(fake.state().saved && fake.calls() == ["start"]);
        assert!(!vm.in_use() && !vm.saved_path().exists());
        assert_eq!(trace.lines(), ["claim a", "done a"]);
    }

    #[tokio::test]
    async fn a_vm_that_runs_is_ours_even_if_its_number_or_the_answer_got_lost() {
        let fake = Fake::saved();
        let vm = vm("no-number", &fake, "");
        fake.fail("run_id", "libvirt hiccup");
        vm.start(&session("a", true), "", &quiet()).await.unwrap();
        assert_eq!(vm.state().ours.as_deref(), Some(""));
        fake.repair("run_id");
        vm.tick(THERE).await;
        assert_eq!(vm.state().ours.as_deref(), Some("1"));

        // libvirtd was restarted during the start: no answer, but the VM runs.
        let fake = Fake::saved();
        let vm = crate::testing::vm("no-answer", &fake, "");
        fake.fail("start", "Cannot recv data: Connection reset by peer");
        fake.delay("start", Duration::from_millis(200));
        let (s, progress) = (session("a", true), quiet());
        let (result, ()) = tokio::join!(vm.start(&s, "", &progress), async {
            until(|| asked(&fake, "start")).await;
            fake.start_by_somebody();
        });
        assert!(result.unwrap().join(" ").contains("although the start reported an error"));
        assert_eq!(vm.state().ours.as_deref(), Some("1"));
    }

    #[tokio::test]
    async fn a_start_that_the_user_was_faster_with_stays_theirs() {
        let fake = Fake::saved();
        let vm = vm("faster", &fake, "");
        fake.delay("start", Duration::from_millis(200));
        let (s, progress) = (session("a", true), quiet());
        let (result, ()) = tokio::join!(vm.start(&s, "", &progress), async {
            until(|| asked(&fake, "start")).await;
            fake.start_by_somebody();
        });
        assert!(result.unwrap_err().to_string().contains("somebody else has started"));
        assert!(!vm.in_use() && fake.state().on);
    }

    #[tokio::test]
    async fn too_little_ram_is_refused_with_numbers() {
        let fake = Fake::saved();
        fake.state().memory = Some(1 << 50);
        let vm = vm("ram", &fake, "");
        let text = vm.start(&session("a", true), "", &quiet()).await.unwrap_err().to_string();
        assert!(text.contains("needs 1024.0 TB, 3.0 GB have to stay free, and only"), "{text}");
        assert!(fake.calls().is_empty() && !vm.in_use());
        assert!(available_ram().unwrap() > 1 << 20);
    }

    #[tokio::test]
    async fn without_a_saved_state_the_config_decides() {
        let fake = Fake::saved();
        fake.state().saved = false;
        let vm = vm("refuse", &fake, "[vm.refuse.lifecycle]\nno_saved_state = 'refuse'");
        let text = vm.start(&session("a", true), "", &quiet()).await.unwrap_err().to_string();
        assert!(text.contains("no saved state, and the config refuses"), "{text}");
        assert!(fake.calls().is_empty() && !vm.in_use());
        let vm = crate::testing::vm("boot", &fake, "");
        let text = vm.start(&session("a", true), "", &quiet()).await.unwrap().join(" ");
        assert!(text.contains("had no saved state, so it was booted"), "{text}");
    }

    #[tokio::test]
    async fn hooks_follow_the_life_of_the_vm() {
        let fake = Fake::saved();
        let trace = Trace::new("hooks");
        let hooks = format!(
            "[hooks]\nbefore_start = '{}'\nafter_start = '{}'\nrenew = '{}'\nafter_save = '{}; exit 1'",
            trace.hook("claim"),
            trace.hook("shrink"),
            trace.hook("renew"),
            trace.hook("done")
        );
        let vm = started("hooks", &fake, &hooks).await;
        vm.tick(THERE).await;
        assert_eq!(trace.lines(), ["claim a", "shrink a"]);
        vm.state().renew_at = Instant::now();
        vm.tick(THERE).await;
        vm.tick(THERE).await;
        assert_eq!(trace.lines()[2..], ["renew a"]);
        // The next session takes the VM over while it runs. Both are told about the end,
        // and that this fails changes nothing.
        vm.release();
        vm.start(&session("b", true), "", &quiet()).await.unwrap();
        vm.save(&session("b", true), &quiet()).await.unwrap();
        assert_eq!(trace.lines()[3..], ["renew b", "done a", "done b"]);
        assert!(fake.state().saved && !vm.in_use());
    }

    #[tokio::test]
    async fn hooks_that_fail() {
        let fake = Fake::saved();
        let trace = Trace::new("hooks-fail");
        let hooks =
            format!("[hooks]\nbefore_start = \"echo 'HW BUSY: ask x'; exit 1\"\nafter_save = '{}'", trace.hook("done"));
        let vm = vm("refused", &fake, &hooks);
        let error = vm.start(&session("a", true), "", &quiet()).await.unwrap_err();
        assert_eq!(error.to_string(), "refused was not started: HW BUSY: ask x");
        assert!(fake.calls().is_empty() && !vm.in_use() && trace.lines().is_empty());

        let vm = crate::testing::vm(
            "complains",
            &fake,
            "[hooks]\nafter_start = 'echo only 1G; exit 3'\nrenew = 'echo gone; exit 1'",
        );
        let text = vm.start(&session("a", true), "", &quiet()).await.unwrap().join(" ");
        assert!(text.contains("continues") && text.contains("The after_start hook failed: only 1G"), "{text}");
        vm.state().renew_at = Instant::now();
        vm.tick(THERE).await;
        assert_eq!(vm.state().events, ["The renew hook failed: gone"]);
        assert!(fake.state().on);
    }

    // ---------------------------------------------------------------- runs that end by themselves

    #[tokio::test]
    async fn a_vm_that_vanished_is_noticed() {
        let fake = Fake::saved();
        let trace = Trace::new("vanished");
        let vm = started("vanished", &fake, &format!("[hooks]\nafter_save = '{}'", trace.hook("done"))).await;
        plug_in(&vm, &fake);
        fake.vanish();
        vm.tick(THERE).await;
        assert!(!vm.in_use() && vm.state().usb.is_empty() && !vm.saved_path().exists());
        assert_eq!(trace.lines(), ["done a"]);
        let text = vm.check_holder(&session("a", true)).unwrap_err().to_string();
        assert!(text.contains("shut down from the inside or by somebody else, or it crashed"), "{text}");
        // Asked before the next tick, it is the same.
        let text = vm.start(&session("a", true), "", &quiet()).await.unwrap().join(" ");
        assert!(text.contains("so it was booted"), "{text}");
        fake.vanish();
        let text = vm.save(&session("a", true), &quiet()).await.unwrap().join(" ");
        assert!(text.contains("without a saved state") && !text.contains("was saved"), "{text}");
        vm.start(&session("a", true), "", &quiet()).await.unwrap();
        fake.vanish();
        let text = vm.start(&session("a", true), "", &quiet()).await.unwrap().join(" ");
        assert!(text.contains("had ended without this program") && text.contains("booted"), "{text}");
        assert_eq!(vm.state().ours.as_deref(), Some("4"));
        assert!(!fake.calls().contains(&"save".to_owned()));
    }

    #[tokio::test]
    async fn a_vm_that_goes_off_while_it_starts_is_an_error() {
        let fake = Fake::saved();
        let vm = vm("short-life", &fake, "");
        fake.fail("screenshot", "not yet");
        let (s, progress) = (session("a", true), quiet());
        let (result, ()) = tokio::join!(vm.start(&s, "", &progress), async {
            until(|| fake.state().on).await;
            fake.vanish();
        });
        let text = result.unwrap_err().to_string();
        assert!(text.contains("went off again") && text.contains("without a saved state"), "{text}");
        assert!(!vm.in_use());
    }

    #[tokio::test]
    async fn a_later_run_of_the_user_is_not_ours() {
        // With a living daemon.
        let fake = Fake::saved();
        let vm = started("later-run", &fake, "").await;
        fake.vanish();
        fake.start_by_somebody();
        gone(&vm, 2);
        vm.tick(GONE).await;
        assert!(fake.state().on && !vm.in_use());
        assert_eq!(fake.calls(), ["start"]);
        // Asked for by the session.
        let fake = Fake::saved();
        let vm = started("later-run-2", &fake, "").await;
        fake.vanish();
        fake.start_by_somebody();
        let text = vm.save(&session("a", true), &quiet()).await.unwrap().join(" ");
        assert!(text.contains("keeps running") && fake.state().on, "{text}");
    }

    #[test]
    fn numbers_of_runs() {
        assert!(same_run("3@100", "3@100") && same_run("3", "3") && same_run("3", "3@100") && same_run("3@100", "3"));
        assert!(!same_run("1@100", "1@200") && !same_run("1", "2") && !same_run("1", "11@100"));
    }

    // ---------------------------------------------------------------- a daemon that dies

    #[tokio::test]
    async fn the_next_daemon_takes_over() {
        let fake = Fake::saved();
        let trace = Trace::new("take-over");
        let hooks = format!("[hooks]\nafter_save = '{}'", trace.hook("done"));
        let vm = started("take-over", &fake, &hooks).await;
        plug_in(&vm, &fake);
        vm.remember();
        let mode = std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(vm.saved_path()).unwrap().permissions());
        assert_eq!(mode & 0o777, 0o600);

        let next = crate::testing::vm("take-over", &fake, &hooks);
        assert_eq!(next.state().ours.as_deref(), Some("1"));
        assert_eq!(next.state().usb.len(), 1);
        assert!(next.watched.lock().unwrap().contains(&(9, 99)));
        next.check_holder(&session("a", true)).unwrap();
        next.tick(GONE).await;
        assert!(fake.state().on, "the session has its 60 seconds");
        gone(&next, 2);
        next.tick(GONE).await;
        assert!(fake.state().saved && fake.state().usb.is_empty());
        assert_eq!(trace.lines(), ["done a"]);
    }

    #[tokio::test]
    async fn the_next_daemon_leaves_a_later_run_alone_but_ends_the_hooks() {
        let fake = Fake::saved();
        let trace = Trace::new("not-mine");
        let hooks = format!("[hooks]\nafter_save = '{}'", trace.hook("done"));
        started("not-mine", &fake, &hooks).await;
        fake.vanish();
        fake.start_by_somebody();
        let next = crate::testing::vm("not-mine", &fake, &hooks);
        next.tick(GONE).await;
        assert!(fake.state().on && !next.in_use() && !next.saved_path().exists());
        assert_eq!(trace.lines(), ["done a"]);

        // It died while the VM was off again.
        started("not-mine-2", &fake, "").await;
        fake.vanish();
        let next = crate::testing::vm("not-mine-2", &fake, "");
        next.tick(GONE).await;
        assert!(!next.in_use() && !next.saved_path().exists());
    }

    #[tokio::test]
    async fn a_daemon_that_dies_during_a_start_has_said_so_before() {
        let fake = Fake::saved();
        let vm = vm("dies-starting", &fake, "");
        fake.delay("start", Duration::from_millis(200));
        let (s, progress) = (session("a", true), quiet());
        let next = tokio::select! {
            _ = vm.start(&s, "", &progress) => unreachable!(),
            () = until(|| asked(&fake, "start")) => crate::testing::vm("dies-starting", &fake, ""),
        };
        // The hypervisor goes on with the start.
        until(|| fake.state().on).await;
        next.tick(GONE).await;
        assert_eq!(next.state().ours.as_deref(), Some("1"));
        gone(&next, 2);
        next.tick(GONE).await;
        assert!(fake.state().saved);
    }

    #[tokio::test]
    async fn a_state_file_from_the_first_version_still_counts() {
        let fake = Fake::saved();
        let vm = started("old-file", &fake, "").await;
        let session = serde_json::to_value(session("a", true)).unwrap();
        let old = serde_json::json!({
            "run_id": "1", "holder": { "session": session, "purpose": "", "since": 0 }, "log": null, "usb": [],
        });
        std::fs::write(vm.saved_path(), old.to_string()).unwrap();
        let next = crate::testing::vm("old-file", &fake, "");
        next.tick(THERE).await;
        assert_eq!(next.state().ours.as_deref(), Some("1"));
        assert_eq!(next.state().hooked.len(), 1);
    }

    // ---------------------------------------------------------------- other endings

    #[tokio::test]
    async fn a_vm_that_is_shut_down_after_use() {
        let fake = Fake::saved();
        fake.state().saved = false;
        let vm = started("shutdown", &fake, "[vm.shutdown.lifecycle]\nstart = 'boot'\nstop = 'shutdown'").await;
        fake.state().paused = true;
        let text = vm.save(&session("a", true), &quiet()).await.unwrap().join(" ");
        assert!(text.contains("was shut down"), "{text}");
        assert_eq!(fake.calls(), ["start", "resume", "shutdown"]);
    }

    #[tokio::test]
    async fn a_vm_that_keeps_running_after_use() {
        let fake = Fake::saved();
        let vm = started("leave", &fake, "[vm.leave.lifecycle]\nstop = 'leave-running'").await;
        gone(&vm, 2);
        vm.tick(GONE).await;
        vm.tick(GONE).await;
        assert!(fake.state().on && !vm.in_use());
        // It still is known as ours, for the next session and the next daemon.
        let next = crate::testing::vm("leave", &fake, "[vm.leave.lifecycle]\nstop = 'leave-running'");
        let text = next.start(&session("b", true), "", &quiet()).await.unwrap().join(" ");
        assert!(text.contains("leave is already running"), "{text}");
        assert_eq!(fake.calls(), ["start"]);
    }

    #[tokio::test]
    async fn power_and_discard() {
        let fake = Fake::saved();
        let vm = vm("power", &fake, "");
        let (a, before) = (session("a", true), vm.starts());
        vm.discard_saved_state(&a, before).await.unwrap();
        assert!(vm.discard_saved_state(&a, before).await.is_err(), "there is none any more");
        vm.start(&a, "", &quiet()).await.unwrap();
        vm.save(&a, &quiet()).await.unwrap();
        // The answer to a question from before the last run must not hit the new state.
        let error = vm.discard_saved_state(&a, before).await.unwrap_err().to_string();
        assert!(error.contains("used since the question") && fake.state().saved, "{error}");

        vm.start(&a, "", &quiet()).await.unwrap();
        plug_in(&vm, &fake);
        let text = vm.turn_off(&a, true, &quiet()).await.unwrap().join(" ");
        assert!(text.contains("is off, without a saved state") && !vm.in_use(), "{text}");
        assert_eq!(fake.calls()[4..], ["usb_attach", "usb_detach", "power_off"]);
    }
}

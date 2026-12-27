//! One virtual machine: who uses it, and starting and saving it.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use image::RgbImage;
use qemu_mcp_proto::{Info, Op};
use serde::{Deserialize, Serialize};

use crate::backend::{self, Backend, Power, on};
use crate::capture::Capture;
use crate::config::{Channel, Config, NoSavedState, StopMode, VmConfig, expand};
use crate::daemon::hooks;
use crate::guest::helper::Event;
use crate::guest::{Guest, Remote, hex, tail};
use crate::ipc::Session;
use crate::reply::{hinted, human_size};
use crate::runlog::RunLog;
use crate::screen::{View, is_blank};
use crate::tools::{Forward, Pipe};
use crate::usb::{Attachment, Watched};

/// Reports what is going on during a long call.
pub type Progress = Arc<dyn Fn(String) + Send + Sync>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Holder {
    pub session: Session,
    pub purpose: String,
    /// Unix time
    pub since: i64,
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
    /// Set while the VM runs because this program started it.
    pub ours: Option<String>,
    pub last_used: Instant,
    pub last_renew: Instant,
    /// When the holder's MCP server disconnected.
    pub gone_since: Option<Instant>,
    pub save_failed: Option<Instant>,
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
}

/// What a restarted daemon has to know.
#[derive(Serialize, Deserialize)]
struct Saved {
    run_id: String,
    holder: Option<Holder>,
    log: Option<PathBuf>,
    usb: Vec<(crate::usb::Device, crate::backend::UsbAddress, crate::config::UsbPattern)>,
}

impl Vm {
    pub fn new(name: String, config: VmConfig, global: Arc<Config>) -> Result<Arc<Self>> {
        let backend = backend::open(&name, &config)?;
        let now = Instant::now();
        let vm = Arc::new(Self {
            guest: Guest::new(backend.clone(), config.clone()),
            state: Mutex::new(VmState {
                holder: None,
                ours: None,
                last_used: now,
                last_renew: now,
                gone_since: None,
                save_failed: None,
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
        });
        vm.adopt();
        Ok(vm)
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
        state.holder.is_some() || state.ours.is_some() || self.is_starting_or_saving()
    }

    fn saved_path(&self) -> PathBuf {
        crate::runtime_dir().join(format!("{}.json", self.name))
    }

    /// Writes down what a new daemon needs if this one dies.
    pub fn remember(&self) {
        let state = self.state();
        let path = self.saved_path();
        let Some(run_id) = &state.ours else {
            let _ = std::fs::remove_file(path);
            return;
        };
        let saved = Saved {
            run_id: run_id.clone(),
            holder: state.holder.clone(),
            log: state.log.as_ref().map(|l| l.dir.clone()),
            usb: state.usb.iter().filter_map(|a| Some((a.device.clone(), a.address.clone()?, a.pattern))).collect(),
        };
        if let Ok(text) = serde_json::to_vec(&saved) {
            let _ = std::fs::write(path, text);
        }
    }

    /// Takes over a VM that an earlier daemon had started.
    fn adopt(&self) {
        let Ok(text) = std::fs::read(self.saved_path()) else { return };
        let Ok(saved) = serde_json::from_slice::<Saved>(&text) else { return };
        let same_run = self.backend.run_id().ok().flatten().as_deref() == Some(saved.run_id.as_str());
        if !same_run {
            let _ = std::fs::remove_file(self.saved_path());
            return;
        }
        let mut state = self.state();
        state.ours = Some(saved.run_id);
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
    }

    // ---------------------------------------------------------------- holder

    /// Fails unless `session` may use the VM now.
    pub fn check_holder(&self, session: &Session) -> Result<()> {
        let mut state = self.state();
        match &state.holder {
            Some(holder) if holder.session.id == session.id => {
                state.last_used = Instant::now();
                Ok(())
            }
            Some(holder) => Err(self.taken(holder)),
            None => Err(hinted(format!("this session does not use {} yet", self.name), "call vm_start first")),
        }
    }

    fn taken(&self, holder: &Holder) -> anyhow::Error {
        let minutes = (chrono::Utc::now().timestamp() - holder.since) / 60;
        hinted(
            format!(
                "{} is in use by {} for {minutes} min: {}",
                self.name,
                holder.session.describe(),
                if holder.purpose.is_empty() { "no purpose given" } else { &holder.purpose }
            ),
            "ask that session to finish and call vm_save (SendMessage reaches it), or do other work first",
        )
    }

    fn claim(&self, session: &Session, purpose: &str) -> Result<()> {
        let mut state = self.state();
        if let Some(holder) = state.holder.as_ref().filter(|h| h.session.id != session.id) {
            return Err(self.taken(holder));
        }
        let since = state.holder.as_ref().map_or_else(|| chrono::Utc::now().timestamp(), |h| h.since);
        let purpose = match (&state.holder, purpose.is_empty()) {
            (Some(holder), true) => holder.purpose.clone(),
            _ => purpose.to_owned(),
        };
        state.holder = Some(Holder { session: session.clone(), purpose, since });
        state.last_used = Instant::now();
        state.gone_since = None;
        Ok(())
    }

    /// Gives the VM free without saving it.
    pub fn release(&self) {
        let mut state = self.state();
        state.holder = None;
        state.gone_since = None;
        state.views.clear();
    }

    // ---------------------------------------------------------------- start

    /// Starts the VM and waits until it can be used. Returns lines about what happened.
    pub async fn start(self: &Arc<Self>, session: &Session, purpose: &str, progress: &Progress) -> Result<Vec<String>> {
        if self.is_starting_or_saving() {
            progress(format!("{} is being started or saved, waiting", self.name));
        }
        let _guard = self.lifecycle.lock().await;
        self.claim(session, purpose)?;
        let result = self.start_locked(session, progress).await;
        if result.is_err() && self.state().ours.is_none() {
            self.release();
        }
        self.remember();
        result
    }

    async fn start_locked(self: &Arc<Self>, session: &Session, progress: &Progress) -> Result<Vec<String>> {
        let mut lines = Vec::new();
        let mut resumed = true;
        match on(&self.backend, |b| b.power()).await? {
            Power::Running | Power::Paused if self.state().ours.is_some() => {
                on(&self.backend, |b| b.pause(false)).await.ok();
                lines.push(format!("{} is already running.", self.name));
            }
            power @ (Power::Running | Power::Paused) => {
                if power == Power::Paused {
                    on(&self.backend, |b| b.pause(false)).await?;
                }
                lines.push(format!(
                    "{} was already running, so somebody else started it. It will not be saved or stopped by this program.",
                    self.name
                ));
            }
            Power::Off { saved } => {
                resumed = self.power_on(session, saved, progress).await?;
                lines.push(match (saved, resumed) {
                    (_, true) => format!("{} continues from its saved state.", self.name),
                    (false, false) => format!(
                        "{} had no saved state, so it was booted. Programs that were open before are closed.",
                        self.name
                    ),
                    (true, false) => format!(
                        "The saved state of {} was not written to its end, so libvirt removed it and booted the VM. \
                         Programs that were open before are closed.",
                        self.name
                    ),
                });
            }
            Power::Other(state) => bail!("{} is in the state \"{state}\". Try again in a moment", self.name),
        }
        if self.state().log.is_none() {
            let log = RunLog::create(&self.name)?;
            self.state().log = Some(Arc::new(log));
        }
        lines.extend(self.wait_until_usable(resumed, progress).await);
        self.state().last_used = Instant::now();
        Ok(lines)
    }

    /// Returns whether the VM goes on from its saved state.
    async fn power_on(self: &Arc<Self>, session: &Session, saved: bool, progress: &Progress) -> Result<bool> {
        if !saved
            && self.config.lifecycle.start == crate::config::StartMode::Resume
            && self.config.lifecycle.no_saved_state == NoSavedState::Refuse
        {
            return Err(hinted(
                format!("{} has no saved state, and the config refuses to boot it", self.name),
                "ask the user to start the VM once, or to set lifecycle.no_saved_state = \"boot\"",
            ));
        }
        self.check_ram().await?;
        let hooks = &self.global.hooks;
        if let Some(hook) = &hooks.before_start {
            hooks::run(hook, session).await.map_err(|e| {
                hinted(
                    format!("{} was not started: {e:#}", self.name),
                    "do what this message says, then call vm_start again",
                )
            })?;
        }
        progress(format!("{} {}", if saved { "Resuming" } else { "Booting" }, self.name));
        let resumed = match on(&self.backend, |b| b.start()).await {
            Ok(resumed) => resumed,
            Err(e) => {
                self.after_save(session).await;
                let still = matches!(on(&self.backend, |b| b.power()).await, Ok(Power::Off { saved: true }));
                if saved && still {
                    return Err(hinted(
                        format!("{} could not continue from its saved state: {e:#}", self.name),
                        "the saved state was kept. Report this to the user; only they decide whether to discard it \
                         (vm_power with action discard_saved_state) and boot Windows anew",
                    ));
                }
                return Err(e.context(format!("{} could not be started", self.name)));
            }
        };
        let run_id = on(&self.backend, |b| b.run_id()).await?.unwrap_or_default();
        let mut state = self.state();
        state.ours = Some(run_id);
        state.last_renew = Instant::now();
        state.save_failed = None;
        state.log = None;
        drop(state);
        self.remember();
        Ok(resumed)
    }

    async fn check_ram(&self) -> Result<()> {
        let Some(needed) = on(&self.backend, |b| b.memory_bytes()).await? else { return Ok(()) };
        let free = available_ram().unwrap_or(u64::MAX);
        let reserve = (self.global.defaults.min_free_ram_gb * (1u64 << 30) as f64) as u64;
        if free < needed + reserve {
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
    /// the answer; screenshots and keys still work without a helper.
    async fn wait_until_usable(self: &Arc<Self>, resumed: bool, progress: &Progress) -> Vec<String> {
        let mut lines = Vec::new();
        let deadline = Instant::now() + self.config.start_timeout(resumed);
        progress("Waiting for the guest".into());
        let ready = loop {
            if self.guest.ready().await {
                break true;
            }
            if Instant::now() > deadline {
                break false;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        };
        if self.config.channel() == Channel::None {
            // Nobody inside answers, so the first picture has to do.
            while Instant::now() < deadline {
                match on(&self.backend, |b| b.screenshot()).await {
                    Ok(picture) if !is_blank(&picture) => break,
                    _ => tokio::time::sleep(Duration::from_millis(500)).await,
                }
            }
            return lines;
        }
        if !ready {
            let doctor = format!("`qemu-mcp doctor {}` names what is missing", self.name);
            lines.push(format!("The guest does not answer. Only screenshot, mouse and keyboard work; {doctor}."));
            return lines;
        }
        if self.config.lifecycle.sync_clock
            && let Err(e) = self.guest.sync_clock().await
        {
            lines.push(format!("The clock of the guest could not be set: {e:#}"));
        }
        if self.config.channel() == Channel::Helper {
            match self.update_helper().await {
                Ok(true) => lines.push("The guest helper was updated.".into()),
                Ok(false) => {}
                Err(e) => lines.push(format!("The guest helper could not be updated: {e:#}")),
            }
        }
        lines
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
    pub async fn save(self: &Arc<Self>, progress: &Progress) -> Result<Vec<String>> {
        let _guard = self.lifecycle.lock().await;
        self.save_locked(progress).await
    }

    async fn save_locked(self: &Arc<Self>, progress: &Progress) -> Result<Vec<String>> {
        let mut lines = self.wind_down(progress).await;
        let (ours, session) = {
            let state = self.state();
            (state.ours.is_some(), state.holder.as_ref().map(|h| h.session.clone()))
        };
        if !ours {
            self.release();
            lines.push(format!("{} is free again. It keeps running, because somebody else started it.", self.name));
            return Ok(lines);
        }
        match on(&self.backend, |b| b.power()).await? {
            Power::Off { .. } => lines.push(format!("{} was already off.", self.name)),
            _ => match self.config.lifecycle.stop {
                StopMode::LeaveRunning => {
                    self.release();
                    self.remember();
                    lines.push(format!("{} is free again and keeps running, as the config says.", self.name));
                    return Ok(lines);
                }
                StopMode::Save => {
                    let begin = Instant::now();
                    if let Err(e) = self.save_with_progress(progress).await {
                        self.state().save_failed = Some(Instant::now());
                        return Err(e.context(format!("{} could not be saved and still runs", self.name)));
                    }
                    lines.push(format!("{} was saved in {} s.", self.name, begin.elapsed().as_secs()));
                }
                StopMode::Shutdown => {
                    self.shut_down(progress).await?;
                    lines.push(format!("{} was shut down.", self.name));
                }
            },
        }
        self.forget_run();
        if let Some(session) = session {
            self.after_save(&session).await;
        }
        Ok(lines)
    }

    /// The VM is off: nothing about this run matters any more.
    pub fn forget_run(&self) {
        self.release();
        let mut state = self.state();
        state.ours = None;
        state.save_failed = None;
        state.usb.clear();
        state.jobs.clear();
        drop(state);
        self.remember();
    }

    /// Stops captures, forwards and pipes, takes USB devices back, closes the channel.
    async fn wind_down(self: &Arc<Self>, progress: &Progress) -> Vec<String> {
        let mut lines = Vec::new();
        let captures = std::mem::take(&mut self.state().captures);
        for (name, capture) in captures {
            progress(format!("Stopping the capture {name}"));
            lines.push(match capture.stop(self).await {
                Ok(text) => text,
                Err(e) => format!("The capture {name} could not be stopped cleanly: {e:#}"),
            });
        }
        self.state().forwards.clear();
        self.state().pipes.clear();
        if !self.state().usb.is_empty() {
            progress("Taking USB devices back".into());
            lines.extend(self.usb_detach(None).await.unwrap_or_else(|e| vec![format!("{e:#}")]));
        }
        self.guest.disconnect().await;
        lines
    }

    async fn save_with_progress(self: &Arc<Self>, progress: &Progress) -> Result<()> {
        let saving = on(&self.backend, |b| b.save());
        tokio::pin!(saving);
        let mut tick = tokio::time::interval(Duration::from_secs(3));
        loop {
            tokio::select! {
                result = &mut saving => return result,
                _ = tick.tick() => {
                    let done = on(&self.backend, |b| Ok(b.libvirt().and_then(|l| l.save_progress()))).await;
                    progress(match done {
                        Ok(Some((done, total))) => format!("Saving {}: {} of {}", self.name, human_size(done), human_size(total)),
                        _ => format!("Saving {}", self.name),
                    });
                }
            }
        }
    }

    pub async fn shut_down(&self, progress: &Progress) -> Result<()> {
        on(&self.backend, |b| b.shutdown()).await?;
        progress(format!("Shutting {} down", self.name));
        for _ in 0..180 {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if matches!(on(&self.backend, |b| b.power()).await, Ok(Power::Off { .. })) {
                return Ok(());
            }
        }
        Err(hinted(
            format!("{} did not shut down within 3 minutes", self.name),
            "take a screenshot: a program may ask whether to save something",
        ))
    }

    pub async fn after_save(&self, session: &Session) {
        if let Some(hook) = &self.global.hooks.after_save
            && let Err(e) = hooks::run(hook, session).await
        {
            eprintln!("after_save: {e:#}");
        }
    }

    // ---------------------------------------------------------------- idle

    /// Called every few seconds. `connected` says whether the MCP server of the holder is there.
    pub async fn tick(self: &Arc<Self>, connected: impl Fn(&str) -> bool) {
        // Decide and save under one lock: a session that starts the VM right now must not see
        // it saved for reasons that are over.
        let Ok(_guard) = self.lifecycle.try_lock() else { return };
        let Some((ours, renew, reason)) = self.why_save(connected) else { return };
        if let Some(session) = renew
            && let Some(hook) = &self.global.hooks.renew
            && let Err(e) = hooks::run(hook, &session).await
        {
            self.state().events.push(format!("The renew hook failed: {}", tail(&format!("{e:#}"), 300)));
        }
        let Some(reason) = reason else { return };
        if !ours {
            // Only the lock can go: the user started this VM.
            let lines = self.wind_down(&quiet()).await;
            self.release();
            eprintln!("{}: released, {reason}. {}", self.name, lines.join(" "));
            return;
        }
        // A VM that was shut down from the inside needs no saving.
        if matches!(on(&self.backend, |b| b.power()).await, Ok(Power::Off { .. })) {
            let session = self.state().holder.as_ref().map(|h| h.session.clone());
            self.wind_down(&quiet()).await;
            self.forget_run();
            if let Some(session) = session {
                self.after_save(&session).await;
            }
            return;
        }
        if on(&self.backend, |b| Ok(b.has_viewer())).await.unwrap_or(false) {
            // The user is watching. Start counting anew.
            self.state().last_used = Instant::now();
            return;
        }
        eprintln!("{}: saving, {reason}", self.name);
        match self.save_locked(&quiet()).await {
            Ok(lines) => eprintln!("{}", lines.join(" ")),
            Err(e) => eprintln!("{e:#}"),
        }
    }

    /// Whether the VM is ours, a session whose claim needs renewing, and why to save now.
    fn why_save(&self, connected: impl Fn(&str) -> bool) -> Option<(bool, Option<Session>, Option<String>)> {
        const GRACE: Duration = Duration::from_secs(60);
        const RETRY: Duration = Duration::from_secs(300);
        let mut state = self.state();
        let ours = state.ours.is_some();
        if !ours && state.holder.is_none() {
            return None;
        }
        let defaults = &self.global.defaults;
        let idle = state.last_used.elapsed();
        let mut reason = None;
        if let Some(holder) = state.holder.clone().filter(|h| h.session.lasting) {
            if connected(&holder.session.id) {
                state.gone_since = None;
            } else {
                let gone = *state.gone_since.get_or_insert_with(Instant::now);
                if gone.elapsed() > GRACE {
                    reason = Some("its session has ended".to_owned());
                }
            }
        }
        let busy = !state.captures.is_empty() || state.jobs.values().any(|j| !j.finished);
        let minutes = if busy { defaults.busy_limit_minutes } else { defaults.idle_save_minutes };
        if defaults.idle_save_minutes > 0 && idle > Duration::from_secs(minutes * 60) {
            reason = Some(format!("nobody used it for {} min", idle.as_secs() / 60));
        }
        if state.save_failed.is_some_and(|t| t.elapsed() < RETRY) {
            reason = None;
        }
        let period = Duration::from_secs(self.global.hooks.renew_minutes.max(1) * 60);
        let mut renew = None;
        if ours && state.last_renew.elapsed() > period {
            state.last_renew = Instant::now();
            renew = state.holder.as_ref().map(|h| h.session.clone());
        }
        Some((ours, renew, reason))
    }
}

pub fn quiet() -> Progress {
    Arc::new(|_| {})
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

    fn session(id: &str, lasting: bool) -> Session {
        Session { id: id.into(), cwd: "/tmp".into(), env: BTreeMap::new(), lasting }
    }

    fn vm() -> Arc<Vm> {
        let config = Config::parse("[vm.fake]\nuri = \"test:///default\"\ndomain = \"test\"\nos = \"other\"").unwrap();
        let (_, vm) = config.pick(None).unwrap();
        Vm::new(format!("fake-{}", crate::guest::helper::random()), vm, Arc::new(config)).unwrap()
    }

    #[test]
    fn one_session_at_a_time() {
        let vm = vm();
        assert!(vm.check_holder(&session("a", true)).is_err());
        vm.claim(&session("a", true), "work").unwrap();
        vm.check_holder(&session("a", true)).unwrap();
        let error = vm.claim(&session("b", true), "").unwrap_err().to_string();
        assert!(error.contains("session a") && error.contains("work"), "{error}");
    }

    #[test]
    fn a_vm_is_saved_when_its_session_is_gone_or_idle() {
        let vm = vm();
        let long_ago = Instant::now().checked_sub(Duration::from_secs(16 * 60)).unwrap();
        vm.claim(&session("a", true), "").unwrap();
        vm.state().ours = Some("1".into());
        assert!(vm.why_save(|_| true).unwrap().2.is_none());
        assert!(vm.why_save(|_| false).unwrap().2.is_none(), "there is a grace period");
        vm.state().gone_since = Some(long_ago);
        assert!(vm.why_save(|_| false).unwrap().2.unwrap().contains("ended"));
        assert!(vm.why_save(|_| true).unwrap().2.is_none(), "it came back");
        vm.state().last_used = long_ago;
        assert!(vm.why_save(|_| true).unwrap().2.unwrap().contains("16 min"));
        // A terminal has no connection between two commands.
        vm.release();
        vm.claim(&session("t", false), "").unwrap();
        assert!(vm.why_save(|_| false).unwrap().2.is_none());
    }

    #[test]
    fn ram_is_known() {
        assert!(available_ram().unwrap() > 1 << 20);
    }
}

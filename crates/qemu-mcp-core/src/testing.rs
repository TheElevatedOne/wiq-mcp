//! For tests: a virtual machine that only exists in memory. It writes down what is asked of
//! it, and can be told to fail or to take long.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Result, bail};
use image::RgbImage;
use serde_json::Value;

use crate::backend::{Backend, ChannelIo, Power, UsbAddress};
use crate::config::Config;
use crate::ipc::Session;
use crate::vm::Vm;

#[derive(Default)]
pub struct State {
    pub on: bool,
    pub paused: bool,
    pub saved: bool,
    /// Counts the starts.
    pub run: u32,
    pub memory: Option<u64>,
    pub viewer: bool,
    pub usb: Vec<UsbAddress>,
    /// Everything that changed the VM, in order.
    pub calls: Vec<String>,
    /// Calls that fail, with their message.
    pub broken: HashMap<&'static str, String>,
    pub slow: HashMap<&'static str, Duration>,
}

#[derive(Default)]
pub struct Fake(Mutex<State>);

impl Fake {
    /// Off, with a saved state.
    pub fn saved() -> Arc<Self> {
        let fake = Self::default();
        fake.state().saved = true;
        Arc::new(fake)
    }

    /// Already running, because somebody else started it.
    pub fn running() -> Arc<Self> {
        let fake = Self::default();
        fake.start_by_somebody();
        Arc::new(fake)
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn start_by_somebody(&self) {
        let mut state = self.state();
        state.on = true;
        state.saved = false;
        state.run += 1;
    }

    /// The guest shut down from the inside, or QEMU crashed.
    pub fn vanish(&self) {
        let mut state = self.state();
        state.on = false;
        state.paused = false;
        state.usb.clear();
    }

    pub fn fail(&self, call: &'static str, message: &str) {
        self.state().broken.insert(call, message.into());
    }

    pub fn repair(&self, call: &'static str) {
        self.state().broken.remove(call);
    }

    pub fn delay(&self, call: &'static str, time: Duration) {
        self.state().slow.insert(call, time);
    }

    pub fn calls(&self) -> Vec<String> {
        self.state().calls.clone()
    }

    /// Waits if the call is slow, and fails if it is broken.
    fn enter(&self, call: &'static str) -> Result<()> {
        let time = self.state().slow.get(call).copied();
        if let Some(time) = time {
            std::thread::sleep(time);
        }
        match self.state().broken.get(call) {
            Some(message) => bail!("{message}"),
            None => Ok(()),
        }
    }

    fn change(&self, call: &'static str) -> Result<MutexGuard<'_, State>> {
        self.state().calls.push(call.into());
        self.enter(call)?;
        Ok(self.state())
    }
}

impl Backend for Fake {
    fn power(&self) -> Result<Power> {
        self.enter("power")?;
        let state = self.state();
        Ok(match (state.on, state.paused) {
            (true, false) => Power::Running,
            (true, true) => Power::Paused,
            (false, _) => Power::Off { saved: state.saved },
        })
    }

    fn run_id(&self) -> Result<Option<String>> {
        self.enter("run_id")?;
        let state = self.state();
        Ok(state.on.then(|| state.run.to_string()))
    }

    fn memory_bytes(&self) -> Result<Option<u64>> {
        self.enter("memory")?;
        Ok(self.state().memory)
    }

    fn start(&self) -> Result<()> {
        let mut state = self.change("start")?;
        if state.on {
            bail!("domain is already running");
        }
        state.on = true;
        state.saved = false;
        state.run += 1;
        Ok(())
    }

    fn save(&self) -> Result<()> {
        let mut state = self.change("save")?;
        if !state.on {
            bail!("domain is not running");
        }
        state.on = false;
        state.paused = false;
        state.saved = true;
        Ok(())
    }

    fn pause(&self, on: bool) -> Result<()> {
        self.change(if on { "pause" } else { "resume" })?.paused = on;
        Ok(())
    }

    fn shutdown(&self) -> Result<()> {
        let mut state = self.change("shutdown")?;
        if !state.paused {
            state.on = false;
        }
        Ok(())
    }

    fn power_off(&self) -> Result<()> {
        self.change("power_off")?.on = false;
        Ok(())
    }

    fn discard_saved_state(&self) -> Result<()> {
        self.change("discard")?.saved = false;
        Ok(())
    }

    fn screenshot(&self) -> Result<RgbImage> {
        self.enter("screenshot")?;
        if !self.state().on {
            bail!("domain is not running");
        }
        Ok(RgbImage::from_fn(64, 48, |x, y| image::Rgb([x as u8 * 4, y as u8 * 5, 90])))
    }

    fn keys(&self, _: &[u16], _: u32) -> Result<()> {
        self.change("keys").map(drop)
    }

    fn monitor(&self, command: &str, _: Value) -> Result<Value> {
        bail!("no monitor for {command}")
    }

    fn agent(&self, _: &str, _: Value, _: i32) -> Result<Value> {
        bail!("no guest agent")
    }

    fn open_channel(&self, _: &str) -> Result<ChannelIo> {
        bail!("no channels")
    }

    fn usb_attach(&self, device: &UsbAddress) -> Result<()> {
        self.change("usb_attach")?.usb.push(device.clone());
        Ok(())
    }

    fn usb_detach(&self, device: &UsbAddress) -> Result<()> {
        let mut state = self.change("usb_detach")?;
        let before = state.usb.len();
        state.usb.retain(|d| d.alias != device.alias);
        if state.usb.len() == before {
            bail!("no device with this alias");
        }
        Ok(())
    }

    fn set_network(&self, _: bool) -> Result<()> {
        self.change("network").map(drop)
    }

    fn addresses(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    fn usb_attached(&self) -> Result<Vec<UsbAddress>> {
        Ok(self.state().usb.clone())
    }

    fn drop_outdated_state(&self) -> Result<bool> {
        let mut state = self.state();
        let outdated = state.on && !state.paused && state.saved;
        state.saved &= !outdated;
        Ok(outdated)
    }

    fn has_viewer(&self) -> bool {
        self.state().viewer
    }
}

/// The folder that stands in for all folders of the user while unit tests run.
pub fn folder() -> PathBuf {
    static FOLDER: LazyLock<PathBuf> = LazyLock::new(|| {
        extern "C" fn clean() {
            let _ = std::fs::remove_dir_all(&*FOLDER);
        }
        // SAFETY: `clean` is a plain function that uses nothing which exit has taken down.
        unsafe { libc::atexit(clean) };
        std::env::temp_dir().join(format!("qemu-mcp-unit-{}", std::process::id()))
    });
    FOLDER.clone()
}

pub fn session(id: &str, lasting: bool) -> Session {
    let env = BTreeMap::from([("CLAUDE_CODE_SESSION_ID".to_owned(), id.to_owned())]);
    Session { id: id.into(), cwd: std::env::temp_dir(), env, lasting, person: false }
}

/// A VM called `name` around a fake. A second one with the same name is what a new daemon
/// would see.
pub fn vm(name: &str, fake: &Arc<Fake>, more: &str) -> Arc<Vm> {
    let text = format!("[vm.{name}]\nos = \"other\"\n{more}");
    let config = Arc::new(Config::parse(&text).unwrap());
    let (name, vm) = config.pick(None).unwrap();
    std::fs::create_dir_all(crate::runtime_dir()).unwrap();
    Vm::with_backend(name, vm, config, fake.clone())
}

//! Control of a virtual machine from the outside. Works without anything in the guest.

mod libvirt;
mod media;
mod qmp;

use std::io::{Read, Write};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use image::RgbImage;
use serde_json::Value;

use crate::config::{BackendKind, VmConfig, expand};

pub use libvirt::{Checkpoint, Libvirt, escape};
pub use qmp::Qmp;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Power {
    Running,
    Paused,
    Off {
        saved: bool,
    },
    /// Shutting down, crashed and so on.
    Other(String),
}

impl Power {
    pub fn is_on(&self) -> bool {
        matches!(self, Power::Running | Power::Paused)
    }
}

impl std::fmt::Display for Power {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Power::Running => f.write_str("running"),
            Power::Paused => f.write_str("paused"),
            Power::Off { saved: true } => f.write_str("off, with a saved state"),
            Power::Off { saved: false } => f.write_str("off, without a saved state"),
            Power::Other(text) => f.write_str(text),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Left,
    Middle,
    Right,
    WheelUp,
    WheelDown,
}

impl Button {
    fn name(self) -> &'static str {
        match self {
            Button::Left => "left",
            Button::Middle => "middle",
            Button::Right => "right",
            Button::WheelUp => "wheel-up",
            Button::WheelDown => "wheel-down",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Pointer {
    /// Absolute position, 0 to 32767 on each axis.
    Move {
        x: u32,
        y: u32,
    },
    Button {
        button: Button,
        down: bool,
    },
}

/// Names of attachments begin with this. libvirt keeps only names that start with "ua-".
pub const USB_ALIAS: &str = "ua-qemu-mcp-usb-";

/// A host USB device as the hypervisor should see it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UsbAddress {
    pub bus: u8,
    pub device: u8,
    /// Name of the attachment, so that it can be removed after the device is gone.
    pub alias: String,
}

/// Why QEMU can stop a VM by itself.
const DISK_FAILED: &str = "its disk could not be written. Is the disk of the host full?";
const WATCHDOG: &str = "its watchdog has stopped it";

/// Both directions of a guest channel. Reading and writing happen on different threads.
pub struct ChannelIo {
    pub reader: Box<dyn Read + Send>,
    pub writer: Box<dyn Write + Send>,
    /// Ends a blocked read or write. May itself take as long as the guest reads nothing, so it
    /// belongs on a thread of its own.
    pub close: Box<dyn FnOnce() + Send>,
}

/// All calls block. Use [`on`] from async code.
pub trait Backend: Send + Sync {
    fn power(&self) -> Result<Power>;
    /// Tells two runs of the same VM apart. Nothing while it is off.
    fn run_id(&self) -> Result<Option<String>>;
    fn memory_bytes(&self) -> Result<Option<u64>>;
    fn start(&self) -> Result<()>;
    fn save(&self) -> Result<()>;
    fn pause(&self, on: bool) -> Result<()>;
    fn shutdown(&self) -> Result<()>;
    fn power_off(&self) -> Result<()>;
    fn discard_saved_state(&self) -> Result<()>;
    fn screenshot(&self) -> Result<RgbImage>;
    /// Linux key codes, pressed together. Returns when they are released again.
    fn keys(&self, codes: &[u16], hold_ms: u32) -> Result<()>;
    /// A raw QMP command. Returns the content of `return`.
    fn monitor(&self, command: &str, arguments: Value) -> Result<Value>;
    /// A raw guest agent command. Returns the content of `return`.
    fn agent(&self, command: &str, arguments: Value, timeout_s: i32) -> Result<Value>;
    fn open_channel(&self, name: &str) -> Result<ChannelIo>;
    fn usb_attach(&self, device: &UsbAddress) -> Result<()>;
    fn usb_detach(&self, device: &UsbAddress) -> Result<()>;
    fn set_network(&self, on: bool) -> Result<()>;
    fn addresses(&self) -> Result<Vec<String>>;

    /// The devices in the running VM that [`Self::usb_attach`] has put there, whichever
    /// process called it.
    fn usb_attached(&self) -> Result<Vec<UsbAddress>> {
        Ok(Vec::new())
    }

    /// Deletes a saved state from before the present run and says whether there was one. A VM
    /// that runs normally has none.
    fn drop_outdated_state(&self) -> Result<bool> {
        Ok(false)
    }

    /// If something else than a request has paused the VM: what.
    fn why_paused(&self) -> Option<String> {
        None
    }

    /// Whether the present run began with a boot. libvirt boots by itself if a saved state is
    /// incomplete.
    fn has_booted(&self) -> Result<bool> {
        Ok(false)
    }

    /// For what only libvirt can do: checkpoints and changing the definition.
    fn libvirt(&self) -> Option<&Libvirt> {
        None
    }

    fn pointer(&self, events: &[Pointer]) -> Result<()> {
        let events: Vec<Value> = events
            .iter()
            .flat_map(|event| match *event {
                Pointer::Move { x, y } => vec![
                    serde_json::json!({"type": "abs", "data": {"axis": "x", "value": x}}),
                    serde_json::json!({"type": "abs", "data": {"axis": "y", "value": y}}),
                ],
                Pointer::Button { button, down } => {
                    vec![serde_json::json!({"type": "btn", "data": {"button": button.name(), "down": down}})]
                }
            })
            .collect();
        self.monitor("input-send-event", serde_json::json!({ "events": events }))?;
        Ok(())
    }

    /// Whether somebody watches the VM in a viewer.
    fn has_viewer(&self) -> bool {
        [("query-spice", "channels"), ("query-vnc", "clients")].into_iter().any(|(command, connected)| {
            let answer = self.monitor(command, Value::Null).unwrap_or_default();
            answer[connected].as_array().is_some_and(|list| !list.is_empty())
        })
    }
}

pub fn open(name: &str, config: &VmConfig) -> Result<Arc<dyn Backend>> {
    Ok(match config.backend {
        BackendKind::Libvirt => Arc::new(Libvirt::new(config.uri(), config.domain.as_deref().unwrap_or(name))),
        BackendKind::Qmp => match &config.socket {
            Some(socket) => Arc::new(Qmp::new(expand(socket))),
            None => bail!("backend = \"qmp\" needs `socket`"),
        },
    })
}

/// Runs a blocking call beside the async tasks.
pub async fn on<T: Send + 'static>(
    backend: &Arc<dyn Backend>,
    call: impl FnOnce(&dyn Backend) -> Result<T> + Send + 'static,
) -> Result<T> {
    let backend = backend.clone();
    tokio::task::spawn_blocking(move || call(backend.as_ref())).await?
}

/// QEMU answers at once and then presses and releases the keys one by one, with `hold_ms` after
/// each step. It drops keys without a word if too many are waiting, so nobody may be faster.
fn wait_for_release(codes: &[u16], hold_ms: u32) {
    std::thread::sleep(Duration::from_millis(2 * codes.len() as u64 * u64::from(hold_ms)));
}

/// Takes `return` out of a QMP or agent answer.
fn unwrap_return(command: &str, text: &str) -> Result<Value> {
    let mut answer: Value = serde_json::from_str(text)?;
    if let Some(error) = answer.get("error") {
        let text = error.get("desc").and_then(Value::as_str).unwrap_or("unknown error");
        bail!("{command}: {text}");
    }
    Ok(answer.get_mut("return").map(Value::take).unwrap_or(Value::Null))
}

fn command_json(command: &str, arguments: Value) -> String {
    match arguments {
        Value::Null => serde_json::json!({ "execute": command }),
        arguments => serde_json::json!({ "execute": command, "arguments": arguments }),
    }
    .to_string()
}

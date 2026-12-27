//! A QEMU process that somebody else started, reached through its QMP socket.

use std::io::{self, BufRead, BufReader, ErrorKind, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use image::RgbImage;
use serde_json::{Value, json};

use super::{
    Backend, ChannelIo, DISK_FAILED, Power, UsbAddress, WATCHDOG, command_json, unwrap_return, wait_for_release,
};
use crate::reply::hinted;

pub struct Qmp {
    socket: PathBuf,
    turn: Mutex<()>,
}

impl Qmp {
    pub fn new(socket: PathBuf) -> Self {
        Self { socket, turn: Mutex::new(()) }
    }

    /// QEMU serves one connection at a time, so none is kept: other programs may use the
    /// socket too, and the next QEMU at the same place is found.
    fn call(&self, command: &str, arguments: Value) -> Result<Value> {
        let _turn = self.turn.lock().unwrap();
        let mut reader = self.open()?;
        exchange(&mut reader, command, arguments)
    }

    fn open(&self) -> Result<BufReader<UnixStream>> {
        let stream = UnixStream::connect(&self.socket).map_err(|e| {
            hinted(
                format!("no QEMU at {}: {e}", self.socket.display()),
                "start the virtual machine with `-qmp unix:<socket>,server=on,wait=off`",
            )
        })?;
        let mut reader = BufReader::new(stream);
        reader.get_ref().set_read_timeout(Some(Duration::from_secs(4)))?;
        reader.read_line(&mut String::new()).map_err(|_| {
            hinted(
                format!("QEMU at {} does not answer. Maybe another program uses its socket", self.socket.display()),
                "only one can use it at a time. A second `-qmp` option gives this program one of its own",
            )
        })?;
        reader.get_ref().set_read_timeout(Some(Duration::from_secs(20)))?;
        exchange(&mut reader, "qmp_capabilities", Value::Null)?;
        Ok(reader)
    }
}

fn exchange(reader: &mut BufReader<UnixStream>, command: &str, arguments: Value) -> Result<Value> {
    let mut line = command_json(command, arguments);
    line.push('\n');
    reader.get_mut().write_all(line.as_bytes())?;
    loop {
        let mut answer = String::new();
        if reader.read_line(&mut answer)? == 0 {
            return Err(io::Error::from(ErrorKind::UnexpectedEof).into());
        }
        // Events arrive between a command and its answer.
        let value: Value = serde_json::from_str(&answer)?;
        if value.get("return").is_some() || value.get("error").is_some() {
            return unwrap_return(command, &answer);
        }
    }
}

const NOT_HERE: &str = "a VM with backend = \"qmp\" cannot do this, because somebody else started it";

impl Backend for Qmp {
    fn power(&self) -> Result<Power> {
        // A QEMU that was killed leaves its socket behind.
        if let Err(e) = UnixStream::connect(&self.socket)
            && matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused)
        {
            return Ok(Power::Off { saved: false });
        }
        let status = self.call("query-status", Value::Null)?;
        Ok(match status["status"].as_str().unwrap_or("unknown") {
            "running" => Power::Running,
            // The last two are pauses that QEMU makes by itself.
            "paused" | "io-error" | "watchdog" => Power::Paused,
            other => Power::Other(other.into()),
        })
    }

    fn why_paused(&self) -> Option<String> {
        match self.call("query-status", Value::Null).ok()?["status"].as_str()? {
            "io-error" => Some(DISK_FAILED.into()),
            "watchdog" => Some(WATCHDOG.into()),
            _ => None,
        }
    }

    fn run_id(&self) -> Result<Option<String>> {
        Ok(None)
    }

    fn memory_bytes(&self) -> Result<Option<u64>> {
        Ok(None)
    }

    fn start(&self) -> Result<()> {
        bail!(NOT_HERE)
    }

    fn save(&self) -> Result<()> {
        bail!(NOT_HERE)
    }

    fn pause(&self, on: bool) -> Result<()> {
        self.call(if on { "stop" } else { "cont" }, Value::Null).map(drop)
    }

    fn shutdown(&self) -> Result<()> {
        self.call("system_powerdown", Value::Null).map(drop)
    }

    fn power_off(&self) -> Result<()> {
        let result = self.call("quit", Value::Null);
        // It may be gone before it has answered.
        if result.is_err() && matches!(self.power(), Ok(Power::Off { .. })) {
            return Ok(());
        }
        result.map(drop)
    }

    fn discard_saved_state(&self) -> Result<()> {
        bail!(NOT_HERE)
    }

    fn screenshot(&self) -> Result<RgbImage> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("qemu-mcp-{}-{number}.ppm", std::process::id()));
        self.call("screendump", json!({ "filename": path }))?;
        let picture = image::open(&path).context("unreadable screenshot");
        let _ = std::fs::remove_file(&path);
        Ok(picture?.into_rgb8())
    }

    fn keys(&self, codes: &[u16], hold_ms: u32) -> Result<()> {
        // Below 0x54 Linux key codes and the XT scan codes that QEMU calls "number" are the
        // same. The others have names.
        let mut keys = Vec::new();
        for &code in codes {
            keys.push(match (code, qcode(code)) {
                (_, Some(name)) => json!({ "type": "qcode", "data": name }),
                (0..=0x53, None) => json!({ "type": "number", "data": code }),
                _ => bail!("key code {code} is not supported by the QMP backend"),
            });
        }
        self.call("send-key", json!({ "keys": keys, "hold-time": hold_ms }))?;
        wait_for_release(codes, hold_ms);
        Ok(())
    }

    fn monitor(&self, command: &str, arguments: Value) -> Result<Value> {
        self.call(command, arguments)
    }

    fn agent(&self, _: &str, _: Value, _: i32) -> Result<Value> {
        bail!("the QMP backend has no guest agent")
    }

    fn open_channel(&self, _: &str) -> Result<ChannelIo> {
        bail!("the QMP backend has no guest channels")
    }

    fn usb_attach(&self, device: &UsbAddress) -> Result<()> {
        self.call(
            "device_add",
            json!({ "driver": "usb-host", "id": device.alias, "hostbus": device.bus, "hostaddr": device.device }),
        )
        .map(drop)
    }

    fn usb_detach(&self, device: &UsbAddress) -> Result<()> {
        self.call("device_del", json!({ "id": device.alias })).map(drop)
    }

    fn set_network(&self, _: bool) -> Result<()> {
        bail!("the QMP backend does not know the network card. Use libvirt for this")
    }

    fn addresses(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
}

/// QEMU's names for the keys whose Linux code differs from the scan code.
fn qcode(code: u16) -> Option<&'static str> {
    Some(match code {
        87 => "f11",
        88 => "f12",
        96 => "kp_enter",
        97 => "ctrl_r",
        99 => "print",
        100 => "alt_r",
        102 => "home",
        103 => "up",
        104 => "pgup",
        105 => "left",
        106 => "right",
        107 => "end",
        108 => "down",
        109 => "pgdn",
        110 => "insert",
        111 => "delete",
        119 => "pause",
        125 => "meta_l",
        126 => "meta_r",
        127 => "compose",
        _ => return None,
    })
}

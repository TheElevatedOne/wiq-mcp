//! A QEMU process that somebody else started, reached through its QMP socket.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use image::RgbImage;
use serde_json::{Value, json};

use super::{Backend, ChannelIo, Power, UsbAddress, command_json, unwrap_return, wait_for_release};
use crate::reply::hinted;

pub struct Qmp {
    socket: PathBuf,
    connection: Mutex<Option<BufReader<UnixStream>>>,
}

impl Qmp {
    pub fn new(socket: PathBuf) -> Self {
        Self { socket, connection: Mutex::new(None) }
    }

    fn call(&self, command: &str, arguments: Value) -> Result<Value> {
        let mut slot = self.connection.lock().unwrap();
        if slot.is_none() {
            *slot = Some(self.open()?);
        }
        let result = exchange(slot.as_mut().unwrap(), command, arguments);
        if result.as_ref().is_err_and(|e| e.downcast_ref::<std::io::Error>().is_some()) {
            *slot = None;
        }
        result
    }

    fn open(&self) -> Result<BufReader<UnixStream>> {
        let stream = UnixStream::connect(&self.socket).map_err(|e| {
            hinted(
                format!("no QEMU at {}: {e}", self.socket.display()),
                "start the virtual machine with `-qmp unix:<socket>,server=on,wait=off`",
            )
        })?;
        stream.set_read_timeout(Some(Duration::from_secs(20)))?;
        let mut reader = BufReader::new(stream);
        reader.read_line(&mut String::new())?;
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
            return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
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
        if !self.socket.exists() {
            return Ok(Power::Off { saved: false });
        }
        let status = self.call("query-status", Value::Null)?;
        Ok(match status["status"].as_str().unwrap_or("unknown") {
            "running" => Power::Running,
            "paused" => Power::Paused,
            other => Power::Other(other.into()),
        })
    }

    fn run_id(&self) -> Result<Option<String>> {
        Ok(None)
    }

    fn memory_bytes(&self) -> Result<Option<u64>> {
        Ok(None)
    }

    fn start(&self) -> Result<bool> {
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
        self.call("quit", Value::Null).map(drop)
    }

    fn discard_saved_state(&self) -> Result<()> {
        bail!(NOT_HERE)
    }

    fn screenshot(&self) -> Result<RgbImage> {
        let dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        let path = dir.join(format!("qemu-mcp-{}.ppm", std::process::id()));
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

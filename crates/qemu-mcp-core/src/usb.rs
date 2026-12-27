//! Host USB devices: which may go into a VM, and following a device that changes its ID.

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use nusb::{DeviceInfo, MaybeFuture};
use serde::{Deserialize, Serialize};

use crate::backend::{USB_ALIAS, UsbAddress};
use crate::config::UsbPattern;
use crate::reply::hinted;
use crate::vm::Vm;

const HUB: u8 = 9;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Device {
    pub vendor: u16,
    pub product: u16,
    pub name: String,
    pub bus: u8,
    pub address: u8,
    /// Name in sysfs, such as `1-4.2`: the physical port.
    pub port: String,
    pub hub: bool,
}

impl Device {
    pub fn from_info(info: &DeviceInfo) -> Self {
        let name = [info.manufacturer_string(), info.product_string()];
        let name = name.into_iter().flatten().map(str::trim).collect::<Vec<_>>().join(" ");
        Self {
            vendor: info.vendor_id(),
            product: info.product_id(),
            name: if name.is_empty() { "(no name)".into() } else { name },
            bus: info.busnum(),
            address: info.device_address(),
            port: info.sysfs_path().file_name().unwrap_or_default().to_string_lossy().into_owned(),
            hub: info.class() == HUB,
        }
    }

    pub fn id(&self) -> String {
        format!("{:04x}:{:04x}", self.vendor, self.product)
    }

    /// Whether a Linux driver uses the device again.
    fn has_driver(&self) -> bool {
        let prefix = format!("{}:", self.port);
        let Ok(entries) = std::fs::read_dir("/sys/bus/usb/devices") else { return false };
        entries
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
            .any(|e| Path::new(&e.path()).join("driver").exists())
    }
}

pub fn devices() -> Result<Vec<Device>> {
    Ok(nusb::list_devices().wait()?.map(|d| Device::from_info(&d)).collect())
}

/// A device that was handed to the VM.
#[derive(Debug, Clone)]
pub struct Attachment {
    pub device: Device,
    /// How the hypervisor knows it. Nothing while the device is off the bus.
    pub address: Option<UsbAddress>,
    pub pattern: UsbPattern,
    pub gone_since: Option<Instant>,
    /// IDs it had, for the answer.
    pub history: Vec<String>,
}

/// Bus and address of the devices in the VM. Shared with usbmon captures.
pub type Watched = Arc<Mutex<HashSet<(u8, u8)>>>;

fn new_address(device: &Device) -> UsbAddress {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let number = NEXT.fetch_add(1, Ordering::Relaxed);
    let alias = format!("{USB_ALIAS}{}-{number}", std::process::id());
    UsbAddress { bus: device.bus, device: device.address, alias }
}

/// Finds the device that `wanted` means: `vendor:product`, `vendor`, a port or part of the name.
pub fn find(wanted: &str, allowed: &[UsbPattern]) -> Result<(Device, UsbPattern)> {
    choose(&devices()?, wanted, allowed)
}

fn choose(all: &[Device], wanted: &str, allowed: &[UsbPattern]) -> Result<(Device, UsbPattern)> {
    let lower = wanted.to_lowercase();
    let pattern = UsbPattern::parse(wanted).or_else(|_| UsbPattern::parse(&format!("{wanted}:*"))).ok();
    let is_meant = |d: &Device| {
        pattern.is_some_and(|p| p.matches(d.vendor, d.product))
            || d.port == wanted
            || (lower.len() > 2 && d.name.to_lowercase().contains(&lower))
    };
    let meant: Vec<&Device> = all.iter().filter(|d| is_meant(d)).collect();
    if meant.is_empty() {
        return Err(hinted(format!("no USB device matches \"{wanted}\""), "call usb with action list"));
    }
    let usable = meant.iter().filter_map(|d| {
        let pattern = allowed.iter().find(|p| p.matches(d.vendor, d.product))?;
        (!d.hub).then_some(((*d).clone(), *pattern))
    });
    let mut usable: Vec<(Device, UsbPattern)> = usable.collect();
    match usable.len() {
        0 if meant[0].hub => bail!("{} {} is a hub. Attach the devices behind it", meant[0].id(), meant[0].name),
        0 => Err(hinted(
            format!("{} {} is not in `usb.allow` of this VM", meant[0].id(), meant[0].name),
            "ask the user whether it may be added to the config. Never attach devices they are working with",
        )),
        1 => Ok(usable.remove(0)),
        _ => {
            let ports: Vec<&str> = usable.iter().map(|(d, _)| d.port.as_str()).collect();
            bail!("several devices match \"{wanted}\". Name the port: {}", ports.join(", "))
        }
    }
}

impl Vm {
    pub async fn usb_attach(self: &Arc<Self>, wanted: &str) -> Result<Attachment> {
        let allowed: Vec<UsbPattern> =
            self.config.usb.allow.iter().map(|p| UsbPattern::parse(p)).collect::<Result<_>>()?;
        let (device, pattern) = find(wanted, &allowed)?;
        let known = self.state().usb.iter().any(|a| a.address.is_some() && a.device == device);
        if known {
            bail!("{} {} is already in the VM", device.id(), device.name);
        }
        let address = new_address(&device);
        let target = address.clone();
        self.ask(move |b| b.usb_attach(&target)).await?;
        let attachment =
            Attachment { history: vec![device.id()], device, address: Some(address), pattern, gone_since: None };
        let mut state = self.state();
        state.usb.retain(|a| a.device.port != attachment.device.port);
        state.usb.push(attachment.clone());
        drop(state);
        self.usb_changed();
        Ok(attachment)
    }

    /// Takes devices back and reports whether Linux uses them again.
    pub async fn usb_detach(self: &Arc<Self>, wanted: Option<&str>) -> Result<Vec<String>> {
        let taken: Vec<Attachment> = {
            let mut state = self.state();
            let is_meant = |a: &Attachment| {
                wanted.is_none_or(|w| {
                    let w = w.to_lowercase();
                    a.device.id().starts_with(w.trim_end_matches(":*"))
                        || a.device.port == w
                        || a.device.name.to_lowercase().contains(&w)
                })
            };
            let (taken, kept) = std::mem::take(&mut state.usb).into_iter().partition(is_meant);
            state.usb = kept;
            taken
        };
        self.usb_changed();
        let mut lines = Vec::new();
        for attachment in taken {
            let what = format!("{} {}", attachment.device.id(), attachment.device.name);
            let Some(address) = attachment.address.clone() else {
                lines.push(format!("{what}: was not on the bus"));
                continue;
            };
            if let Err(e) = self.ask(move |b| b.usb_detach(&address)).await {
                lines.push(format!("{what}: could not be detached: {e:#}"));
                // It is still in the VM, and the next attempt has to know it.
                self.state().usb.push(attachment);
                self.usb_changed();
                continue;
            }
            lines.push(match back_on_linux(&attachment.device).await {
                Some(id) => format!("{what}: back on Linux as {id}"),
                None => format!("{what}: detached, but no Linux driver has taken it yet. Unplugging it once helps"),
            });
        }
        Ok(lines)
    }

    /// Tells a running capture which devices it is about.
    pub fn usb_changed(&self) {
        let state = self.state();
        let mut watched = self.watched.lock().unwrap_or_else(|e| e.into_inner());
        *watched = state.usb.iter().filter_map(|a| a.address.as_ref()).map(|a| (a.bus, a.device)).collect();
    }

    /// A device appeared on the host. Takes it if it is one that left the VM.
    pub async fn usb_arrived(self: &Arc<Self>, device: Device) {
        if !self.config.usb.follow_id_changes || device.hub {
            return;
        }
        let stale = {
            let mut state = self.state();
            // The same port first: the user may own two devices of one vendor.
            let mut candidates: Vec<&mut Attachment> = state
                .usb
                .iter_mut()
                .filter(|a| a.pattern.matches(device.vendor, device.product))
                .filter(|a| a.gone_since.is_some() || a.device.port == device.port)
                .collect();
            candidates.sort_by_key(|a| a.device.port != device.port);
            let Some(attachment) = candidates.into_iter().next() else { return };
            attachment.device = device.clone();
            attachment.gone_since = None;
            if attachment.history.last() != Some(&device.id()) {
                attachment.history.push(device.id());
            }
            attachment.address.take()
        };
        let begin = Instant::now();
        // The device file can take a moment to appear.
        for attempt in 0..8 {
            let address = new_address(&device);
            let target = address.clone();
            match self.ask(move |b| b.usb_attach(&target)).await {
                Ok(()) => {
                    let still_wanted = {
                        let mut state = self.state();
                        let attachment = state.usb.iter_mut().find(|a| a.device == device);
                        let wanted = attachment.map(|a| a.address = Some(address.clone())).is_some();
                        if wanted {
                            state.events.push(format!(
                                "{} came back as {} and was attached again after {} ms",
                                device.name,
                                device.id(),
                                begin.elapsed().as_millis()
                            ));
                        }
                        wanted
                    };
                    if !still_wanted {
                        // A tool detached it in the meantime.
                        let _ = self.ask(move |b| b.usb_detach(&address)).await;
                    }
                    break;
                }
                Err(e) if attempt == 7 => {
                    let mut state = self.state();
                    state.events.push(format!("{} could not be attached again: {e:#}", device.id()));
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(60 << attempt.min(4))).await,
            }
        }
        self.usb_changed();
        if let Some(stale) = stale {
            let _ = self.ask(move |b| b.usb_detach(&stale)).await;
        }
    }

    /// Some device left the bus. Marks the attachments that are no longer there.
    pub async fn usb_left(self: &Arc<Self>) {
        if let Ok(present) = devices() {
            self.usb_only(&present).await;
        }
    }

    async fn usb_only(self: &Arc<Self>, present: &[Device]) {
        let stale: Vec<UsbAddress> = {
            let mut state = self.state();
            state
                .usb
                .iter_mut()
                .filter(|a| a.gone_since.is_none())
                .filter(|a| !present.iter().any(|d| d.bus == a.device.bus && d.address == a.device.address))
                .filter_map(|a| {
                    a.gone_since = Some(Instant::now());
                    a.address.take()
                })
                .collect()
        };
        self.usb_changed();
        for address in stale {
            let _ = self.ask(move |b| b.usb_detach(&address)).await;
        }
    }
}

/// Waits until a driver has the device, under whatever ID it returned.
async fn back_on_linux(device: &Device) -> Option<String> {
    for _ in 0..25 {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let now = devices().unwrap_or_default().into_iter().find(|d| d.port == device.port);
        if let Some(now) = now.filter(Device::has_driver) {
            return Some(now.id());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Backend;
    use crate::testing::{Fake, vm};

    fn device(vendor: u16, product: u16, port: &str, address: u8) -> Device {
        Device { vendor, product, name: "Pad of Somebody".into(), bus: 250, address, port: port.into(), hub: false }
    }

    #[test]
    fn only_what_is_allowed_and_clear_is_chosen() {
        let hub = Device { hub: true, name: "A Hub".into(), ..device(0x1234, 9, "3-1", 2) };
        let all = [device(0x1234, 1, "3-1.1", 3), device(0x1234, 2, "3-1.2", 4), device(0xabcd, 1, "3-4", 5), hub];
        let allowed = [UsbPattern::parse("1234:*").unwrap()];
        let port = |wanted: &str| choose(&all, wanted, &allowed).map(|(d, _)| d.port).map_err(|e| format!("{e:#}"));
        assert_eq!(port("1234:0002").unwrap(), "3-1.2");
        assert_eq!(port("3-1.1").unwrap(), "3-1.1");
        assert!(port("1234").unwrap_err().contains("3-1.1, 3-1.2"));
        assert!(port("pad of").unwrap_err().contains("3-1.1, 3-1.2"));
        assert!(port("abcd:0001").unwrap_err().contains("usb.allow"));
        assert!(port("a hub").unwrap_err().contains("is a hub"));
        assert!(port("5555:*").unwrap_err().contains("no USB device"));
        assert!(choose(&all, "3-1.1", &[]).is_err());
    }

    #[tokio::test]
    async fn a_device_is_followed_when_it_changes_its_id() {
        let fake = Fake::running();
        let vm = vm("usb-follow", &fake, "usb = { allow = [\"1234:*\"] }");
        let old = device(0x1234, 1, "250-1", 7);
        let address = new_address(&old);
        fake.usb_attach(&address).unwrap();
        vm.state().usb.push(Attachment {
            history: vec![old.id()],
            device: old.clone(),
            address: Some(address),
            pattern: UsbPattern::parse("1234:*").unwrap(),
            gone_since: None,
        });
        vm.usb_only(&[old]).await;
        assert_eq!(fake.state().usb.len(), 1);

        // It restarts with other firmware. In between somebody else is plugged in.
        vm.usb_only(&[]).await;
        assert_eq!(fake.state().usb, []);
        vm.usb_arrived(device(0xabcd, 1, "250-1", 8)).await;
        assert_eq!(fake.state().usb, []);
        vm.usb_arrived(device(0x1234, 2, "250-1", 9)).await;
        assert_eq!(fake.state().usb.iter().map(|d| d.device).collect::<Vec<_>>(), [9]);

        // And back, so fast that the end of the old one is noticed last.
        vm.usb_arrived(device(0x1234, 1, "250-1", 10)).await;
        assert_eq!(fake.state().usb.iter().map(|d| d.device).collect::<Vec<_>>(), [10]);
        vm.usb_only(&[device(0x1234, 1, "250-1", 10)]).await;
        assert_eq!(fake.state().usb.len(), 1);
        assert_eq!(vm.state().usb[0].history, ["1234:0001", "1234:0002", "1234:0001"]);
        assert_eq!(*vm.watched.lock().unwrap(), HashSet::from([(250, 10)]));
    }
}

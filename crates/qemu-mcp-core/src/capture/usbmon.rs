//! USB traffic from the Linux kernel. `/dev/usbmon0` carries every device of the computer,
//! the user's keyboard too, so only packets of devices in the VM are ever written.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::reply::hinted;
use crate::usb::{Watched, devices};

const DEVICE: &str = "/dev/usbmon0";
const HEADER: usize = 64;
const MAX_DATA: usize = 256 * 1024;
/// LINKTYPE_USB_LINUX_MMAPPED: the kernel's header of 64 bytes, then the data.
const LINK_TYPE: u32 = 220;
/// `_IOW(0x92, 10, struct mon_bin_get)`
const GETX: libc::c_ulong = 0x4018_920a;
/// `_IO(0x92, 4)`
const RING_SIZE: libc::c_ulong = 0x9204;
/// How long packets of an unknown new device are kept in case it goes into the VM.
const DOUBT: Duration = Duration::from_secs(5);

#[repr(C)]
struct Get {
    header: *mut u8,
    data: *mut u8,
    size: usize,
}

fn open() -> Result<File> {
    File::open(DEVICE).map_err(|e| {
        hinted(
            format!("cannot read {DEVICE}: {e}"),
            "the user has to allow this once: load the module `usbmon` and install packaging/60-qemu-mcp-usbmon.rules \
             (see the README). Until then use kind=usb",
        )
    })
}

pub fn check() -> Result<()> {
    open().map(drop)
}

pub struct Recorder {
    stop: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<Result<u64>>>>,
}

impl Recorder {
    pub fn start(path: &Path, watched: Watched) -> Result<Self> {
        let monitor = open()?;
        let mut out = BufWriter::new(File::create(path).with_context(|| format!("cannot write {}", path.display()))?);
        out.write_all(&file_header())?;
        let stop = Arc::new(AtomicBool::new(false));
        let ending = stop.clone();
        let thread = std::thread::spawn(move || record(&monitor, out, &watched, &ending));
        Ok(Self { stop, thread: Mutex::new(Some(thread)) })
    }

    /// Returns the number of packets.
    pub fn finish(&self) -> Result<u64> {
        self.stop.store(true, Ordering::Release);
        match self.thread.lock().unwrap().take() {
            Some(thread) => thread.join().map_err(|_| anyhow::anyhow!("the recorder crashed"))?,
            None => Ok(0),
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

fn file_header() -> Vec<u8> {
    let mut header = Vec::with_capacity(24);
    header.extend(0xa1b2_c3d4u32.to_le_bytes());
    header.extend(2u16.to_le_bytes());
    header.extend(4u16.to_le_bytes());
    header.extend([0; 8]);
    header.extend(((HEADER + MAX_DATA) as u32).to_le_bytes());
    header.extend(LINK_TYPE.to_le_bytes());
    header
}

type Packet = Vec<u8>;

/// Decides what is written. New devices first appear on the bus and only then go into the
/// VM; their first packets are held back until that is known, or dropped.
struct Filter {
    /// Devices that were there and not in the VM: never recorded.
    others: HashSet<(u8, u8)>,
    held: HashMap<(u8, u8), (Instant, Vec<Packet>)>,
}

impl Filter {
    fn take(&mut self, key: (u8, u8), packet: Packet, watched: &HashSet<(u8, u8)>, now: Instant) -> Vec<Packet> {
        self.held.retain(|other, (since, _)| {
            let keep = watched.contains(other) || now.duration_since(*since) < DOUBT;
            if !keep {
                self.others.insert(*other);
            }
            keep
        });
        if watched.contains(&key) {
            self.others.remove(&key);
            let mut packets = self.held.remove(&key).map(|(_, p)| p).unwrap_or_default();
            packets.push(packet);
            return packets;
        }
        // Address 0 belongs to whatever is being plugged in, which could be anything.
        if key.1 != 0 && !self.others.contains(&key) {
            self.held.entry(key).or_insert_with(|| (now, Vec::new())).1.push(packet);
        }
        Vec::new()
    }
}

fn record(monitor: &File, mut out: BufWriter<File>, watched: &Watched, stop: &AtomicBool) -> Result<u64> {
    let fd = monitor.as_raw_fd();
    // SAFETY: plain ioctl on an open descriptor. A smaller buffer is no reason to fail.
    unsafe { libc::ioctl(fd, RING_SIZE, 1024 * 1024) };
    let mut filter = Filter {
        others: devices().unwrap_or_default().iter().map(|d| (d.bus, d.address)).collect(),
        held: HashMap::new(),
    };
    let mut header = [0u8; HEADER];
    let mut data = vec![0u8; MAX_DATA];
    let mut count = 0;
    while !stop.load(Ordering::Acquire) {
        let mut poll = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        // SAFETY: `poll` is one valid entry.
        if unsafe { libc::poll(&mut poll, 1, 200) } <= 0 {
            continue;
        }
        let mut get = Get { header: header.as_mut_ptr(), data: data.as_mut_ptr(), size: data.len() };
        // SAFETY: both buffers have the sizes that the kernel is told.
        if unsafe { libc::ioctl(fd, GETX, &mut get) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error).context("usbmon");
        }
        let word = |at: usize| u32::from_le_bytes(header[at..at + 4].try_into().unwrap());
        let key = (u16::from_le_bytes([header[12], header[13]]) as u8, header[11]);
        let captured = (word(36) as usize).min(MAX_DATA);
        let mut packet = Vec::with_capacity(16 + HEADER + captured);
        packet.extend(word(16).to_le_bytes());
        packet.extend(word(24).to_le_bytes());
        packet.extend(((HEADER + captured) as u32).to_le_bytes());
        packet.extend((HEADER as u32 + word(32)).to_le_bytes());
        packet.extend(header);
        packet.extend(&data[..captured]);
        let wanted = watched.lock().unwrap().clone();
        for packet in filter.take(key, packet, &wanted, Instant::now()) {
            out.write_all(&packet)?;
            count += 1;
        }
    }
    out.flush()?;
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_devices_of_the_vm_are_written() {
        let keyboard = (1, 4);
        let pad = (1, 9);
        let mut filter = Filter { others: HashSet::from([keyboard]), held: HashMap::new() };
        let none = HashSet::new();
        let with_pad = HashSet::from([pad]);
        let now = Instant::now();
        assert!(filter.take(keyboard, vec![1], &none, now).is_empty());
        assert!(filter.take(pad, vec![2], &none, now).is_empty());
        assert_eq!(filter.take(pad, vec![3], &with_pad, now), [vec![2], vec![3]]);
        assert!(filter.take(keyboard, vec![4], &with_pad, now).is_empty());
        // A stranger that never goes into the VM is forgotten.
        let stranger = (2, 5);
        assert!(filter.take(stranger, vec![5], &with_pad, now).is_empty());
        filter.take(keyboard, vec![6], &with_pad, now + DOUBT);
        assert!(filter.held.is_empty() && filter.others.contains(&stranger));
    }

    #[test]
    fn the_file_header_has_its_fixed_size() {
        assert_eq!(file_header().len(), 24);
        assert_eq!(size_of::<Get>(), 24);
    }
}

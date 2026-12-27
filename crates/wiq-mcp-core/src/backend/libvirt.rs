use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use image::RgbImage;
use serde_json::{Value, json};
use virt::connect::Connect;
use virt::domain::{Domain, DomainPausedReason, DomainRunningReason, DomainState, DomainStateReason};
use virt::enumutil::Enum;
use virt::error::ErrorNumber;
use virt::stream::Stream;
use virt::sys;

use super::media::{self, Medium};
use super::{
    Backend, ChannelIo, DISK_FAILED, Power, USB_ALIAS, UsbAddress, WATCHDOG, command_json, unwrap_return,
    wait_for_release,
};
use crate::reply::hinted;

/// What does not fit into the buffer of its socket (about 200 KB) libvirt sends to the guest agent
/// from the beginning again and again, and the agent then answers nobody.
const LONGEST_FOR_AGENT: usize = 160 * 1024;

pub struct Libvirt {
    uri: String,
    domain: String,
    connection: Mutex<Option<Connect>>,
}

#[derive(Debug, Clone)]
pub struct Checkpoint {
    pub name: String,
    pub created: i64,
    pub description: String,
    pub current: bool,
}

impl Libvirt {
    pub fn new(uri: &str, domain: &str) -> Self {
        static QUIET: Once = Once::new();
        // libvirt prints every error to stderr by default; they are all returned as well.
        QUIET.call_once(virt::error::clear_error_callback);
        Self { uri: uri.into(), domain: domain.into(), connection: Mutex::new(None) }
    }

    fn connect(&self) -> Result<Connect> {
        let mut slot = self.connection.lock().unwrap();
        if let Some(connection) = slot.as_ref()
            && connection.is_alive().unwrap_or(false)
        {
            return Ok(connection.clone());
        }
        *slot = None;
        let connection = self.connect_new()?;
        *slot = Some(connection.clone());
        Ok(connection)
    }

    fn connect_new(&self) -> Result<Connect> {
        Connect::open(Some(&self.uri)).map_err(|e| {
            hinted(
                format!("cannot reach libvirt at {}: {}", self.uri, e.message()),
                "check that libvirtd runs and that the user is in the `libvirt` group",
            )
        })
    }

    pub fn domain(&self) -> Result<Domain> {
        Ok(self.look_up()?.1)
    }

    /// The connection and the VM. That libvirt's daemon was restarted shows only when a call
    /// fails, so this first one is repeated over a new connection.
    fn look_up(&self) -> Result<(Connect, Domain)> {
        let mut connection = self.connect()?;
        let mut found = connection.lookup_domain_by_name(&self.domain);
        if found.is_err() && !connection.is_alive().unwrap_or(false) {
            connection = self.connect()?;
            found = connection.lookup_domain_by_name(&self.domain);
        }
        let domain = found.map_err(|e| anyhow!("no VM \"{}\" at {}: {}", self.domain, self.uri, e.message()))?;
        Ok((connection, domain))
    }

    /// Definition of the running VM, or the one for the next boot.
    pub fn xml(&self, next_boot: bool) -> Result<String> {
        let flags = if next_boot { sys::VIR_DOMAIN_XML_INACTIVE } else { 0 };
        self.domain()?.xml_desc(flags).map_err(plain)
    }

    /// Adds a device to the running VM and to its definition, so that a later boot has it too.
    pub fn attach_for_good(&self, xml: &str) -> Result<()> {
        let domain = self.domain()?;
        let live = if domain.is_active().map_err(plain)? { sys::VIR_DOMAIN_AFFECT_LIVE } else { 0 };
        domain.attach_device_flags(xml, live | sys::VIR_DOMAIN_AFFECT_CONFIG).map_err(plain)
    }

    pub fn attach_live(&self, xml: &str) -> Result<()> {
        self.domain()?.attach_device_flags(xml, sys::VIR_DOMAIN_AFFECT_LIVE).map_err(plain)
    }

    pub fn detach_live(&self, xml: &str) -> Result<()> {
        self.domain()?.detach_device_flags(xml, sys::VIR_DOMAIN_AFFECT_LIVE).map_err(plain)
    }

    /// Names of the virtio-serial ports in a definition.
    pub fn channels(&self, next_boot: bool) -> Result<Vec<String>> {
        let xml = self.xml(next_boot)?;
        let doc = roxmltree::Document::parse(&xml)?;
        Ok(doc
            .descendants()
            .filter(|n| n.has_tag_name("channel"))
            .filter_map(|n| n.children().find(|c| c.has_tag_name("target"))?.attribute("name"))
            .map(str::to_owned)
            .collect())
    }

    pub fn checkpoints(&self) -> Result<Vec<Checkpoint>> {
        let mut found = Vec::new();
        for snapshot in self.domain()?.list_all_snapshots(0).map_err(plain)? {
            let xml = snapshot.xml_desc(0).map_err(plain)?;
            let doc = roxmltree::Document::parse(&xml)?;
            let text = |tag| {
                doc.root_element().children().find(|n| n.has_tag_name(tag)).and_then(|n| n.text()).unwrap_or_default()
            };
            found.push(Checkpoint {
                name: snapshot.name().map_err(plain)?,
                created: text("creationTime").parse().unwrap_or(0),
                description: text("description").to_owned(),
                current: snapshot.is_current(0).unwrap_or(false),
            });
        }
        found.sort_by_key(|c| c.created);
        Ok(found)
    }

    /// Snapshot with disk and memory in files of their own. This also works for UEFI guests
    /// whose variables are raw, which libvirt refuses to snapshot internally.
    pub fn checkpoint_create(&self, name: &str, description: &str) -> Result<()> {
        let domain = self.domain()?;
        if !domain.is_active().map_err(plain)? {
            return Err(hinted(
                "the VM is off, and a checkpoint holds the memory of a running one",
                "call vm_start first",
            ));
        }
        if self.checkpoints()?.iter().any(|c| c.name == name) {
            bail!("there is already a checkpoint \"{name}\". Take another name, or delete that one first");
        }
        let xml = checkpoint_xml(&domain.xml_desc(0).map_err(plain)?, name, description)?;
        domain.create_snapshot_xml(&xml, sys::VIR_DOMAIN_SNAPSHOT_CREATE_ATOMIC).map_err(plain)?;
        Ok(())
    }

    /// Returns what the user should know although it worked.
    pub fn checkpoint_restore(&self, name: &str) -> Result<Vec<String>> {
        let domain = self.domain()?;
        let find = || Domain::lookup_snapshot_by_name(&domain, name, 0).map_err(plain);
        let definition = || find()?.xml_desc(sys::VIR_DOMAIN_SNAPSHOT_XML_SECURE).map_err(plain);
        let redefine = |xml: &str| {
            domain.create_snapshot_xml(xml, sys::VIR_DOMAIN_SNAPSHOT_CREATE_REDEFINE).map(drop).map_err(plain)
        };
        let (without, media) = media::take_out(&definition()?)?;
        if !media.is_empty() {
            redefine(&without).context("taking the CDs out for the restore")?;
        }
        let result = find()?.revert(sys::VIR_DOMAIN_SNAPSHOT_REVERT_RUNNING).map_err(plain);
        let mut notes = Vec::new();
        if !media.is_empty() {
            let back = definition().and_then(|xml| redefine(&media::put_back(&xml, &media)?));
            if let Err(e) = back {
                notes.push(format!("The checkpoint has forgotten which CDs were inserted: {e:#}"));
            }
        }
        result?;
        for medium in &media {
            if let Err(e) = self.insert(&domain, medium) {
                notes.push(format!("The drive {} is empty now: {e:#}", medium.target));
            }
        }
        Ok(notes)
    }

    fn insert(&self, domain: &Domain, medium: &Medium) -> Result<()> {
        let alias = media::alias(&self.xml(false)?, &medium.target)?.context("the VM has no such drive")?;
        // libvirt does not look at the trays when a VM continues from saved memory, and then does not open them.
        self.monitor("blockdev-open-tray", json!({ "id": alias, "force": true }))?;
        std::thread::sleep(Duration::from_millis(300));
        let flags = sys::VIR_DOMAIN_AFFECT_LIVE | sys::VIR_DOMAIN_DEVICE_MODIFY_FORCE;
        domain.update_device_flags(&medium.disk, flags).map_err(plain)?;
        self.monitor("blockdev-close-tray", json!({ "id": alias }))?;
        Ok(())
    }

    pub fn checkpoint_delete(&self, name: &str) -> Result<()> {
        let domain = self.domain()?;
        let checkpoint = Domain::lookup_snapshot_by_name(&domain, name, 0).map_err(plain)?;
        checkpoint.delete(0).map_err(plain).map_err(|e| match checkpoint.num_children(0) {
            Ok(later @ 1..) => hinted(
                format!("{name} cannot be deleted, {later} later checkpoint(s) build on it: {e:#}"),
                "delete the later ones first. The VM has not changed",
            ),
            _ => e,
        })
    }

    /// When the process of the VM began, in ms: libvirt writes this file at that moment.
    fn began(&self) -> Option<u128> {
        let folder = match self.uri.split('?').next()? {
            "qemu:///system" => PathBuf::from("/run/libvirt/qemu"),
            "qemu:///session" => dirs::runtime_dir()?.join("libvirt/qemu/run"),
            _ => return None,
        };
        let file = std::fs::metadata(folder.join(format!("{}.pid", self.domain))).ok()?;
        Some(file.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_millis())
    }

    /// How far a save has come: bytes done and in total.
    pub fn save_progress(&self) -> Option<(u64, u64)> {
        let stats = self.domain().ok()?.job_info().ok()?;
        Some((stats.data_processed?, stats.data_total?)).filter(|(_, total)| *total > 0)
    }
}

impl Backend for Libvirt {
    fn libvirt(&self) -> Option<&Libvirt> {
        Some(self)
    }

    fn power(&self) -> Result<Power> {
        let domain = self.domain()?;
        let (state, _) = domain.state().map_err(plain)?;
        Ok(match state {
            Enum::Known(DomainState::Running | DomainState::Blocked) => Power::Running,
            Enum::Known(DomainState::Paused) => Power::Paused,
            Enum::Known(DomainState::Shutoff) => Power::Off { saved: domain.has_managed_save(0).map_err(plain)? },
            Enum::Known(DomainState::Shutdown) => Power::Other("shutting down".into()),
            Enum::Known(DomainState::Crashed) => Power::Other("crashed".into()),
            Enum::Known(DomainState::PMSuspended) => Power::Other("asleep".into()),
            // This is how the crate returns a call that failed.
            Enum::Unknown(u32::MAX) => bail!("libvirt did not say in which state {} is", self.domain),
            other => Power::Other(format!("in the state {other:?}")),
        })
    }

    /// The number alone is not enough: libvirtd counts from 1 again after each restart, and
    /// on Arch it ends after two minutes without a client.
    fn run_id(&self) -> Result<Option<String>> {
        let Some(id) = self.domain()?.id() else { return Ok(None) };
        Ok(Some(match self.began() {
            Some(began) => format!("{id}@{began}"),
            None => id.to_string(),
        }))
    }

    fn memory_bytes(&self) -> Result<Option<u64>> {
        Ok(Some(self.domain()?.max_memory().map_err(plain)? * 1024))
    }

    fn start(&self) -> Result<()> {
        self.domain()?.create().map_err(plain)
    }

    fn save(&self) -> Result<()> {
        // A connection of its own: saving takes long, and others still want to ask for the state.
        let connection = self.connect_new()?;
        let domain = connection.lookup_domain_by_name(&self.domain).map_err(plain)?;
        domain.managed_save(sys::VIR_DOMAIN_SAVE_RUNNING).map_err(plain)
    }

    fn pause(&self, on: bool) -> Result<()> {
        let domain = self.domain()?;
        if on { domain.suspend() } else { domain.resume() }.map_err(plain)
    }

    fn shutdown(&self) -> Result<()> {
        self.domain()?.shutdown().map_err(plain)
    }

    fn power_off(&self) -> Result<()> {
        self.domain()?.destroy().map_err(plain)
    }

    fn discard_saved_state(&self) -> Result<()> {
        self.domain()?.managed_save_remove(0).map_err(plain)
    }

    fn screenshot(&self) -> Result<RgbImage> {
        let (connection, domain) = self.look_up()?;
        let stream = Stream::new(&connection, 0).map_err(plain)?;
        domain.screenshot(&stream, 0, 0).map_err(plain)?;
        let mut picture = Vec::new();
        let mut buffer = vec![0; 256 * 1024];
        loop {
            match stream.recv(&mut buffer).map_err(plain)? {
                0 => break,
                n => picture.extend_from_slice(&buffer[..n as usize]),
            }
        }
        let _ = stream.finish();
        Ok(image::load_from_memory(&picture).context("unreadable screenshot")?.into_rgb8())
    }

    fn keys(&self, codes: &[u16], hold_ms: u32) -> Result<()> {
        let mut list: Vec<u32> = codes.iter().map(|&c| c.into()).collect();
        self.domain()?
            .send_key(sys::VIR_KEYCODE_SET_LINUX, hold_ms, list.as_mut_ptr(), list.len() as i32, 0)
            .map_err(plain)?;
        wait_for_release(codes, hold_ms);
        Ok(())
    }

    fn monitor(&self, command: &str, arguments: Value) -> Result<Value> {
        let text = self.domain()?.qemu_monitor_command(&command_json(command, arguments), 0).map_err(plain)?;
        unwrap_return(command, &text)
    }

    fn agent(&self, command: &str, arguments: Value, timeout_s: i32) -> Result<Value> {
        let text = command_json(command, arguments);
        if text.len() > LONGEST_FOR_AGENT {
            return Err(hinted(
                format!("{} KB are too long for one command to the guest agent", text.len() / 1024),
                "write a long script into a file with file_write, and run that file",
            ));
        }
        let answer = self.domain()?.qemu_agent_command(&text, timeout_s, 0).map_err(|e| match e.code() {
            // What the agent itself says stands at the end.
            Enum::Known(ErrorNumber::AgentCommandFailed) => {
                anyhow!("{}", e.message().split_once("': ").map_or(e.message(), |(_, own)| own))
            }
            _ => anyhow!("the guest agent does not answer: {}", e.message()),
        })?;
        unwrap_return(command, &answer)
    }

    fn open_channel(&self, name: &str) -> Result<ChannelIo> {
        let connection = self.connect_new()?;
        let domain = connection.lookup_domain_by_name(&self.domain).map_err(plain)?;
        let stream = Stream::new(&connection, 0).map_err(plain)?;
        domain.open_channel(Some(name), &stream, sys::VIR_DOMAIN_CHANNEL_FORCE).map_err(plain)?;
        let shared = Arc::new(Shared { stream: SyncStream(stream), _connection: connection });
        let closing = shared.clone();
        Ok(ChannelIo {
            reader: Box::new(StreamIo(shared.clone())),
            writer: Box::new(StreamIo(shared)),
            // libvirtd stops reading from a client whose data nobody takes, and then does not
            // see this either. The next open_channel, or the end of the VM, frees it.
            close: Box::new(move || {
                // SAFETY: the stream lives as long as `closing`.
                unsafe { sys::virStreamAbort(closing.stream.0.as_ptr()) };
            }),
        })
    }

    fn usb_attach(&self, device: &UsbAddress) -> Result<()> {
        self.attach_live(&usb_xml(device))
    }

    fn usb_detach(&self, device: &UsbAddress) -> Result<()> {
        self.detach_live(&usb_xml(device))
    }

    fn usb_attached(&self) -> Result<Vec<UsbAddress>> {
        ours_among(&self.xml(false)?)
    }

    fn drop_outdated_state(&self) -> Result<bool> {
        let domain = self.domain()?;
        // In this order. A VM that runs after its state was seen has gone on since; one that is
        // saved just now is paused.
        if !domain.has_managed_save(0).map_err(plain)? || self.power()? != Power::Running {
            return Ok(false);
        }
        domain.managed_save_remove(0).map_err(plain)?;
        Ok(true)
    }

    fn why_paused(&self) -> Option<String> {
        let (_, reason) = self.domain().ok()?.state().ok()?;
        let Enum::Known(DomainStateReason::Paused(Enum::Known(reason))) = reason else { return None };
        match reason {
            DomainPausedReason::IOError => Some(DISK_FAILED.into()),
            DomainPausedReason::Watchdog => Some(WATCHDOG.into()),
            _ => None,
        }
    }

    fn has_booted(&self) -> Result<bool> {
        // libvirt's fake driver calls every start a boot.
        if self.uri.starts_with("test:") {
            return Ok(false);
        }
        let (_, reason) = self.domain()?.state().map_err(plain)?;
        Ok(matches!(reason, Enum::Known(DomainStateReason::Running(Enum::Known(DomainRunningReason::Booted)))))
    }

    fn set_network(&self, on: bool) -> Result<()> {
        let xml = self.xml(false)?;
        let doc = roxmltree::Document::parse(&xml)?;
        let mut found = false;
        for interface in doc.descendants().filter(|n| n.has_tag_name("interface")) {
            let state = if on { "up" } else { "down" };
            let mut text = xml[interface.range()].to_owned();
            match interface.children().find(|c| c.has_tag_name("link")) {
                Some(link) => {
                    let start = link.range().start - interface.range().start;
                    let end = link.range().end - interface.range().start;
                    text.replace_range(start..end, &format!("<link state='{state}'/>"));
                }
                None => {
                    let end = text.rfind("</interface>").context("unexpected definition of the network card")?;
                    text.insert_str(end, &format!("<link state='{state}'/>"));
                }
            }
            self.domain()?.update_device_flags(&text, sys::VIR_DOMAIN_AFFECT_LIVE).map_err(plain)?;
            found = true;
        }
        if !found {
            bail!("the VM has no network card");
        }
        Ok(())
    }

    fn addresses(&self) -> Result<Vec<String>> {
        let domain = self.domain()?;
        for source in [
            sys::VIR_DOMAIN_INTERFACE_ADDRESSES_SRC_LEASE,
            sys::VIR_DOMAIN_INTERFACE_ADDRESSES_SRC_AGENT,
            sys::VIR_DOMAIN_INTERFACE_ADDRESSES_SRC_ARP,
        ] {
            let found: Vec<String> = domain
                .interface_addresses(source, 0)
                .unwrap_or_default()
                .into_iter()
                .flat_map(|i| i.addrs)
                .map(|a| a.addr)
                .filter(|a| !a.starts_with("127.") && !a.starts_with("fe80") && a != "::1")
                .collect();
            if !found.is_empty() {
                return Ok(found);
            }
        }
        Ok(Vec::new())
    }
}

/// A new file beside each disk that the VM writes to, and one for its memory. Refuses what
/// libvirt could put into a checkpoint but not restore.
fn checkpoint_xml(vm: &str, name: &str, description: &str) -> Result<String> {
    let doc = roxmltree::Document::parse(vm)?;
    let mut disks = String::new();
    let (mut old, mut new) = (Vec::new(), Vec::new());
    let mut memory = None;
    for disk in doc.descendants().filter(|n| n.has_tag_name("disk")) {
        let child = |tag| disk.children().find(|c| c.has_tag_name(tag));
        let Some(target) = child("target").and_then(|t| t.attribute("dev")) else { continue };
        if disk.attribute("type") != Some("file") {
            bail!("disk {target} is not a file. Checkpoints need file-based disks");
        }
        let is_disk = disk.attribute("device").unwrap_or("disk") == "disk";
        let file = child("source").and_then(|s| s.attribute("file")).map(Path::new).filter(|_| is_disk);
        let Some(file) = file else {
            disks += &format!("<disk name='{target}' snapshot='no'/>");
            continue;
        };
        // The files of a restore are called like the old ones, with a number as the ending.
        if old.contains(&file.with_extension("")) {
            bail!(
                "{} has the same name as another disk up to its ending. Checkpoints need to rename it",
                file.display()
            );
        }
        old.push(file.with_extension(""));
        if child("readonly").is_some() {
            disks += &format!("<disk name='{target}' snapshot='no'/>");
            continue;
        }
        let stem = file.file_name().unwrap_or_default().to_string_lossy();
        let stem = stem.split('.').next().unwrap_or("disk");
        let beside = |stem: &str, ending: &str| file.with_file_name(format!("{stem}.{name}.{ending}"));
        let mut place = beside(stem, "qcow2");
        if new.contains(&place) {
            place = beside(&format!("{stem}-{target}"), "qcow2");
        }
        memory.get_or_insert_with(|| beside(stem, "mem"));
        disks += &format!(
            "<disk name='{target}' snapshot='external'><source file='{}'/></disk>",
            escape(&place.to_string_lossy())
        );
        new.push(place);
    }
    let memory = memory.context("the VM has no disk that could be saved")?;
    Ok(format!(
        "<domainsnapshot><name>{}</name><description>{}</description>\
         <memory snapshot='external' file='{}'/><disks>{disks}</disks></domainsnapshot>",
        escape(name),
        escape(description),
        escape(&memory.to_string_lossy())
    ))
}

/// The USB devices in a definition that this program has attached.
fn ours_among(xml: &str) -> Result<Vec<UsbAddress>> {
    let doc = roxmltree::Document::parse(xml)?;
    let devices = doc.descendants().filter(|n| n.has_tag_name("hostdev")).filter_map(|device| {
        let alias = device.children().find(|c| c.has_tag_name("alias"))?.attribute("name")?;
        let address = device.descendants().find(|c| c.has_tag_name("address") && c.has_attribute("device"))?;
        let number = |key| address.attribute(key)?.parse().ok();
        let found = UsbAddress { bus: number("bus")?, device: number("device")?, alias: alias.to_owned() };
        alias.starts_with(USB_ALIAS).then_some(found)
    });
    Ok(devices.collect())
}

fn usb_xml(device: &UsbAddress) -> String {
    format!(
        "<hostdev mode='subsystem' type='usb'><source><address bus='{}' device='{}'/></source>\
         <alias name='{}'/></hostdev>",
        device.bus,
        device.device,
        escape(&device.alias)
    )
}

pub fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('\'', "&apos;").replace('"', "&quot;")
}

fn plain(error: virt::error::Error) -> anyhow::Error {
    anyhow!("{}", error.message())
}

/// libvirt streams may be used from several threads; the crate only does not say so.
struct SyncStream(Stream);
// SAFETY: virStream is reference counted and locked by the connection it belongs to.
unsafe impl Send for SyncStream {}
unsafe impl Sync for SyncStream {}

struct Shared {
    stream: SyncStream,
    _connection: Connect,
}

struct StreamIo(Arc<Shared>);

impl Read for StreamIo {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self.0.stream.0.recv(buffer) {
            Ok(n) if n >= 0 => Ok(n as usize),
            Ok(_) => Err(io::ErrorKind::WouldBlock.into()),
            Err(e) => Err(io::Error::other(e.message().to_owned())),
        }
    }
}

impl Write for StreamIo {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self.0.stream.0.send(bytes) {
            Ok(n) if n >= 0 => Ok(n as usize),
            Ok(_) => Err(io::ErrorKind::WouldBlock.into()),
            Err(e) => Err(io::Error::other(e.message().to_owned())),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The state of libvirt's fake driver lives as long as the connection.
    #[test]
    fn lifecycle_on_the_fake_driver() {
        let vm = Libvirt::new("test:///default", "test");
        assert_eq!(vm.power().unwrap(), Power::Running);
        vm.pause(true).unwrap();
        assert_eq!(vm.power().unwrap(), Power::Paused);
        vm.pause(false).unwrap();
        vm.domain().unwrap().managed_save(0).unwrap();
        assert_eq!(vm.power().unwrap(), Power::Off { saved: true });
        vm.start().unwrap();
        assert_eq!(vm.power().unwrap(), Power::Running);
        assert!(!vm.domain().unwrap().has_managed_save(0).unwrap());
        assert!(vm.screenshot().unwrap().width() > 0);
        vm.keys(&[125, 19], 50).unwrap();
    }

    #[test]
    fn only_devices_of_this_program_are_found() {
        let mine = UsbAddress { bus: 3, device: 12, alias: format!("{USB_ALIAS}77-0") };
        // What libvirt makes of an attachment: the place in the VM is an address as well.
        let shown = usb_xml(&mine).replace("</hostdev>", "<address type='usb' bus='0' port='2'/></hostdev>");
        let other =
            "<hostdev type='usb'><source><address bus='1' device='4'/></source><alias name='hostdev0'/></hostdev>";
        let xml = format!("<domain><devices>{other}{shown}</devices></domain>");
        assert_eq!(ours_among(&xml).unwrap(), [mine]);
    }

    #[test]
    fn a_checkpoint_has_one_file_for_each_disk() {
        let disk = |target: &str, file: &str, more: &str| {
            let file = escape(file);
            format!("<disk type='file' device='disk'><source file='{file}'/><target dev='{target}'/>{more}</disk>")
        };
        let cd = "<disk type='file' device='cdrom'><source file='/iso/a.iso'/><target dev='sdz'/><readonly/></disk>";
        let empty = "<disk type='file' device='cdrom'><target dev='sdy'/><readonly/></disk>";
        let make = |disks: &[&str]| checkpoint_xml(&format!("<domain>{}</domain>", disks.concat()), "x", "a < b");
        let (a, b) = (disk("sda", "/vm/win's.qcow2", ""), disk("sdb", "/vm/win's.data.qcow2", ""));
        let fixed = disk("sdc", "/vm/fixed.img", "<readonly/>");
        let xml = make(&[&a, cd, &b, empty, &fixed]).unwrap();
        for part in [
            "<description>a &lt; b</description><memory snapshot='external' file='/vm/win&apos;s.x.mem'/>",
            "<disk name='sda' snapshot='external'><source file='/vm/win&apos;s.x.qcow2'/></disk>",
            "<disk name='sdb' snapshot='external'><source file='/vm/win&apos;s-sdb.x.qcow2'/></disk>",
            "<disk name='sdc' snapshot='no'/>",
            "<disk name='sdy' snapshot='no'/>",
            "<disk name='sdz' snapshot='no'/>",
        ] {
            assert!(xml.contains(part), "{part} is not in {xml}");
        }
        assert!(make(&[&a, &disk("sdb", "/vm/win's.raw", "")]).is_err());
        assert!(
            make(&[&a, "<disk type='block' device='disk'><source dev='/dev/x'/><target dev='sdb'/></disk>"]).is_err()
        );
        assert!(make(&[cd, &fixed]).is_err());
    }

    #[test]
    fn names_are_escaped() {
        assert_eq!(escape("a'b<c>&"), "a&apos;b&lt;c&gt;&amp;");
    }
}

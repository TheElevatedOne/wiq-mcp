//! Looks for everything that has to be in place and names the step that is missing.

use std::sync::Arc;

use qemu_mcp_proto::{Info, PORT_NAME};

use crate::capture::check_usbmon;
use crate::config::{BackendKind, Channel, expand};
use crate::reply::human_size;
use crate::vm::{Vm, available_ram};

struct Findings(Vec<String>);

impl Findings {
    fn check(&mut self, good: bool, what: impl Into<String>, otherwise: impl Into<String>) {
        let what = what.into();
        self.0.push(if good { format!("ok       {what}") } else { format!("MISSING  {what}: {}", otherwise.into()) });
    }

    fn note(&mut self, text: impl Into<String>) {
        self.0.push(format!("note     {}", text.into()));
    }
}

pub async fn run(vm: &Arc<Vm>) -> String {
    let mut found = Findings(Vec::new());
    let config = &vm.config;
    let power = match vm.ask(|b| b.power()).await {
        Ok(power) => {
            found.check(true, format!("{} is reachable: {power}", vm.name), "");
            power
        }
        Err(e) => {
            found.check(false, format!("{} is reachable", vm.name), format!("{e:#}"));
            return found.0.join("\n");
        }
    };
    if let Ok(Some(needed)) = vm.ask(|b| b.memory_bytes()).await {
        let free = available_ram().unwrap_or(0);
        let reserve = (vm.global.defaults.min_free_ram_gb * (1u64 << 30) as f64) as u64;
        found.check(
            power.is_on() || free >= needed + reserve,
            format!("RAM: the VM needs {}, {} are available", human_size(needed), human_size(free)),
            format!("{} have to stay free as well, so it would not start now", human_size(reserve)),
        );
    }
    if config.channel() == Channel::Helper {
        let program = vm.helper_program();
        found.check(
            program.is_some(),
            "qemu-mcp-guest.exe on this computer",
            "build it with `make guest`, or set defaults.guest_helper",
        );
    }
    let uses_agent = matches!(config.channel(), Channel::Helper | Channel::Agent);
    if config.backend == BackendKind::Libvirt && uses_agent {
        let ports = vm.ask(|b| {
            let Some(vm) = b.libvirt() else { return Ok(Vec::new()) };
            vm.channels(true)
        });
        let ports = ports.await.unwrap_or_default();
        let setup = format!("run `qemu-mcp setup {}`", vm.name);
        let has = |port: &str| ports.iter().any(|p| p == port);
        found.check(has("org.qemu.guest_agent.0"), "channel of the guest agent", setup.clone());
        if config.channel() == Channel::Helper {
            found.check(has(PORT_NAME), "channel of the helper", setup);
        }
    }
    if config.channel() == Channel::Ssh {
        let key = expand(config.guest.key.as_deref().unwrap_or_default());
        let make = format!("create one with ssh-keygen -t ed25519 -f {} and add it to the guest", key.display());
        found.check(key.is_file(), "SSH key", make);
    }
    if power.is_on() {
        let silent = match config.channel() {
            Channel::Ssh => vm.guest.ssh().check().await.err().map(|e| format!("{e:#}")),
            _ => (!vm.guest.ready().await).then(|| "take a screenshot to see why".to_owned()),
        };
        found.check(silent.is_none(), "the guest answers", silent.unwrap_or_default());
        if uses_agent {
            found.check(vm.guest.agent().ping().await, "guest agent answers", "commands cannot run as SYSTEM");
        }
        if config.channel() == Channel::Helper
            && let Ok(info) = vm.guest.info().await
        {
            let Info { version, os, user, elevated, screen, .. } = info;
            found.note(format!("helper {version} on {os}, user {user}, screen {}x{}", screen.0, screen.1));
            found.check(elevated, "the helper runs as administrator", "it cannot operate windows of admin programs");
        }
    } else {
        found.note("the VM is off, so nothing inside of it was checked");
    }
    for pattern in &config.usb.allow {
        found.note(format!("USB {pattern} may be attached"));
    }
    match check_usbmon() {
        Ok(()) => found.check(true, "usbmon can be read (capture kind usb_host)", ""),
        Err(_) => {
            found.note("usbmon cannot be read, so capture kind usb_host does not work. It is optional; see the README")
        }
    }
    if config.backend == BackendKind::Libvirt && config.uri() == "qemu:///system" && !guests_are_saved_at_shutdown() {
        found.note(
            "if this computer is shut down while the VM runs, the VM loses its power. libvirt-guests.service would save \
             it; see the known limits in the README",
        );
    }
    let hooks = &vm.global.hooks;
    for (name, hook) in [
        ("before_start", &hooks.before_start),
        ("after_start", &hooks.after_start),
        ("renew", &hooks.renew),
        ("after_save", &hooks.after_save),
    ] {
        let Some(hook) = hook else { continue };
        // Variables may stand in front of the program.
        let program = hook.split_whitespace().find(|w| !w.contains('=')).unwrap_or_default();
        let exists = !program.contains('/') || expand(program).is_file();
        found.check(exists, format!("hook {name}"), format!("{program} does not exist"));
    }
    found.0.join("\n")
}

/// Whether systemd starts the service of libvirt that takes care of running VMs at a shutdown.
fn guests_are_saved_at_shutdown() -> bool {
    let Ok(targets) = std::fs::read_dir("/etc/systemd/system") else { return false };
    targets.flatten().any(|target| {
        let is_wanted_by = target.file_name().to_string_lossy().ends_with(".wants");
        is_wanted_by && target.path().join("libvirt-guests.service").symlink_metadata().is_ok()
    })
}

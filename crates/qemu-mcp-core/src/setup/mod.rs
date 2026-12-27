//! Prepares a Windows guest without a hand of the user: a small disk with the helper and a
//! script goes in, one short command is typed, and the answers of agent and helper prove
//! that it worked.

use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use fatfs::{FileSystem, FormatVolumeOptions, FsOptions, format_volume};
use qemu_mcp_proto::{GUEST_DIR, PORT_NAME};

use crate::backend::{Libvirt, on};
use crate::config::{BackendKind, Channel, Os};
use crate::guest::{Script, tail};
use crate::reply::{Reply, hinted};
use crate::screen::difference;
use crate::tools::Context;
use crate::tools::files::decode;
use crate::tools::screen::{grab, look, type_on_host};
use crate::vm::Vm;

const SCRIPT: &str = include_str!("setup.ps1");
const INVENTORY: &str = include_str!("inventory.ps1");
const AGENT_PORT: &str = "org.qemu.guest_agent.0";
const SCRIPT_NAME: &str = "qmcp.ps1";

pub async fn run(cx: &Context, vm: &Arc<Vm>) -> Result<Reply> {
    if vm.config.os != Os::Windows
        || vm.config.channel() != Channel::Helper
        || vm.config.backend != BackendKind::Libvirt
    {
        return Err(hinted(
            "setup prepares Windows guests of libvirt for the helper",
            "a Linux guest needs qemu-guest-agent from its package manager and a channel, or SSH",
        ));
    }
    let helper = vm.helper_program().ok_or_else(|| {
        hinted(
            "qemu-mcp-guest.exe was not found on this computer",
            "build it with `make guest`, or set defaults.guest_helper",
        )
    })?;
    let was_in_use = vm.state().ours.is_some();
    // What the session has said about its work stays.
    let purpose = if vm.state().holder.is_some() { "" } else { "setting the guest up" };
    let mut lines = vm.start(&cx.session, purpose, &cx.progress).await?;

    for port in add_channels(vm).await? {
        lines.push(format!("Added the channel {port} to the VM."));
    }
    if vm.guest.ready().await && vm.guest.agent().ping().await {
        vm.update_helper().await?;
        cx.progress("Checking the settings of the guest");
        vm.guest.run(Script::powershell(SCRIPT), Duration::from_secs(300)).await?;
        lines.push("Helper and guest agent already answered. Their settings are up to date.".into());
    } else {
        cx.progress("Preparing the setup disk");
        let image = crate::data_dir().join("setup").join(format!("{}.img", vm.name));
        write_image(&image, &helper)?;
        let disk = disk_xml(&image);
        let xml = disk.clone();
        on(&vm.backend, move |b| lib(b)?.attach_live(&xml)).await.context("attaching the setup disk")?;
        let result = install(cx, vm).await;
        let removed = on(&vm.backend, move |b| lib(b)?.detach_live(&disk)).await;
        if let Err(e) = result {
            let reply = Reply::failure(&e).and_text(lines.join("\n"));
            return look(cx, vm, reply).await;
        }
        match removed {
            Ok(()) => drop(std::fs::remove_file(&image)),
            Err(e) => lines.push(format!("The setup disk is still attached: {e:#}")),
        }
        lines.push("Drivers, guest agent and helper are installed.".into());
    }
    match script_log(cx, vm).await {
        Ok(path) => lines.push(format!("Log of the setup script: {}", path.display())),
        Err(e) => lines.push(format!("The setup script may not have ended: {e:#}")),
    }
    if !vm.guest.agent().ping().await {
        lines.push(
            "The guest agent does not answer, so commands cannot run as SYSTEM. A restart of the guest may help."
                .into(),
        );
    }
    let _ = vm.guest.sync_clock().await;
    cx.progress("Writing the inventory");
    match inventory(vm).await {
        Ok(path) => lines.push(format!("Inventory: {}", path.display())),
        Err(e) => lines.push(format!("No inventory: {e:#}")),
    }
    if was_in_use {
        lines.push(format!("{} keeps running, because it was in use before.", vm.name));
    } else {
        lines.extend(vm.save(&cx.session, &cx.progress).await?);
    }
    Ok(Reply::text(lines.join("\n")))
}

fn lib(backend: &dyn crate::backend::Backend) -> Result<&Libvirt> {
    backend.libvirt().context("this needs libvirt")
}

/// Adds the channels to the running VM and its definition, so that the next saved state
/// and the next boot both have them.
async fn add_channels(vm: &Arc<Vm>) -> Result<Vec<&'static str>> {
    on(&vm.backend, |b| {
        let vm = lib(b)?;
        let (now, later) = (vm.channels(false)?, vm.channels(true)?);
        let mut added = Vec::new();
        for port in [AGENT_PORT, PORT_NAME] {
            let is_in = |list: &[String]| list.iter().any(|name| name == port);
            let xml = format!("<channel type='unix'><target type='virtio' name='{port}'/></channel>");
            match (is_in(&now), is_in(&later)) {
                (true, true) => continue,
                (false, false) => vm.attach_for_good(&xml)?,
                (false, true) => vm.attach_live(&xml)?,
                (true, false) => {
                    bail!("{port} exists in the running VM but not in its definition. Add it there by hand")
                }
            }
            added.push(port);
        }
        Ok(added)
    })
    .await
}

async fn install(cx: &Context, vm: &Arc<Vm>) -> Result<()> {
    // Windows needs a moment to give the disk a letter.
    tokio::time::sleep(Duration::from_secs(8)).await;
    let keys = |codes: &'static [u16]| on(&vm.backend, move |b| b.keys(codes, 80));
    let pause = |ms| tokio::time::sleep(Duration::from_millis(ms));
    // Escape closes an open menu, then Win+R.
    keys(&[1]).await?;
    pause(400).await;
    keys(&[125, 19]).await?;
    pause(1500).await;
    let command = format!(
        "powershell -ep bypass -c \"gdr -PS FileSystem|%{{$_.Root+'{SCRIPT_NAME}'}}|?{{Test-Path $_}}|%{{& $_}}\""
    );
    type_on_host(vm, &command).await?;
    pause(300).await;
    let before = grab(vm).await?;
    keys(&[28]).await?;

    cx.progress("Confirming the admin prompt");
    let mut confirmed = false;
    let begin = Instant::now();
    let limit = Duration::from_secs(420);
    loop {
        pause(2000).await;
        if vm.guest.ready().await {
            return Ok(());
        }
        let waited = begin.elapsed();
        if !confirmed && waited > Duration::from_secs(6) {
            // The prompt covers or dims the whole screen. Alt+Y means yes.
            let now = grab(vm).await?;
            if difference(&before, &now) > 0.3 || waited > Duration::from_secs(25) {
                keys(&[56, 21]).await?;
                confirmed = true;
            }
        }
        if waited > limit {
            return Err(hinted(
                format!("the helper does not answer after {} s", limit.as_secs()),
                format!("look at the screenshot below. If the script ran, its log is {GUEST_DIR}\\setup.log"),
            ));
        }
        cx.progress(format!("Installing in the guest, {} s", waited.as_secs()));
    }
}

fn disk_xml(image: &Path) -> String {
    format!(
        "<disk type='file' device='disk'><driver name='qemu' type='raw'/><source file='{}'/>\
         <target dev='sdz' bus='usb' removable='on'/><readonly/></disk>",
        crate::backend::escape(&image.to_string_lossy())
    )
}

/// A FAT file system with the helper and the script.
fn write_image(path: &Path, helper: &Path) -> Result<()> {
    let program = std::fs::read(helper)?;
    let size = (program.len() + 8 * 1024 * 1024).next_multiple_of(1024 * 1024);
    let mut disk = Cursor::new(vec![0u8; size]);
    format_volume(&mut disk, FormatVolumeOptions::new().volume_label(*b"QEMU-MCP   "))?;
    {
        let volume = FileSystem::new(&mut disk, FsOptions::new())?;
        let root = volume.root_dir();
        for (name, bytes) in [("qemu-mcp-guest.exe", program.as_slice()), (SCRIPT_NAME, SCRIPT.as_bytes())] {
            let mut file = root.create_file(name)?;
            file.truncate()?;
            file.write_all(bytes)?;
            file.flush()?;
        }
        drop(root);
        volume.unmount()?;
    }
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    // libvirt may have given the old image to QEMU's user, so replace it instead of writing.
    let _ = std::fs::remove_file(path);
    std::fs::write(path, disk.into_inner()).with_context(|| format!("cannot write {}", path.display()))
}

/// Waits for the end of the script, which goes on after the helper runs, and keeps its log.
async fn script_log(cx: &Context, vm: &Arc<Vm>) -> Result<PathBuf> {
    let begin = Instant::now();
    let log = format!(r"{GUEST_DIR}\setup.log");
    let path = crate::data_dir().join("setup").join(format!("{}.log", vm.name));
    std::fs::create_dir_all(path.parent().context("no folder")?)?;
    loop {
        let mut bytes = Vec::new();
        let result = vm
            .guest
            .read_file(&log, None, |part| {
                bytes.extend_from_slice(part);
                Ok(())
            })
            .await;
        let text = decode(&bytes).unwrap_or_default();
        std::fs::write(&path, &text)?;
        if text.contains("== done") {
            return Ok(path);
        }
        if begin.elapsed() > Duration::from_secs(120) {
            result?;
            bail!("its log ends with \"{}\"", tail(text.trim_end(), 200));
        }
        cx.progress(format!("Waiting for the end of the setup script, {} s", begin.elapsed().as_secs()));
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn inventory(vm: &Arc<Vm>) -> Result<PathBuf> {
    let text = vm.guest.run(Script::powershell(INVENTORY), Duration::from_secs(180)).await?.ok("the inventory")?;
    let path = crate::data_dir().join("inventory").join(format!("{}.txt", vm.name));
    std::fs::create_dir_all(path.parent().context("no folder")?)?;
    std::fs::write(&path, text)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_image_holds_helper_and_script() {
        let dir = std::env::temp_dir().join(format!("qemu-mcp-image-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let helper = dir.join("helper.exe");
        std::fs::write(&helper, vec![7u8; 3_000_000]).unwrap();
        write_image(&dir.join("a.img"), &helper).unwrap();
        let disk = std::fs::File::options().read(true).write(true).open(dir.join("a.img")).unwrap();
        let volume = FileSystem::new(disk, FsOptions::new()).unwrap();
        let names: Vec<String> = volume.root_dir().iter().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, ["qemu-mcp-guest.exe", SCRIPT_NAME]);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

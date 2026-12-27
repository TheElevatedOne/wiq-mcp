//! Starting, saving and resuming, and what happens when that goes wrong.

use std::io::{Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Result;
use qemu_mcp_core::backend::{Power, on};
use qemu_mcp_core::guest::Guest;

use crate::{dir, guest, running, sh, wait_for};

const OFF: Power = Power::Off { saved: false };
const SAVED: Power = Power::Off { saved: true };

async fn power(guest: &Guest) -> Result<Power> {
    on(&guest.backend, |b| b.power()).await
}

async fn off(guest: &Guest) -> Result<()> {
    if power(guest).await?.is_on() {
        on(&guest.backend, |b| b.power_off()).await?;
    }
    if power(guest).await? == SAVED {
        on(&guest.backend, |b| b.discard_saved_state()).await?;
    }
    assert_eq!(power(guest).await?, OFF);
    Ok(())
}

/// A disk without a file. The first write to it fails as if the disk of the host was full.
pub const FULL_DISK: &str = r#"{ "driver": "blkdebug", "node-name": "full",
    "image": { "driver": "null-co", "size": 1048576 },
    "inject-error": [{ "event": "none", "iotype": "write", "errno": 28, "once": true }] }"#;

/// QEMU stops a VM whose disk fails. Needs `FULL_DISK` in it.
pub async fn check_a_full_disk(guest: &Guest) -> Result<()> {
    let why = async || on(&guest.backend, |b| Ok(b.why_paused())).await;
    assert_eq!(why().await?, None);
    let disk = sh(guest, "until grep -lx 2048 /sys/block/vd?/size; do sleep 0.1; done").await?;
    let disk = disk.split('/').nth(3).unwrap_or_default().to_owned();
    // In the background, because whoever starts it stops as well.
    sh(guest, &format!("(sleep 1; dd if=/dev/zero of=/dev/{disk} bs=4k count=1) > /dev/null 2>&1 &")).await?;
    wait_for("the pause", Duration::from_secs(10), async || matches!(power(guest).await, Ok(Power::Paused))).await?;
    let reason = why().await?;
    println!("paused: {reason:?}");
    assert!(reason.is_some_and(|r| r.contains("disk")));
    on(&guest.backend, |b| b.pause(false)).await?;
    assert_eq!(power(guest).await?, Power::Running);
    assert_eq!(why().await?, None);
    assert_eq!(sh(guest, "echo goes on").await?, "goes on\n");
    Ok(())
}

/// Where libvirt keeps the saved state of a session VM.
fn saved_file(domain: &str) -> PathBuf {
    dir().join(format!("config/libvirt/qemu/save/{domain}.save"))
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn a_saved_vm_goes_on_where_it_was() -> Result<()> {
    for name in ["bios", "uefi"] {
        let guest = guest(name)?;
        off(&guest).await?;
        assert_eq!(on(&guest.backend, |b| b.run_id()).await?, None);
        let begin = Instant::now();
        let guest = running(name).await?;
        println!("{name}: booted in {:.1} s", begin.elapsed().as_secs_f32());
        assert_eq!(power(&guest).await?, Power::Running);
        assert_eq!(on(&guest.backend, |b| b.memory_bytes()).await?, Some(384 << 20));
        let first_run = on(&guest.backend, |b| b.run_id()).await?;
        assert!(first_run.is_some());

        on(&guest.backend, |b| b.pause(true)).await?;
        assert_eq!(power(&guest).await?, Power::Paused);
        on(&guest.backend, |b| b.pause(false)).await?;
        assert_eq!(power(&guest).await?, Power::Running);

        // The channel stays open: the daemon closes it before a save, but others can save as well.
        let helper = guest.helper().await?;
        sh(&guest, "nohup sleep 7777 > /dev/null 2>&1 & echo here > /dev/shm/mark").await?;
        let begin = Instant::now();
        on(&guest.backend, |b| b.save()).await?;
        println!("{name}: saved in {:.1} s", begin.elapsed().as_secs_f32());
        assert_eq!(power(&guest).await?, SAVED);
        wait_for("the end of the channel", Duration::from_secs(2), async || !helper.is_alive()).await?;

        let begin = Instant::now();
        let guest = running(name).await?;
        println!("{name}: resumed and answered in {:.1} s", begin.elapsed().as_secs_f32());
        assert_eq!(sh(&guest, "pgrep -x sleep -a; cat /dev/shm/mark").await?.lines().count(), 2);
        assert_ne!(on(&guest.backend, |b| b.run_id()).await?, first_run);
        assert_eq!(power(&guest).await?, Power::Running);
        sh(&guest, "pkill -x sleep").await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn a_saved_state_that_cannot_be_used_is_kept() -> Result<()> {
    let guest = running("bios").await?;
    let file = saved_file("qemu-mcp-test-bios");
    let copy = file.with_extension("copy");
    on(&guest.backend, |b| b.save()).await?;
    std::fs::copy(&file, &copy)?;

    // Garbage in the memory of the VM.
    let mut broken = std::fs::File::options().write(true).open(&file)?;
    broken.seek(SeekFrom::Start(1 << 20))?;
    broken.write_all(&[0xff; 1 << 20])?;
    drop(broken);
    let size = std::fs::metadata(&file)?.len();
    let error = on(&guest.backend, |b| b.start()).await.unwrap_err();
    println!("damaged: {error:#}");
    assert_eq!(power(&guest).await?, SAVED);
    assert_eq!(std::fs::metadata(&file)?.len(), size);

    // The rest is missing, as after a full disk.
    std::fs::copy(&copy, &file)?;
    std::fs::File::options().write(true).open(&file)?.set_len(size / 2)?;
    let error = on(&guest.backend, |b| b.start()).await.unwrap_err();
    println!("cut off: {error:#}");
    assert_eq!(power(&guest).await?, SAVED);

    // The state of another VM.
    let other = running("uefi").await?;
    on(&other.backend, |b| b.save()).await?;
    std::fs::copy(saved_file("qemu-mcp-test-uefi"), &file)?;
    let error = on(&guest.backend, |b| b.start()).await.unwrap_err();
    println!("foreign: {error:#}");
    assert_eq!(power(&guest).await?, SAVED);

    // The computer went down in the middle of a save: libvirt removes such a state by itself.
    std::fs::copy(&copy, &file)?;
    let mut partial = std::fs::File::options().write(true).open(&file)?;
    partial.write_all(b"LibvirtQemudPart")?;
    drop(partial);
    on(&guest.backend, |b| b.start()).await?;
    assert!(on(&guest.backend, |b| b.has_booted()).await?);
    on(&guest.backend, |b| b.power_off()).await?;

    std::fs::rename(&copy, &file)?;
    // libvirt only looks for the file when it starts or saves.
    restart_libvirt().await?;
    on(&guest.backend, |b| b.start()).await?;
    assert!(!on(&guest.backend, |b| b.has_booted()).await?);
    running("bios").await?;
    Ok(())
}

/// Ends the libvirt daemon of the session, as an update of its package does. The next call
/// starts another one, and running VMs stay.
async fn restart_libvirt() -> Result<()> {
    let pid = std::fs::read_to_string(dir().join("run/libvirt/virtqemud.pid"))?;
    assert!(std::process::Command::new("kill").arg(pid.trim()).status()?.success());
    wait_for("the end of libvirt", Duration::from_secs(10), async || {
        !std::path::Path::new("/proc").join(pid.trim()).exists()
    })
    .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn a_restart_of_libvirt_goes_unnoticed() -> Result<()> {
    let guest = running("bios").await?;
    let helper = guest.helper().await?;
    let run = on(&guest.backend, |b| b.run_id()).await?;
    restart_libvirt().await?;
    let ended = wait_for("the end of the channel", Duration::from_secs(5), async || !helper.is_alive()).await?;
    println!("the channel ended {ended:?} later");
    assert_eq!(power(&guest).await?, Power::Running);
    assert_eq!(on(&guest.backend, |b| b.run_id()).await?, run);
    let begin = Instant::now();
    guest.info().await?;
    println!("the helper answered after {:?}", begin.elapsed());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn a_vm_that_ends_from_outside_or_inside_is_noticed() -> Result<()> {
    let guest = running("bios").await?;
    let helper = guest.helper().await?;
    let status = std::process::Command::new("virsh")
        .args(["-q", "-c", "qemu:///session", "destroy", "qemu-mcp-test-bios"])
        .status()?;
    assert!(status.success());
    let ended = wait_for("the end of the channel", Duration::from_secs(5), async || !helper.is_alive()).await?;
    println!("the channel ended {ended:?} after the VM");
    assert_eq!(power(&guest).await?, OFF);
    assert_eq!(on(&guest.backend, |b| b.run_id()).await?, None);
    println!("asked while off: {:#}", guest.info().await.unwrap_err());

    let guest = running("bios").await?;
    let begin = Instant::now();
    on(&guest.backend, |b| b.shutdown()).await?;
    wait_for("the shutdown", Duration::from_secs(60), async || matches!(power(&guest).await, Ok(OFF))).await?;
    println!("shut down in {:.1} s", begin.elapsed().as_secs_f32());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn a_full_disk_of_the_host_is_named() -> Result<()> {
    let guest = running("bios").await?;
    let ask = async |command: &'static str, text: &str| {
        let arguments = serde_json::from_str(text)?;
        on(&guest.backend, move |b| b.monitor(command, arguments)).await
    };
    ask("blockdev-add", FULL_DISK).await?;
    ask("device_add", r#"{ "driver": "virtio-blk-pci", "id": "full-disk", "drive": "full" }"#).await?;
    let result = check_a_full_disk(&guest).await;
    // libvirt knows nothing of this disk, so a state that is saved with it could not be loaded.
    ask("device_del", r#"{ "id": "full-disk" }"#).await?;
    let out = async || ask("blockdev-del", r#"{ "node-name": "full" }"#).await.is_ok();
    wait_for("the end of the disk", Duration::from_secs(10), out).await?;
    result
}

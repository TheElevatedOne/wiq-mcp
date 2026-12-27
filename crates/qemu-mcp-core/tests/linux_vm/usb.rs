//! USB devices that come and go. No device of the host is touched: these are made by QEMU, or
//! do not exist.

use std::time::Duration;

use anyhow::{Context, Result};
use qemu_mcp_core::backend::{Libvirt, UsbAddress, on};
use qemu_mcp_core::guest::Guest;

use crate::{running, sh, wait_for};

const KEYBOARD: &str = "<input type='keyboard' bus='usb'><alias name='ua-qemu-mcp-test'/></input>";

async fn libvirt<T: Send + 'static>(
    guest: &Guest,
    work: impl FnOnce(&Libvirt) -> Result<T> + Send + 'static,
) -> Result<T> {
    on(&guest.backend, move |b| work(b.libvirt().context("no libvirt")?)).await
}

async fn has_keyboard(guest: &Guest) -> bool {
    sh(guest, "grep -c 'QEMU USB Keyboard' /proc/bus/input/devices; true").await.is_ok_and(|n| n.trim() != "0")
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn a_device_that_is_not_there_is_an_error() -> Result<()> {
    for name in ["bios", "uefi"] {
        let guest = running(name).await?;
        let nowhere = UsbAddress { bus: 99, device: 99, alias: "ua-qemu-mcp-usb-0-0".into() };
        let same = nowhere.clone();
        println!("{:#}", on(&guest.backend, move |b| b.usb_attach(&nowhere)).await.unwrap_err());
        println!("{:#}", on(&guest.backend, move |b| b.usb_detach(&same)).await.unwrap_err());
        assert_eq!(on(&guest.backend, |b| b.usb_attached()).await?, []);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn devices_come_and_go_while_the_vm_runs() -> Result<()> {
    for name in ["bios", "uefi"] {
        let guest = running(name).await?;
        assert!(!has_keyboard(&guest).await);
        for _ in 0..3 {
            libvirt(&guest, |v| v.attach_live(KEYBOARD)).await?;
            let there = wait_for("the keyboard", Duration::from_secs(5), async || has_keyboard(&guest).await).await?;
            libvirt(&guest, |v| v.detach_live(KEYBOARD)).await?;
            let gone = wait_for("its end", Duration::from_secs(5), async || !has_keyboard(&guest).await).await?;
            println!("{name}: there after {there:?}, gone after {gone:?}");
        }
        assert!(!libvirt(&guest, |v| v.xml(true)).await?.contains("type='keyboard' bus='usb'"));
    }
    Ok(())
}

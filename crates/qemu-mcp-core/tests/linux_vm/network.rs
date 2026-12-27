//! The network cable of the VM, and its addresses.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use qemu_mcp_core::backend::on;
use qemu_mcp_core::guest::Guest;

use crate::{guest, running, sh};

async fn carrier(guest: &Guest) -> Result<String> {
    Ok(sh(guest, "cat /sys/class/net/eth0/carrier").await?.trim().to_owned())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn the_cable_can_be_pulled() -> Result<()> {
    let over_ssh = guest("ssh")?;
    for name in ["bios", "uefi"] {
        let guest = running(name).await?;
        let definition = |next_boot| on(&guest.backend, move |b| b.libvirt().context("no libvirt")?.xml(next_boot));
        let next_boot = definition(true).await?;
        let begin = Instant::now();
        let addresses = on(&guest.backend, |b| b.addresses()).await?;
        println!("{name}: {addresses:?} after {:?}", begin.elapsed());
        assert!(!addresses.is_empty());

        assert_eq!(carrier(&guest).await?, "1");
        on(&guest.backend, |b| b.set_network(false)).await?;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(carrier(&guest).await?, "0");
        if name == "bios" {
            assert!(!over_ssh.ssh().ready().await);
        }
        // Twice is no error, and a save keeps the state.
        on(&guest.backend, |b| b.set_network(false)).await?;
        on(&guest.backend, |b| b.save()).await?;
        let guest = running(name).await?;
        assert_eq!(carrier(&guest).await?, "0");

        on(&guest.backend, |b| b.set_network(true)).await?;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(carrier(&guest).await?, "1");
        if name == "bios" {
            assert!(over_ssh.ssh().ready().await);
        }
        assert_eq!(definition(true).await?, next_boot, "the next boot is not touched");
    }
    Ok(())
}

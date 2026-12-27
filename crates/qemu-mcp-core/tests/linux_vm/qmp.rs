//! A QEMU process without libvirt, reached through its QMP socket.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use image::Rgb;
use qemu_mcp_core::backend::{Power, UsbAddress, on};
use qemu_mcp_core::guest::Guest;
use qemu_mcp_core::screen::is_blank;

use crate::power::{FULL_DISK, check_a_full_disk};
use crate::screen::picture_of;
use crate::{dir, guest, input, wait_for};

const OFF: Power = Power::Off { saved: false };

/// The process, which ends with the test.
struct Plain(Child);

impl Drop for Plain {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn boot() -> Result<Plain> {
    let at = |name: &str| dir().join(name).display().to_string();
    let child = Command::new("qemu-system-x86_64")
        .args(["-machine", "q35,accel=kvm", "-cpu", "host", "-smp", "2", "-m", "384", "-display", "none", "-snapshot"])
        .args(["-vga", "none", "-device", "virtio-vga", "-device", "qemu-xhci", "-device", "usb-tablet"])
        .args(["-drive", &format!("file={},if=virtio", at("base.qcow2"))])
        .args(["-nic", "user,model=virtio-net-pci,hostfwd=tcp:127.0.0.1:20024-:22"])
        .args(["-qmp", &format!("unix:{},server=on,wait=off", at("plain.qmp"))])
        .args(["-vnc", &format!("unix:{}", at("plain.vnc"))])
        .args(["-blockdev", FULL_DISK, "-device", "virtio-blk-pci,drive=full,addr=0x10"])
        .stdout(Stdio::null())
        .spawn()?;
    Ok(Plain(child))
}

async fn ready() -> Result<Arc<Guest>> {
    let guest = guest("plain")?;
    wait_for("the plain VM", Duration::from_secs(60), async || guest.ready().await).await?;
    Ok(guest)
}

/// The first steps of the protocol, up to where QEMU counts a client.
fn watch_over_vnc() -> Result<UnixStream> {
    let mut screen = UnixStream::connect(dir().join("plain.vnc"))?;
    let mut version = [0; 12];
    screen.read_exact(&mut version)?;
    screen.write_all(&version)?;
    let mut offered = [0; 2];
    screen.read_exact(&mut offered)?;
    assert_eq!(offered, [1, 1], "one kind of security: none");
    screen.write_all(&[1])?;
    screen.read_exact(&mut [0; 4])?;
    screen.write_all(&[1])?;
    Ok(screen)
}

async fn power(guest: &Guest) -> Result<Power> {
    on(&guest.backend, |b| b.power()).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn a_plain_qemu_can_be_seen_and_used() -> Result<()> {
    let _ = std::fs::remove_file(dir().join("plain.qmp"));
    assert_eq!(power(&*guest("plain")?).await?, OFF, "no socket");
    let mut process = boot()?;
    let guest = ready().await?;
    assert_eq!(power(&guest).await?, Power::Running);

    let bars = picture_of(&guest, "bars").await?;
    assert_eq!(bars.get_pixel(bars.width() * 11 / 16, bars.height() / 2), &Rgb([255, 0, 0]));
    // Several at once must not mix up their files.
    let shots = (0..6).map(|_| on(&guest.backend, |b| b.screenshot()));
    for shot in futures_util::future::join_all(shots).await {
        assert!(shot? == bars);
    }
    assert!(is_blank(&picture_of(&guest, "black").await?));

    input::check_pointer(&guest).await?;
    input::check_buttons(&guest).await?;
    input::check_characters(&guest, "plain").await?;
    input::check_named_keys(&guest).await?;

    on(&guest.backend, |b| b.pause(true)).await?;
    assert_eq!(power(&guest).await?, Power::Paused);
    on(&guest.backend, |b| b.pause(false)).await?;
    assert_eq!(power(&guest).await?, Power::Running);

    check_a_full_disk(&guest).await?;

    // Somebody looks at it over VNC.
    assert!(!on(&guest.backend, |b| Ok(b.has_viewer())).await?);
    let viewer = watch_over_vnc()?;
    wait_for("the viewer", Duration::from_secs(2), async || {
        on(&guest.backend, |b| Ok(b.has_viewer())).await.unwrap_or(false)
    })
    .await?;
    drop(viewer);
    wait_for("the end of the viewer", Duration::from_secs(2), async || {
        !on(&guest.backend, |b| Ok(b.has_viewer())).await.unwrap_or(true)
    })
    .await?;

    let nowhere = UsbAddress { bus: 99, device: 99, alias: "ua-qemu-mcp-usb-0-0".into() };
    let gone = nowhere.clone();
    println!("attach: {:?}", on(&guest.backend, move |b| b.usb_attach(&nowhere)).await.map_err(|e| format!("{e:#}")));
    println!("detach: {:?}", on(&guest.backend, move |b| b.usb_detach(&gone)).await.map_err(|e| format!("{e:#}")));
    for (what, error) in [
        ("save", on(&guest.backend, |b| b.save()).await.map_err(|e| format!("{e:#}"))),
        ("network", on(&guest.backend, |b| b.set_network(false)).await.map_err(|e| format!("{e:#}"))),
        (
            "monitor",
            on(&guest.backend, |b| b.monitor("no-such", serde_json::Value::Null).map(drop))
                .await
                .map_err(|e| format!("{e:#}")),
        ),
    ] {
        println!("{what}: {}", error.unwrap_err());
    }

    let begin = Instant::now();
    on(&guest.backend, |b| b.shutdown()).await?;
    wait_for("the shutdown", Duration::from_secs(60), async || matches!(power(&guest).await, Ok(OFF))).await?;
    println!("shut down in {:.1} s", begin.elapsed().as_secs_f32());
    assert!(process.0.wait()?.success());

    // The same object goes on with the next process.
    let process = boot()?;
    wait_for("the socket", Duration::from_secs(5), async || dir().join("plain.qmp").exists()).await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(power(&guest).await?, Power::Running);
    drop(process);
    assert!(dir().join("plain.qmp").exists(), "a killed QEMU leaves its socket");
    assert_eq!(power(&guest).await?, OFF);
    println!("screenshot: {:#}", on(&guest.backend, |b| b.screenshot()).await.unwrap_err());

    let mut process = boot()?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(power(&guest).await?, Power::Running);
    on(&guest.backend, |b| b.power_off()).await?;
    assert!(process.0.wait()?.success());
    assert_eq!(power(&guest).await?, OFF);
    Ok(())
}

//! Checkpoints: disk and memory of a moment, and what they leave behind.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use qemu_mcp_core::backend::{Libvirt, Power, on};
use qemu_mcp_core::guest::Guest;

use crate::{dir, running, sh};

/// Runs `work` with libvirt and says how long it took.
async fn timed<T: Send + 'static>(
    guest: &Guest,
    what: &str,
    work: impl FnOnce(&Libvirt) -> Result<T> + Send + 'static,
) -> Result<T> {
    let begin = Instant::now();
    let result = on(&guest.backend, move |b| work(b.libvirt().context("no libvirt")?)).await;
    println!("  {what}: {:.1} s", begin.elapsed().as_secs_f32());
    result.with_context(|| what.to_owned())
}

/// Files whose names begin with `stem`, and everything beside the ISO image.
fn files(stem: &str) -> Vec<String> {
    let names = |folder: &str| -> Vec<String> {
        let found = std::fs::read_dir(dir().join(folder)).into_iter().flatten().flatten();
        found.map(|e| format!("{folder}{}", e.file_name().to_string_lossy())).collect()
    };
    let mut all = names("");
    all.retain(|n| n.starts_with(stem) && !n.ends_with(".log") && !n.ends_with(".xml"));
    all.extend(names("iso/"));
    all.sort();
    all
}

/// Writes `text` where a checkpoint has to bring it back: on the disk and in the memory.
async fn mark(guest: &Guest, text: &str) -> Result<()> {
    sh(guest, &format!("echo {text} | tee /root/mark > /dev/shm/mark; sync")).await.map(drop)
}

async fn marks(guest: &Guest) -> Result<String> {
    sh(guest, "cat /root/mark /dev/shm/mark; echo 3 > /proc/sys/vm/drop_caches; cat /root/mark").await
}

/// The CD is still there: for the guest, for libvirt and for the next boot.
async fn check_cd(guest: &Guest) -> Result<()> {
    let found = sh(guest, "mount -o ro /dev/sr0 /mnt && ls /mnt && umount /mnt").await?;
    assert!(found.contains("user-data"), "{found}");
    for next_boot in [false, true] {
        let xml = on(&guest.backend, move |b| b.libvirt().context("no libvirt")?.xml(next_boot)).await?;
        assert!(xml.contains("/iso/seed.iso'"), "next boot {next_boot}: {xml}");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn checkpoints_bring_back_disk_and_memory() -> Result<()> {
    for name in ["bios", "uefi"] {
        println!("{name}");
        let stem = format!("qemu-mcp-test-{name}");
        let guest = running(name).await?;
        let start = files(&stem);
        println!("  {start:?}");
        mark(&guest, "one").await?;
        timed(&guest, "create first", |v| v.checkpoint_create("first", "with <odd> & 'text'")).await?;
        mark(&guest, "two").await?;
        // Their order is known to the second.
        tokio::time::sleep(Duration::from_secs(1)).await;
        timed(&guest, "create second", |v| v.checkpoint_create("second", "")).await?;
        mark(&guest, "three").await?;
        let list = timed(&guest, "list", |v| v.checkpoints()).await?;
        assert_eq!(list.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["first", "second"]);
        assert_eq!(list[0].description, "with <odd> & 'text'");
        assert!(list[1].current && !list[0].current);
        check_cd(&guest).await?;
        println!("  {:?}", files(&stem));

        for (point, wanted) in [("first", "one"), ("second", "two"), ("first", "one")] {
            let notes = timed(&guest, &format!("restore {point}"), move |v| v.checkpoint_restore(point)).await?;
            println!("  notes: {notes:?}");
            let begin = Instant::now();
            running(name).await?;
            println!("  answers after {:.1} s", begin.elapsed().as_secs_f32());
            assert_eq!(marks(&guest).await?, format!("{wanted}\n").repeat(3));
            check_cd(&guest).await?;
            mark(&guest, "later").await?;
            // A save must not harm the checkpoints, nor they the saved state.
            on(&guest.backend, |b| b.save()).await?;
            assert_eq!(on(&guest.backend, |b| b.power()).await?, Power::Off { saved: true });
            running(name).await?;
            assert_eq!(marks(&guest).await?, "later\n".repeat(3));
            println!("  {:?}", files(&stem));
        }

        // libvirt cannot take away the checkpoint that the VM stands on while there are later ones.
        let refused = timed(&guest, "delete first", |v| v.checkpoint_delete("first")).await.unwrap_err();
        println!("  {refused:#}");
        delete(&guest, &stem, &["second", "first"]).await?;
        for point in ["third", "fourth"] {
            timed(&guest, &format!("create {point}"), move |v| v.checkpoint_create(point, "")).await?;
        }
        delete(&guest, &stem, &["third", "fourth"]).await?;

        assert!(timed(&guest, "list", |v| v.checkpoints()).await?.is_empty());
        check_cd(&guest).await?;
        on(&guest.backend, |b| b.power_off()).await?;
        let guest = running(name).await?;
        assert_eq!(sh(&guest, "cat /root/mark").await?, "later\n");
        assert_eq!(files(&stem).len(), start.len(), "{:?}", files(&stem));
    }
    Ok(())
}

async fn delete(guest: &Guest, stem: &str, points: &[&'static str]) -> Result<()> {
    for point in points.iter().copied() {
        timed(guest, &format!("delete {point}"), move |v| v.checkpoint_delete(point)).await?;
        assert_eq!(marks(guest).await?, "later\n".repeat(3));
        println!("  {:?}", files(stem));
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn a_checkpoint_and_a_saved_state_do_not_mix() -> Result<()> {
    let guest = running("bios").await?;
    mark(&guest, "one").await?;
    timed(&guest, "create", |v| v.checkpoint_create("one", "")).await?;
    let again = timed(&guest, "create again", |v| v.checkpoint_create("one", "")).await.unwrap_err();
    println!("  {again:#}");
    mark(&guest, "two").await?;
    on(&guest.backend, |b| b.save()).await?;
    let off = timed(&guest, "create while off", |v| v.checkpoint_create("off", "")).await.unwrap_err();
    println!("  {off:#}");
    assert_eq!(on(&guest.backend, |b| b.power()).await?, Power::Off { saved: true });

    timed(&guest, "restore while saved", |v| v.checkpoint_restore("one")).await?;
    let guest = running("bios").await?;
    assert_eq!(marks(&guest).await?, "one\n".repeat(3));
    // The state from before belongs to disk files that are gone, and would keep the VM from starting.
    assert!(on(&guest.backend, |b| b.drop_outdated_state()).await?);
    assert!(!on(&guest.backend, |b| b.drop_outdated_state()).await?);
    on(&guest.backend, |b| b.power_off()).await?;
    assert_eq!(on(&guest.backend, |b| b.power()).await?, Power::Off { saved: false });
    let guest = running("bios").await?;
    timed(&guest, "delete", |v| v.checkpoint_delete("one")).await?;
    Ok(())
}

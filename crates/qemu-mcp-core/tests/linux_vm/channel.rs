//! The connection to the helper: libvirt's stream to a virtio-serial port, read and written
//! at the same time.

use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use qemu_mcp_core::guest::Guest;
use qemu_mcp_proto::{Op, Window};
use serde_json::Value;

use crate::{dir, running, sh, spread};

const MB: u64 = 1 << 20;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn small_requests_are_fast() -> Result<()> {
    let guest = running("bios").await?;
    let helper = guest.helper().await?;
    let mut times = Vec::new();
    for _ in 0..1000 {
        let begin = Instant::now();
        helper.ask::<Vec<Window>>(Op::Windows).await?;
        times.push(begin.elapsed());
    }
    println!("1000 small requests: {}", spread(times));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn large_files_go_both_ways_at_once() -> Result<()> {
    const SIZE: u64 = 300 * MB;
    let guest = running("bios").await?;
    let out = sh(&guest, &format!("head -c {SIZE} /dev/urandom > /var/tmp/down; sha256sum < /var/tmp/down")).await?;
    let from_guest = out.split_whitespace().next().unwrap_or_default().to_owned();
    let (up, down) = (dir().join("up"), dir().join("down"));
    std::io::copy(
        &mut std::io::Read::take(std::fs::File::open("/dev/urandom")?, SIZE),
        &mut std::fs::File::create(&up)?,
    )?;

    let begin = Instant::now();
    let timed = async |what: &str, work: std::pin::Pin<Box<dyn Future<Output = Result<_>> + '_>>| {
        let done = work.await;
        let seconds = begin.elapsed().as_secs_f64();
        println!("{what}: {:.0} MB/s", (SIZE / MB) as f64 / seconds);
        done
    };
    let small = async {
        let helper = guest.helper().await?;
        let mut times = Vec::new();
        while times.len() < 200 {
            let begin = Instant::now();
            helper.ask::<Vec<Window>>(Op::Windows).await?;
            times.push(begin.elapsed());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        println!("small requests meanwhile: {}", spread(times));
        anyhow::Ok(())
    };
    let (pushed, pulled, small) = tokio::join!(
        timed("host to guest", Box::pin(guest.push(&up, "/var/tmp/up"))),
        timed("guest to host", Box::pin(guest.pull("/var/tmp/down", &down))),
        small,
    );
    small?;
    assert_eq!(pulled?.sha256, from_guest);
    let arrived = sh(&guest, "sha256sum < /var/tmp/up; rm /var/tmp/up /var/tmp/down").await?;
    assert_eq!(arrived.split_whitespace().next(), Some(pushed?.sha256.as_str()));
    std::fs::remove_file(up)?;
    std::fs::remove_file(down)?;
    Ok(())
}

/// Stops the helper in the guest without ending it, as if the guest was too busy.
async fn freeze(guest: &Guest, on: bool) -> Result<()> {
    let signal = if on { "STOP" } else { "CONT" };
    sh(guest, &format!("pkill -{signal} -x qemu-mcp-test-h")).await.map(drop)
}

/// A file that never ends, and how much of it was read.
struct Endless(Arc<AtomicU64>);

impl Read for Endless {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.0.fetch_add(buffer.len() as u64, Ordering::Relaxed);
        Ok(buffer.len())
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn a_helper_that_does_not_read_holds_the_sender_back() -> Result<()> {
    let guest = running("bios").await?;
    let read = Arc::new(AtomicU64::new(0));
    let (sender, source) = (guest.clone(), Endless(read.clone()));
    let push = tokio::spawn(async move { sender.write_file("/var/tmp/endless", source).await });
    tokio::time::sleep(Duration::from_secs(1)).await;
    freeze(&guest, true).await?;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let before = read.load(Ordering::Relaxed);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let after = read.load(Ordering::Relaxed);
    println!("read {} MB until it stood still, {} MB later", before / MB, (after - before) / MB);
    assert_eq!(before, after, "nobody reads, but the sender goes on");

    let begin = Instant::now();
    push.abort();
    let _ = push.await;
    guest.disconnect().await;
    println!("closed after {:?}", begin.elapsed());
    freeze(&guest, false).await?;
    let begin = Instant::now();
    guest.info().await?;
    println!("answers again after {:?}", begin.elapsed());
    Ok(())
}

/// Memory of this process in MB.
fn memory() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let line = status.lines().find_map(|l| l.strip_prefix("VmRSS:")).unwrap_or_default();
    line.trim().trim_end_matches(" kB").parse::<u64>().unwrap_or(0) / 1024
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn a_slow_disk_of_the_host_holds_the_guest_back() -> Result<()> {
    let guest = running("bios").await?;
    let before = memory();
    let mut size = 0;
    let begin = Instant::now();
    let slowly = |part: &[u8]| {
        size += part.len() as u64;
        std::thread::sleep(Duration::from_millis(5));
        anyhow::ensure!(begin.elapsed() < Duration::from_secs(4), "enough");
        Ok(())
    };
    assert!(guest.read_file("/dev/zero", None, slowly).await.is_err());
    let grown = memory().saturating_sub(before);
    println!("took {} MB in 4 s, and the memory grew by {grown} MB", size / MB);
    assert!(grown < 150);
    guest.info().await?;
    Ok(())
}

fn threads() -> usize {
    std::fs::read_dir("/proc/self/task").map_or(0, Iterator::count)
}

fn open_files() -> usize {
    std::fs::read_dir("/proc/self/fd").map_or(0, Iterator::count)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn the_channel_can_be_opened_again_and_again() -> Result<()> {
    let guest = running("bios").await?;
    let mut times = Vec::new();
    let mut before = (0, 0);
    for round in 0..60 {
        // Something is on its way in both directions when the connection ends.
        if round % 3 == 0 {
            let reader = guest.clone();
            let read = tokio::spawn(async move { reader.read_file("/dev/zero", None, |_| Ok(())).await });
            tokio::time::sleep(Duration::from_millis(30)).await;
            guest.disconnect().await;
            assert!(read.await?.is_err());
        } else {
            guest.disconnect().await;
        }
        let begin = Instant::now();
        guest.helper().await?;
        times.push(begin.elapsed());
        if round == 10 {
            before = (threads(), open_files());
        }
    }
    println!("opened 60 times: {}", spread(times));
    tokio::time::sleep(Duration::from_millis(500)).await;
    let after = (threads(), open_files());
    println!("threads and files: {before:?}, later {after:?}");
    assert!(after.0 <= before.0 + 2 && after.1 <= before.1 + 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn a_helper_that_starts_anew_is_found_again() -> Result<()> {
    let guest = running("bios").await?;
    let helper = guest.helper().await?;
    let waiting = helper.clone();
    let lost = tokio::spawn(async move {
        waiting.ask::<Value>(Op::FileRead { path: "/dev/zero".into(), offset: 0, max: None }).await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    sh(&guest, "pkill -KILL -x qemu-mcp-test-h").await?;
    let begin = Instant::now();
    let error = tokio::time::timeout(Duration::from_secs(5), lost).await??.unwrap_err();
    println!("the old request ended after {:?}: {error:#}", begin.elapsed());
    assert!(error.to_string().contains("started anew"));
    let begin = Instant::now();
    guest.info().await?;
    println!("the new helper answered after {:?}", begin.elapsed());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn a_helper_that_hangs_is_given_up() -> Result<()> {
    let guest = running("bios").await?;
    let helper = guest.helper().await?;
    freeze(&guest, true).await?;
    let begin = Instant::now();
    let error = helper.ask::<Value>(Op::Info).await.unwrap_err();
    println!("gave up after {:?}: {error:#}", begin.elapsed());
    freeze(&guest, false).await?;
    guest.info().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn a_file_that_cannot_be_written_fails_early() -> Result<()> {
    let guest = running("bios").await?;
    let read = Arc::new(AtomicU64::new(0));
    let begin = Instant::now();
    // The folder is a file.
    let error = guest.write_file("/etc/passwd/x", Endless(read.clone())).await.unwrap_err();
    println!("failed after {:?} and {} MB: {error:#}", begin.elapsed(), read.load(Ordering::Relaxed) / MB);
    let error = guest.read_file("/nowhere", None, |_| Ok(())).await.unwrap_err();
    println!("reading: {error:#}");
    Ok(())
}

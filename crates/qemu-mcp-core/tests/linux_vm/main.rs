//! The host side against a real QEMU. `tests/linux-vm/vm.sh build` makes the two small VMs
//! that this needs, `tests/linux-vm/vm.sh test` runs it.

mod agent;
mod channel;
mod checkpoint;
mod input;
mod network;
mod power;
mod qmp;
mod screen;
mod ssh;
mod tunnel;
mod usb;

use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use qemu_mcp_core::backend::{self, Power, on};
use qemu_mcp_core::config::{BackendKind, Config};
use qemu_mcp_core::guest::Guest;
use qemu_mcp_core::guest::agent::Agent;
use qemu_mcp_proto::FileEntry;

/// Folder of the fixture.
fn dir() -> PathBuf {
    std::env::var_os("QEMU_MCP_TEST_DIR").map(PathBuf::from).expect("run this with tests/linux-vm/vm.sh test")
}

/// A VM of the test configs, whatever state it is in.
fn guest(name: &str) -> Result<Arc<Guest>> {
    let config = match std::fs::read_to_string(dir().join(format!("{name}.toml"))) {
        Ok(text) => Config::parse(&text)?,
        Err(_) => Config::load()?,
    };
    let (name, config) = config.pick(Some(name))?;
    Ok(Arc::new(Guest::new(backend::open(&name, &config)?, config)))
}

/// The same VM, running and answering.
async fn running(name: &str) -> Result<Arc<Guest>> {
    let guest = guest(name)?;
    match on(&guest.backend, |b| b.power()).await? {
        Power::Running => {}
        Power::Paused => on(&guest.backend, |b| b.pause(false)).await?,
        _ => on(&guest.backend, |b| b.start()).await?,
    }
    wait_for("the guest", Duration::from_secs(60), async || guest.ready().await).await?;
    Ok(guest)
}

async fn wait_for(what: &str, limit: Duration, is_so: impl AsyncFn() -> bool) -> Result<Duration> {
    let begin = Instant::now();
    while !is_so().await {
        if begin.elapsed() > limit {
            anyhow::bail!("{what}: not within {} s", limit.as_secs());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(begin.elapsed())
}

/// A shell command through the guest agent, the way in that does not depend on the helper. A
/// plain QEMU has none, so there it goes over ssh.
async fn sh(guest: &Guest, command: &str) -> Result<String> {
    let work = async {
        if guest.config.backend == BackendKind::Qmp {
            return guest.ssh().output(command).await;
        }
        Agent(guest.backend.clone()).exec("/bin/sh", &["-c".to_owned(), command.to_owned()]).await
    };
    let output = tokio::time::timeout(Duration::from_secs(120), work).await.context("no end after two minutes")??;
    output.ok(command).with_context(|| format!("in the guest: {command}"))
}

/// Bytes that nobody can guess or compress.
fn noise(size: usize) -> Vec<u8> {
    let mut bytes = vec![0; size];
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes)).expect("random bytes");
    bytes
}

/// The first `max` bytes of a file in the guest, or all of it.
async fn read(guest: &Guest, path: &str, max: Option<u64>) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let keep = |part: &[u8]| {
        bytes.extend_from_slice(part);
        Ok(())
    };
    guest.read_file(path, max, keep).await?;
    Ok(bytes)
}

/// Files of all sizes, missing ones and lists, for every way into a guest.
async fn files_go_there_and_back(guest: &Guest) -> Result<()> {
    let file = "/var/tmp/it's from the host";
    for bytes in [noise(20_000_000), noise(1), Vec::new()] {
        let begin = Instant::now();
        let sent = guest.write_file(file, bytes.as_slice()).await?;
        let there = begin.elapsed();
        assert!(read(guest, file, None).await? == bytes, "{} bytes", bytes.len());
        println!("{} bytes: {there:?} there, {:?} back", bytes.len(), begin.elapsed() - there);
        assert_eq!(sent.size, bytes.len() as u64);
        assert!(sh(guest, &format!("sha256sum \"{file}\"")).await?.starts_with(&sent.sha256));
    }
    guest.write_file(file, noise(3_000_000).as_slice()).await?;
    let all = read(guest, file, None).await?;
    assert!(read(guest, file, Some(1000)).await? == all[..1000]);
    assert!(guest.read_end(file, 1000).await? == all[all.len() - 1000..]);
    assert!(guest.read_end(file, 1_500_000).await? == all[1_500_000..]);
    assert!(guest.read_end(file, 4_000_000).await? == all);
    println!("{:#}", read(guest, "/no/such/file", None).await.unwrap_err());
    println!("{:#}", guest.read_end("/no/such/file", 1000).await.unwrap_err());
    println!("{:#}", guest.write_file("/etc/passwd/x", noise(3_000_000).as_slice()).await.unwrap_err());

    let names = |found: Vec<FileEntry>| found.into_iter().map(|f| f.path).collect::<Vec<_>>();
    assert_eq!(names(guest.list("/var/tmp", Some("it's*"), false, 10).await?), [file]);
    assert_eq!(names(guest.list("/etc", None, true, 7).await?).len(), 7);
    println!("{:#}", guest.list("/no/such/folder", None, false, 10).await.map(names).unwrap_err());
    sh(guest, &format!("rm \"{file}\"")).await?;
    Ok(())
}

/// Median, slowest 1 % and slowest, in milliseconds.
fn spread(mut times: Vec<Duration>) -> String {
    times.sort();
    let ms = |t: Duration| t.as_secs_f64() * 1000.0;
    let last = times.len() - 1;
    format!(
        "median {:.2} ms, 99 % {:.2} ms, slowest {:.2} ms",
        ms(times[last / 2]),
        ms(times[last * 99 / 100]),
        ms(times[last])
    )
}

//! The host side against a real QEMU. `tests/linux-vm/vm.sh build` makes the two small VMs
//! that this needs, `tests/linux-vm/vm.sh test` runs it.

mod channel;
mod checkpoint;
mod input;
mod power;
mod screen;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use qemu_mcp_core::backend::{self, Power, on};
use qemu_mcp_core::config::Config;
use qemu_mcp_core::guest::Guest;
use qemu_mcp_core::guest::agent::Agent;

/// Folder of the fixture.
fn dir() -> PathBuf {
    std::env::var_os("QEMU_MCP_TEST_DIR").map(PathBuf::from).expect("run this with tests/linux-vm/vm.sh test")
}

/// A VM of the test config, whatever state it is in.
fn guest(name: &str) -> Result<Arc<Guest>> {
    let (name, config) = Config::load()?.pick(Some(name))?;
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

/// A shell command through the guest agent, the way in that does not depend on the helper.
async fn sh(guest: &Guest, command: &str) -> Result<String> {
    let args = ["-c".to_owned(), command.to_owned()];
    Agent(guest.backend.clone())
        .exec("/bin/sh", &args, Some(Duration::from_secs(120)))
        .await?
        .ok(command)
        .with_context(|| format!("in the guest: {command}"))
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

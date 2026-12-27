//! What runs over the channel to the helper: jobs, programs with input and output, ports.

use std::time::{Duration, Instant};

use anyhow::Result;
use qemu_mcp_core::backend::on;
use qemu_mcp_core::guest::helper::{Event, Exchange};
use qemu_mcp_core::guest::{Guest, RunAs, Script};
use qemu_mcp_proto::{Op, Shell};
use serde_json::Value;

use crate::{files_go_there_and_back, noise, running, sh, spread, wait_for};

fn script(text: &str) -> Script {
    Script { text: text.into(), args: Vec::new(), shell: Shell::Cmd, run_as: RunAs::Admin, cwd: None }
}

/// Whether a `sleep` of so many seconds runs in the guest.
async fn sleeps(guest: &Guest, seconds: &str) -> bool {
    sh(guest, &format!("pgrep -x -f 'sleep {seconds}' > /dev/null && echo yes || echo no")).await.unwrap() == "yes\n"
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn files_by_the_helper() -> Result<()> {
    files_go_there_and_back(&*running("bios").await?).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn jobs_outlive_the_connection() -> Result<()> {
    let guest = running("bios").await?;
    let minute = Duration::from_secs(60);
    let output = guest.run(script("pwd; echo wrong >&2; exit 3"), minute).await?;
    assert_eq!((output.code, output.text().as_str()), (3, "/\nwrong\n"));

    let begin = Instant::now();
    let output = guest.run(script("head -c 20000000 /dev/zero"), minute).await?;
    assert_eq!((output.code, output.bytes.len()), (0, 20_000_000));
    println!("a job with 20 MB of output took {:?}", begin.elapsed());

    // A program that prints for ever must not fill the memory of the host.
    let job = guest.start(script("head -c 100000000 /dev/zero")).await?;
    assert_eq!(guest.job_state(&job, minute).await?.output_bytes, 100_000_000);
    let part = guest.job_output(&job, 0).await?.len();
    let rest = guest.job_output(&job, part as u64).await?.len();
    println!("100 MB of output come in two parts, of {part} and {rest} bytes");
    assert!(part < 70_000_000 && part + rest == 100_000_000);

    let job = guest.start(script("echo first; sleep 2; echo second")).await?;
    let state = guest.job_state(&job, Duration::from_millis(500)).await?;
    assert!(state.running && state.code.is_none());
    guest.disconnect().await;
    assert!(!guest.job_state(&job, minute).await?.running);
    assert_eq!(guest.job_output(&job, 0).await?, b"first\nsecond\n");
    assert_eq!(guest.job_output(&job, 6).await?, b"second\n");

    let job = guest.start(script("sleep 1234 & wait")).await?;
    wait_for("the job runs", minute, async || sleeps(&guest, "1234").await).await?;
    guest.job_kill(&job).await?;
    assert!(!guest.job_state(&job, Duration::ZERO).await?.running);
    assert!(!sleeps(&guest, "1234").await);
    println!("{:#}", guest.run(script("sleep 1235"), Duration::from_secs(1)).await.err().unwrap());
    assert!(!sleeps(&guest, "1235").await);
    Ok(())
}

/// Everything that still comes, and the answer at the end.
async fn rest(exchange: &mut Exchange) -> Result<(Vec<u8>, Value)> {
    let mut bytes = Vec::new();
    loop {
        match exchange.next().await? {
            Event::Bytes(part) => bytes.extend(part),
            Event::End => {}
            Event::Done(value) => return Ok((bytes, value)),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn tunnels_carry_both_directions() -> Result<()> {
    let guest = running("bios").await?;
    let helper = guest.helper().await?;
    let pipe = |program: &str, args: &[&str]| Op::PipeOpen {
        program: program.into(),
        args: args.iter().map(|&a| a.to_owned()).collect(),
        cwd: None,
    };

    // The program answers long before it has everything.
    let sent = noise(30_000_000);
    let mut cat = helper.open(pipe("cat", &[])).await?;
    let begin = Instant::now();
    cat.send(&sent).await?;
    cat.finish_sending().await?;
    let (came, _) = rest(&mut cat).await?;
    assert!(came == sent, "{} bytes", came.len());
    println!("30 MB through a program and back took {:?}", begin.elapsed());

    // One line there and one back, as MCP servers talk.
    let mut cat = helper.open(pipe("cat", &[])).await?;
    let mut times = Vec::new();
    for _ in 0..200 {
        let begin = Instant::now();
        cat.send(b"a line\n").await?;
        assert!(matches!(cat.next().await?, Event::Bytes(line) if line == b"a line\n"));
        times.push(begin.elapsed());
    }
    println!("a line there and back: {}", spread(times));

    // Whoever does not want it any more ends it.
    let sleeper = helper.open(pipe("sleep", &["2345"])).await?;
    let limit = Duration::from_secs(10);
    wait_for("the program runs", limit, async || sleeps(&guest, "2345").await).await?;
    drop(sleeper);
    let took = wait_for("the program has ended", limit, async || !sleeps(&guest, "2345").await).await?;
    println!("a program whose tunnel is closed ended after {took:?}");

    let mut ssh = helper.open(Op::TcpOpen { port: 22 }).await?;
    let Event::Bytes(greeting) = ssh.next().await? else { panic!("the port was closed") };
    assert!(greeting.starts_with(b"SSH-2.0-"));
    let mut nobody = helper.open(Op::TcpOpen { port: 9 }).await?;
    println!("{:#}", rest(&mut nobody).await.unwrap_err());
    let mut nothing = helper.open(pipe("no-such-program", &[])).await?;
    println!("{:#}", rest(&mut nothing).await.unwrap_err());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn a_paused_vm_lets_go_of_the_channel() -> Result<()> {
    let guest = running("bios").await?;
    let helper = guest.helper().await?;
    on(&guest.backend, |b| b.pause(true)).await?;
    let waiting = tokio::spawn(async move { helper.ask::<Value>(Op::Info).await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let begin = Instant::now();
    guest.disconnect().await;
    let closed = begin.elapsed();
    let error = waiting.await?.unwrap_err();
    println!("closed after {closed:?}, and who still waited got: {error:#}");
    on(&guest.backend, |b| b.pause(false)).await?;
    let begin = Instant::now();
    guest.info().await?;
    println!("connected again {:?} after it goes on", begin.elapsed());
    assert!(closed < Duration::from_secs(5));
    Ok(())
}

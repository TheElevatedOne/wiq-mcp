//! Commands and files through the QEMU guest agent.

use std::time::{Duration, Instant};

use anyhow::Result;
use qemu_mcp_core::backend::on;
use qemu_mcp_core::guest::{Guest, Output, RunAs, Script};
use qemu_mcp_proto::Shell;

use crate::{files_go_there_and_back, running};

fn script(shell: Shell, text: &str, args: &[&str]) -> Script {
    Script {
        text: text.into(),
        args: args.iter().map(|a| a.to_string()).collect(),
        shell,
        run_as: RunAs::Admin,
        cwd: Some("/etc".into()),
    }
}

async fn run(guest: &Guest, text: &str) -> Result<Output> {
    guest.run(script(Shell::Cmd, text, &[]), Duration::from_secs(60)).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn commands_by_the_agent() -> Result<()> {
    let guest = running("agent").await?;
    let begin = Instant::now();
    let output = run(&guest, "pwd; echo wrong >&2; exit 3").await?;
    println!("a short command: {:?}", begin.elapsed());
    assert_eq!((output.code, output.text().as_str()), (3, "/etc\nwrong\n"));
    let odd = ["a b", "it's", "$HOME", "\"", "", "*", "ü\n"];
    let output =
        guest.run(script(Shell::None, "printf", &[&["%s|"], &odd[..]].concat()), Duration::from_secs(10)).await?;
    assert_eq!(output.text(), odd.map(|a| format!("{a}|")).concat());
    assert_eq!(run(&guest, "kill -9 $$").await?.code, 137);
    println!("{:#}", guest.agent().exec("/no/such/program", &[]).await.map(|o| o.code).unwrap_err());

    println!("{:#}", run(&guest, &format!("# {}", "x".repeat(200_000))).await.map(|o| o.code).unwrap_err());

    // More than libvirt takes in one answer of the agent.
    let begin = Instant::now();
    let output = run(&guest, "head -c 40000000 /dev/zero; echo end >&2").await?;
    println!("40 MB of output: {:?}", begin.elapsed());
    assert_eq!((output.code, output.bytes.len()), (0, 40_000_004));
    let output = run(&guest, "head -c 70000000 /dev/zero").await?;
    assert!(output.bytes.len() < 70_000_000 && output.bytes.ends_with(b"was left out]\n"));
    assert_eq!(run(&guest, "ls /tmp/qemu-mcp-* 2> /dev/null | wc -l").await?.text(), "1\n", "only its own output");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn a_command_that_takes_too_long_is_ended() -> Result<()> {
    let guest = running("agent").await?;
    let slow = script(Shell::Cmd, "sleep 4321 & sleep 4321; echo end", &[]);
    println!("{:#}", guest.run(slow, Duration::from_secs(1)).await.map(|o| o.code).unwrap_err());
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(run(&guest, "pgrep -xaf 'sleep 4321'").await?.text(), "");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn files_by_the_agent() -> Result<()> {
    files_go_there_and_back(&*running("agent").await?).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn the_clock_is_set_after_a_pause() -> Result<()> {
    let guest = running("agent").await?;
    run(&guest, "date -s @1000000000").await?.ok("date")?;
    guest.sync_clock().await?;
    let there: i64 = run(&guest, "date +%s").await?.text().trim().parse()?;
    assert!((there - chrono::Utc::now().timestamp()).abs() < 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn an_agent_that_does_not_answer_is_reported_soon() -> Result<()> {
    let guest = running("agent").await?;
    // Through the helper, because the agent cannot stop itself and still answer.
    let helper = running("bios").await?;
    let helper_run = async |text: &str| helper.run(script(Shell::Cmd, text, &[]), Duration::from_secs(20)).await;
    for (stop, go_on) in [
        ("pkill -STOP -x qemu-ga", "pkill -CONT -x qemu-ga"),
        ("rc-service qemu-guest-agent stop", "rc-service qemu-guest-agent start"),
    ] {
        helper_run(stop).await?.ok(stop)?;
        let begin = Instant::now();
        assert!(!guest.ready().await);
        println!("{stop}: not ready after {:?}", begin.elapsed());
        let begin = Instant::now();
        let error = run(&guest, "true").await.map(|o| o.code).unwrap_err();
        println!("  {:?}: {error:#}", begin.elapsed());
        let begin = Instant::now();
        let addresses = on(&guest.backend, |b| b.addresses()).await;
        println!("  addresses {:?} after {:?}", addresses, begin.elapsed());
        helper_run(go_on).await?.ok(go_on)?;
        let begin = Instant::now();
        while !guest.ready().await {
            assert!(begin.elapsed() < Duration::from_secs(20), "the agent does not come back");
        }
        println!("  answers again after {:?}", begin.elapsed());
    }
    Ok(())
}

//! Commands and files over ssh, with keys that belong to nobody else.

use std::time::{Duration, Instant};

use anyhow::Result;
use qemu_mcp_core::guest::{RunAs, Script};
use qemu_mcp_proto::Shell;

use crate::{dir, files_go_there_and_back, running, sh};

fn script(shell: Shell, text: &str, args: &[&str]) -> Script {
    let args = args.iter().map(|a| a.to_string()).collect();
    Script { text: text.into(), args, shell, run_as: RunAs::Admin, cwd: Some("/etc".into()) }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn commands_over_ssh() -> Result<()> {
    let guest = running("ssh").await?;
    let run = async |text: &str| guest.run(script(Shell::Cmd, text, &[]), Duration::from_secs(20)).await;
    let begin = Instant::now();
    let output = run("pwd; echo wrong >&2; exit 3").await?;
    println!("a short command: {:?}", begin.elapsed());
    assert_eq!((output.code, output.text().as_str()), (3, "/etc\nwrong\n"));
    let odd = ["a b", "it's", "$HOME", "\"", "", "*", "ü\n"];
    let output =
        guest.run(script(Shell::None, "printf", &[&["%s|"], &odd[..]].concat()), Duration::from_secs(10)).await?;
    assert_eq!(output.text(), odd.map(|a| format!("{a}|")).concat());
    assert_eq!(run("kill -9 $$").await?.code, 137);
    assert_eq!(run("if").await?.code, 2, "a mistake in the script");
    assert_eq!(run("exec sh -c 'exit 5'").await?.code, 5);
    assert_eq!(run("cat; echo end").await?.text(), "end\n", "there is no input");
    // What a command leaves running on purpose goes on.
    run("sleep 5432 > /dev/null 2>&1 &").await?.ok("sleep")?;
    assert_eq!(sh(&guest, "pkill -xf 'sleep 5432' -c").await?, "1\n");

    let begin = Instant::now();
    let output = run("head -c 200000000 /dev/zero").await?;
    println!("200 MB of output: {:?}", begin.elapsed());
    assert!(output.code == 0 && output.bytes.len() < 70_000_000 && output.bytes.ends_with(b"left out]\n"));

    // Output is there while the command runs.
    let remote = guest.start(script(Shell::Cmd, "echo first; sleep 2; echo second", &[])).await?;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(guest.job_state(&remote, Duration::ZERO).await?.running);
    assert_eq!(guest.job_output(&remote, 0).await?, b"first\n");
    assert!(!guest.job_state(&remote, Duration::from_secs(5)).await?.running);
    assert_eq!(guest.job_output(&remote, 6).await?, b"second\n");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn a_command_over_ssh_that_takes_too_long_is_ended() -> Result<()> {
    let guest = running("ssh").await?;
    let slow = script(Shell::Cmd, "sleep 4321 & sleep 4321; echo end", &[]);
    println!("{:#}", guest.run(slow.clone(), Duration::from_secs(1)).await.map(|o| o.code).unwrap_err());
    let remote = guest.start(slow).await?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    guest.job_kill(&remote).await?;
    assert!(!guest.job_state(&remote, Duration::from_secs(1)).await?.running);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(sh(&guest, "pgrep -xaf 'sleep 4321'; true").await?, "");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn files_over_ssh() -> Result<()> {
    files_go_there_and_back(&*running("ssh").await?).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn the_clock_is_set_over_ssh() -> Result<()> {
    let guest = running("ssh").await?;
    sh(&guest, "date -s @1000000000").await?;
    guest.sync_clock().await?;
    let there: i64 = sh(&guest, "date +%s").await?.trim().parse()?;
    assert!((there - chrono::Utc::now().timestamp()).abs() < 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn a_host_key_that_changes_is_refused() -> Result<()> {
    let guest = running("ssh").await?;
    let known = dir().join("data/qemu-mcp/known_hosts");
    let entry = std::fs::read_to_string(&known)?;
    assert!(entry.starts_with("[127.0.0.1]:20022 ssh-"), "{entry}");
    sh(&guest, "cd /etc/ssh; mkdir old; mv ssh_host_* old; ssh-keygen -A; kill -HUP $(cat /run/sshd.pid); sleep 0.5")
        .await?;
    let error = guest.run(script(Shell::Cmd, "echo in", &[]), Duration::from_secs(20)).await;
    let reason = guest.ssh().check().await.unwrap_err().to_string();
    sh(&guest, "cd /etc/ssh; mv old/* .; rmdir old; kill -HUP $(cat /run/sshd.pid); sleep 0.5").await?;
    match error {
        Ok(o) => println!("code {}: {}", o.code, o.text()),
        Err(e) => println!("{e:#}"),
    }
    println!("{reason}");
    assert!(reason.contains("has changed"));
    assert_eq!(std::fs::read_to_string(&known)?, entry);
    guest.run(script(Shell::Cmd, "true", &[]), Duration::from_secs(20)).await?.ok("true")?;
    Ok(())
}

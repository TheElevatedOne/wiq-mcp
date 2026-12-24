use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::process::Command;

use crate::guest::tail;
use crate::ipc::Session;

/// Runs a command of the config with the variables of the calling session. What a failing
/// hook printed becomes the error, unchanged: it may tell the session what to do.
pub async fn run(command: &str, session: &Session) -> Result<String> {
    let mut shell = Command::new("sh");
    shell.arg("-c").arg(command).envs(&session.env).stdin(Stdio::null()).kill_on_drop(true);
    if session.cwd.is_dir() {
        shell.current_dir(&session.cwd);
    }
    let output = tokio::time::timeout(Duration::from_secs(60), shell.output())
        .await
        .with_context(|| format!("the hook `{command}` did not end within 60 s"))?
        .with_context(|| format!("could not run the hook `{command}`"))?;
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    let text = tail(text.trim(), 4000);
    if !output.status.success() {
        bail!("{}", if text.is_empty() { format!("the hook `{command}` failed") } else { text });
    }
    Ok(text)
}

use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::AsyncReadExt;
use tokio::net::unix::pipe::Receiver;
use tokio::process::Command;

use crate::guest::tail;
use crate::ipc::Session;

const LIMIT: Duration = Duration::from_secs(60);
/// Characters of its output that a hook can put into an answer.
const MAX_TEXT: usize = 4000;

/// Runs a command of the config with the variables of the calling session. What a failing
/// hook printed becomes the error, unchanged: it may tell the session what to do.
pub async fn run(command: &str, session: &Session, pass_env: &[String]) -> Result<String> {
    run_within(LIMIT, command, session, pass_env).await
}

async fn run_within(limit: Duration, command: &str, session: &Session, pass_env: &[String]) -> Result<String> {
    // One pipe for both outputs keeps their lines in order.
    let (output, input) = std::io::pipe().context("no pipe for a hook")?;
    let mut shell = Command::new("sh");
    shell.arg("-c").arg(command).stdin(Stdio::null()).stdout(input.try_clone()?).stderr(input);
    // A group of its own, so that a hook that hangs can be ended with everything it started.
    shell.process_group(0).kill_on_drop(true);
    // The daemon may have variables of the session that has started it.
    for name in pass_env {
        shell.env_remove(name);
    }
    shell.envs(&session.env);
    if session.cwd.is_dir() {
        shell.current_dir(&session.cwd);
    }
    let mut child = shell.spawn().with_context(|| format!("could not run the hook `{command}`"))?;
    // The command holds the writing ends of the pipe. It has to let go of them.
    drop(shell);
    let group = child.id();
    let mut output = Receiver::from_owned_fd(output.into())?;
    let mut bytes = Vec::new();
    let work = async {
        let read = async {
            while output.read_buf(&mut bytes).await? > 0 {}
            Ok::<(), std::io::Error>(())
        };
        tokio::pin!(read);
        let status = tokio::select! {
            status = child.wait() => status?,
            _ = &mut read => return child.wait().await,
        };
        // Something that the hook left running in the background may keep the pipe open.
        let _ = tokio::time::timeout(Duration::from_millis(200), read).await;
        Ok::<_, std::io::Error>(status)
    };
    let status = tokio::time::timeout(limit, work).await;
    let text = String::from_utf8_lossy(&bytes);
    let text = tail(text.trim(), MAX_TEXT);
    let Ok(status) = status else {
        if let Some(group) = group {
            // SAFETY: a plain system call. The group is not empty, its leader was not waited for.
            unsafe { libc::kill(-(group as i32), libc::SIGKILL) };
        }
        let printed = if text.is_empty() { String::new() } else { format!(". It printed: {text}") };
        bail!("the hook `{command}` did not end within {} s and was stopped{printed}", limit.as_secs_f32());
    };
    let status = status.with_context(|| format!("could not run the hook `{command}`"))?;
    if !status.success() {
        bail!("{}", if text.is_empty() { format!("the hook `{command}` failed ({status})") } else { text });
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::testing::session;

    async fn hook(command: &str) -> Result<String> {
        run_within(Duration::from_millis(700), command, &session("s-1", true), &["CLAUDE_CODE_SESSION_ID".into()]).await
    }

    #[tokio::test]
    async fn the_output_of_a_failure_is_the_error() {
        let error = hook("echo 'HW BUSY: ask \"x\"'; echo second >&2; echo third; exit 1").await.unwrap_err();
        assert_eq!(error.to_string(), "HW BUSY: ask \"x\"\nsecond\nthird");
        assert!(hook("exit 3").await.unwrap_err().to_string().contains("exit status: 3"));
        assert!(hook("qemu-mcp-no-such-program").await.unwrap_err().to_string().contains("not found"));
    }

    #[tokio::test]
    async fn quotes_the_home_folder_and_variables_work() {
        let home = std::env::var("HOME").unwrap();
        assert_eq!(hook("echo ~/x 'a  b' \"$CLAUDE_CODE_SESSION_ID\"").await.unwrap(), format!("{home}/x a  b s-1"));
        let dir = std::env::temp_dir().canonicalize().unwrap();
        assert_eq!(hook("pwd -P").await.unwrap(), dir.display().to_string());
    }

    #[tokio::test]
    async fn variables_of_another_session_do_not_leak_in() {
        // PATH stands for a variable that the daemon has and the session has not.
        let session = Session { env: Default::default(), ..session("s-2", true) };
        let text = run("echo \"[$QEMU_MCP_TEST_HOME]\"; test -z \"$HOME\"", &session, &["HOME".into()]).await;
        assert_eq!(text.unwrap(), "[]");
    }

    #[tokio::test]
    async fn a_hook_that_hangs_is_ended_with_its_children() {
        let mark = format!("41.{}", std::process::id());
        let begin = Instant::now();
        let error = hook(&format!("echo waiting; sleep {mark}; echo never")).await.unwrap_err().to_string();
        assert!(error.contains("did not end within 0.7 s") && error.contains("waiting"), "{error}");
        assert!(begin.elapsed() < Duration::from_secs(3));
        tokio::time::sleep(Duration::from_millis(100)).await;
        let left = std::fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .any(|p| std::fs::read(p.path().join("cmdline")).is_ok_and(|c| c == format!("sleep\0{mark}\0").as_bytes()));
        assert!(!left, "the sleep still runs");
    }

    #[tokio::test]
    async fn something_left_in_the_background_does_not_hold_up() {
        let begin = Instant::now();
        assert_eq!(hook("sleep 0.6 & echo done").await.unwrap(), "done");
        assert!(begin.elapsed() < Duration::from_millis(500));
    }
}

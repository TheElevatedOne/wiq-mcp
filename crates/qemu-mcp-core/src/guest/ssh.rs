//! Guests with an SSH server. Uses the system's `ssh` with a key and a known-hosts file of
//! its own; the user's `~/.ssh` is not read or changed.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use tokio::process::Command;

use crate::backend::{Backend, on};
use crate::config::{GuestConfig, expand};
use crate::reply::hinted;

#[derive(Clone)]
pub struct Ssh {
    backend: Arc<dyn Backend>,
    config: GuestConfig,
}

impl Ssh {
    pub fn new(backend: Arc<dyn Backend>, config: GuestConfig) -> Self {
        Self { backend, config }
    }

    async fn host(&self) -> Result<String> {
        if let Some(host) = &self.config.host {
            return Ok(host.clone());
        }
        let addresses = on(&self.backend, |b| b.addresses()).await?;
        addresses.into_iter().next().ok_or_else(|| {
            hinted("the VM has no known IP address yet", "wait for it to boot, or set `guest.host` in the config")
        })
    }

    /// `ssh` with everything but the remote command.
    pub async fn command(&self) -> Result<Command> {
        let data = crate::data_dir();
        std::fs::create_dir_all(&data)?;
        let key: PathBuf = expand(self.config.key.as_deref().unwrap_or_default());
        // Without the file ssh would try the user's own keys.
        if !key.is_file() {
            bail!("there is no key {} for the VM. Check `guest.key` in the config", key.display());
        }
        let user = self.config.user.as_deref().unwrap_or("root");
        let mut command = Command::new("ssh");
        command
            .args(["-F", "/dev/null", "-T", "-o", "BatchMode=yes", "-o", "IdentitiesOnly=yes"])
            .args(["-o", "StrictHostKeyChecking=accept-new", "-o", "ConnectTimeout=10"])
            .args(["-o", "ServerAliveInterval=15", "-o", "LogLevel=ERROR"])
            .arg("-o")
            .arg(format!("UserKnownHostsFile=\"{}\"", data.join("known_hosts").display()))
            .arg("-i")
            .arg(key)
            .args(["-p", &self.config.port.to_string()])
            .arg(format!("{user}@{}", self.host().await?))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        Ok(command)
    }

    pub async fn ready(&self) -> bool {
        self.check().await.is_ok()
    }

    /// Logs in. If that does not work, the error is what ssh says about it.
    pub async fn check(&self) -> Result<()> {
        let output = self.output("true").await?;
        if output.code != 0 {
            let said: Vec<String> = output.text().lines().map(|l| l.trim().to_owned()).collect();
            // A key that has changed comes with a long warning, and the reason stands at its end.
            bail!("ssh says: {}", said[said.len().saturating_sub(2)..].join(" "));
        }
        Ok(())
    }

    pub async fn output(&self, remote: &str) -> Result<super::Output> {
        let output = self.command().await?.arg(remote).output().await.context("could not run ssh")?;
        let mut bytes = output.stdout;
        bytes.extend(output.stderr);
        Ok(super::Output { code: output.status.code().unwrap_or(-1), bytes })
    }
}

/// The same command, but it ends in the guest when the connection does: sshd only closes the
/// input of a program, and most programs do not mind. So the input has to stay open until then.
pub fn on_a_leash(line: &str) -> String {
    const WATCH: &str = "exec 3<&0 < /dev/null; { read -r _ <&3; kill -s TERM -- -$$; } > /dev/null 2>&1 & w=$!; \
                         exec 3<&-; sh -c \"$1\"; c=$?; kill $w; exit $c";
    // sshd makes this shell the first of a process group.
    format!("exec sh -c {} sh {}", quote(WATCH), quote(line))
}

/// One word for a POSIX shell.
pub fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn quoting() {
        assert_eq!(super::quote("it's $HOME"), r"'it'\''s $HOME'");
    }
}

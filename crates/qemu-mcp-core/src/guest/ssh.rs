//! Guests with an SSH server. Uses the system's `ssh` with a key and a known-hosts file of
//! its own; the user's `~/.ssh` is not read or changed.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;

use anyhow::{Context, Result};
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
        let user = self.config.user.as_deref().unwrap_or("root");
        let mut command = Command::new("ssh");
        command
            .args(["-F", "/dev/null", "-T", "-o", "BatchMode=yes", "-o", "IdentitiesOnly=yes"])
            .args(["-o", "StrictHostKeyChecking=accept-new", "-o", "ConnectTimeout=10"])
            .args(["-o", "ServerAliveInterval=15", "-o", "LogLevel=ERROR"])
            .arg("-o")
            .arg(format!("UserKnownHostsFile={}", data.join("known_hosts").display()))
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
        match self.command().await {
            Ok(mut command) => command.arg("true").status().await.is_ok_and(|s| s.success()),
            Err(_) => false,
        }
    }

    pub async fn output(&self, remote: &str) -> Result<super::Output> {
        let output = self.command().await?.arg(remote).output().await.context("could not run ssh")?;
        let mut bytes = output.stdout;
        bytes.extend(output.stderr);
        Ok(super::Output { code: output.status.code().unwrap_or(-1), bytes })
    }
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

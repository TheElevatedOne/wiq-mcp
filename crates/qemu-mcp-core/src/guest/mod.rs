//! Ways into a running guest, and one interface over them.

pub mod agent;
pub mod helper;
pub mod ssh;

use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use qemu_mcp_proto::{FileDone, FileEntry, Info, JobInfo, Op, PORT_NAME, Shell, script_command, windows_script};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Mutex, watch};

use crate::backend::{Backend, on};
use crate::config::{Channel, Os, VmConfig};
use crate::reply::hinted;
use agent::Agent;
use helper::{Event, Helper};
use ssh::Ssh;

pub struct Output {
    pub code: i32,
    pub bytes: Vec<u8>,
}

impl Output {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).replace("\r\n", "\n")
    }

    /// The output of a command that has to succeed.
    pub fn ok(self, what: &str) -> Result<String> {
        if self.code == 0 {
            return Ok(self.text());
        }
        bail!("{what} failed with exit code {}: {}", self.code, tail(self.text().trim(), 600))
    }
}

pub fn tail(text: &str, characters: usize) -> String {
    let count = text.chars().count();
    if count <= characters {
        return text.to_owned();
    }
    format!("…{}", text.chars().skip(count - characters).collect::<String>())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum RunAs {
    /// The signed-in user with normal rights.
    User,
    /// The signed-in user as administrator.
    #[default]
    Admin,
    /// SYSTEM on Windows, root on Linux. Runs outside of the desktop.
    System,
}

#[derive(Debug, Clone)]
pub struct Script {
    pub text: String,
    pub args: Vec<String>,
    pub shell: Shell,
    pub run_as: RunAs,
    pub cwd: Option<String>,
}

impl Script {
    pub fn powershell(text: impl Into<String>) -> Self {
        Self { text: text.into(), args: Vec::new(), shell: Shell::Powershell, run_as: RunAs::Admin, cwd: None }
    }

    pub fn as_system(mut self) -> Self {
        self.run_as = RunAs::System;
        self
    }
}

/// A command that runs in the guest.
#[derive(Clone)]
pub enum Remote {
    /// The helper runs it and keeps its output.
    Helper(u32),
    /// A task in this process waits for it.
    Local { state: watch::Receiver<LocalJob>, stop: Arc<tokio::task::AbortHandle> },
}

#[derive(Clone, Default)]
pub struct LocalJob {
    pub output: Vec<u8>,
    pub code: Option<i32>,
    pub error: Option<String>,
}

impl LocalJob {
    /// The program goes on although its output is no longer kept.
    fn keep(&mut self, part: &[u8]) {
        let room = MOST_OUTPUT.saturating_sub(self.output.len());
        self.output.extend_from_slice(&part[..part.len().min(room)]);
        if room > 0 && part.len() >= room {
            self.output.extend_from_slice(LEFT_OUT);
        }
    }
}

/// A program in a loop can print gigabytes.
const MOST_OUTPUT: usize = 64 << 20;
const LEFT_OUT: &[u8] = b"\n[the rest of the output was left out]\n";

/// Which bytes of a file.
#[derive(Clone, Copy)]
enum Part {
    All,
    First(u64),
    /// Or a few more, if the file grows meanwhile.
    Last(u64),
}

pub struct JobState {
    pub running: bool,
    pub code: Option<i32>,
    pub output_bytes: u64,
}

pub struct Guest {
    pub backend: Arc<dyn Backend>,
    pub config: VmConfig,
    helper: Mutex<Option<Arc<Helper>>>,
}

impl Guest {
    pub fn new(backend: Arc<dyn Backend>, config: VmConfig) -> Self {
        Self { backend, config, helper: Mutex::new(None) }
    }

    pub fn agent(&self) -> Agent {
        Agent(self.backend.clone())
    }

    pub fn ssh(&self) -> Ssh {
        Ssh::new(self.backend.clone(), self.config.guest.clone())
    }

    /// The connection to the helper, opened when it is needed.
    pub async fn helper(&self) -> Result<Arc<Helper>> {
        self.helper_within(Duration::from_secs(6)).await
    }

    pub async fn helper_within(&self, patience: Duration) -> Result<Arc<Helper>> {
        if self.config.channel() != Channel::Helper {
            return Err(hinted(
                "this needs the guest helper, which this VM is not set up for",
                "use `run`, or `screenshot` with `mouse` and `keyboard`",
            ));
        }
        let mut slot = self.helper.lock().await;
        if let Some(helper) = slot.as_ref().filter(|h| h.is_alive()) {
            return Ok(helper.clone());
        }
        *slot = None;
        let connected = async {
            // Others wait for the lock meanwhile, so a hypervisor that hangs must not keep it.
            let opening = on(&self.backend, |b| b.open_channel(PORT_NAME));
            let io =
                tokio::time::timeout(Duration::from_secs(30), opening).await.context("no answer from libvirt")??;
            Helper::connect(io, patience).await
        };
        match connected.await {
            Ok(helper) => {
                *slot = Some(helper.clone());
                Ok(helper)
            }
            Err(e) => Err(hinted(
                format!("no connection to the guest helper: {e:#}"),
                "take a screenshot to see the state of the guest. If the helper was never installed, run \
                 `qemu-mcp setup <vm>` in a terminal; `qemu-mcp doctor <vm>` names what is missing",
            )),
        }
    }

    pub async fn helper_connected(&self) -> Option<Arc<Helper>> {
        self.helper.lock().await.clone().filter(|h| h.is_alive())
    }

    /// Closes the channel, also for forwards and calls that still use it. Has to happen before a
    /// save, so that no half message is saved.
    pub async fn disconnect(&self) {
        if let Some(helper) = self.helper.lock().await.take() {
            helper.close().await;
        }
    }

    /// Whether the guest can take commands.
    pub async fn ready(&self) -> bool {
        match self.config.channel() {
            Channel::Helper => self.helper_within(Duration::from_secs(2)).await.is_ok(),
            Channel::Agent => self.agent().ping().await,
            Channel::Ssh => self.ssh().ready().await,
            Channel::None => true,
        }
    }

    pub async fn sync_clock(&self) -> Result<()> {
        if let Ok(helper) = self.helper().await {
            let now = chrono::Utc::now().timestamp_millis();
            return helper.ask::<()>(Op::SetClock { unix_ms: now }).await;
        }
        match self.config.channel() {
            Channel::Ssh => {
                let now = chrono::Utc::now().timestamp();
                let line = format!("[ \"$(id -u)\" = 0 ] || s='sudo -n'; $s date -s @{now}");
                self.ssh().output(&line).await?.ok("setting the clock").map(drop)
            }
            Channel::None => bail!("there is no way into the guest"),
            _ => self.agent().set_clock().await,
        }
    }

    pub async fn info(&self) -> Result<Info> {
        self.helper().await?.ask(Op::Info).await
    }

    // ---------------------------------------------------------------- commands

    pub async fn start(&self, script: Script) -> Result<Remote> {
        let windows = self.config.os == Os::Windows;
        let by_agent = match self.config.channel() {
            Channel::None => {
                return Err(hinted(
                    "there is no way to run commands in this VM",
                    "set `guest.channel` in the config, or use `keyboard`",
                ));
            }
            Channel::Agent => true,
            Channel::Helper => script.run_as == RunAs::System,
            Channel::Ssh => false,
        };
        if by_agent {
            let agent = self.agent();
            if !agent.ping().await {
                return Err(match windows {
                    true => hinted(
                        "the QEMU guest agent does not answer, and only it can run commands as SYSTEM",
                        "run it as admin. `Restart-Service QEMU-GA`, also as admin, brings back an agent that hangs; if there \
                         is none, the user has to repeat `qemu-mcp setup <vm>`",
                    ),
                    false => hinted(
                        "the QEMU guest agent does not answer",
                        "take a screenshot to see whether the guest has started. It needs the package qemu-guest-agent",
                    ),
                });
            }
            let user = self.config.guest.user.clone();
            return Ok(local(async move { by_agent_run(agent, script, windows, user).await }));
        }
        if self.config.channel() == Channel::Ssh {
            let mut command = self.ssh().command().await?;
            command.arg(ssh::on_a_leash(&posix_line(&script))).stdin(std::process::Stdio::piped());
            return Ok(stream(command));
        }
        let info: JobInfo = self
            .helper()
            .await?
            .ask(Op::JobStart {
                command: script.text,
                args: script.args,
                shell: script.shell,
                limited: script.run_as == RunAs::User,
                cwd: script.cwd,
                env: Default::default(),
            })
            .await?;
        Ok(Remote::Helper(info.job))
    }

    /// State after at most `wait`, earlier if the command ends.
    pub async fn job_state(&self, remote: &Remote, wait: Duration) -> Result<JobState> {
        match remote {
            Remote::Helper(job) => {
                let deadline = Instant::now() + wait;
                loop {
                    let left = deadline.saturating_duration_since(Instant::now());
                    // Short questions, so that a guest that hangs is noticed.
                    let wait_ms = left.min(Duration::from_secs(10)).as_millis() as u64;
                    let ask = self.helper().await?;
                    let answer = ask.ask::<JobInfo>(Op::JobWait { job: *job, wait_ms });
                    let info = tokio::time::timeout(Duration::from_secs(30), answer)
                        .await
                        .context("the helper stopped answering. Take a screenshot to see why")??;
                    if !info.running || Instant::now() >= deadline {
                        return Ok(JobState {
                            running: info.running,
                            code: info.exit_code,
                            output_bytes: info.output_bytes,
                        });
                    }
                }
            }
            Remote::Local { state, .. } => {
                let mut state = state.clone();
                let done = |s: &LocalJob| s.code.is_some() || s.error.is_some();
                // The task ends without a result when it is stopped.
                let stopped = matches!(tokio::time::timeout(wait, state.wait_for(done)).await, Ok(Err(_)));
                let now = state.borrow();
                if let Some(error) = &now.error {
                    bail!("{error}");
                }
                Ok(JobState {
                    running: now.code.is_none() && !stopped,
                    code: now.code,
                    output_bytes: now.output.len() as u64,
                })
            }
        }
    }

    /// Output from `offset` on, but only so much at once that it fits into memory.
    pub async fn job_output(&self, remote: &Remote, offset: u64) -> Result<Vec<u8>> {
        match remote {
            Remote::Helper(job) => {
                let mut exchange = self.helper().await?.open(Op::JobOutput { job: *job, offset }).await?;
                let mut output = Vec::new();
                loop {
                    match exchange.next().await? {
                        Event::Bytes(bytes) => output.extend(bytes),
                        Event::End => {}
                        Event::Done(_) => return Ok(output),
                    }
                    if output.len() >= MOST_OUTPUT {
                        return Ok(output);
                    }
                }
            }
            Remote::Local { state, .. } => {
                let state = state.borrow();
                Ok(state.output.get(offset as usize..).unwrap_or_default().to_vec())
            }
        }
    }

    pub async fn job_kill(&self, remote: &Remote) -> Result<()> {
        match remote {
            Remote::Helper(job) => self.helper().await?.ask(Op::JobKill { job: *job }).await,
            Remote::Local { stop, .. } => {
                stop.abort();
                Ok(())
            }
        }
    }

    /// Runs a command to its end.
    pub async fn run(&self, script: Script, timeout: Duration) -> Result<Output> {
        let remote = self.start(script).await?;
        let state = self.job_state(&remote, timeout).await?;
        if state.running {
            let _ = self.job_kill(&remote).await;
            bail!("the command did not end within {} s and was stopped", timeout.as_secs());
        }
        Ok(Output { code: state.code.unwrap_or(-1), bytes: self.job_output(&remote, 0).await? })
    }

    // ---------------------------------------------------------------- files

    /// Copies a file out of the guest and returns its size and SHA-256.
    pub async fn pull(&self, from: &str, to: &Path) -> Result<FileDone> {
        if let Some(folder) = to.parent() {
            std::fs::create_dir_all(folder)?;
        }
        let part = to.with_file_name(format!("{}.part", to.file_name().unwrap_or_default().to_string_lossy()));
        let mut file = std::fs::File::create(&part).with_context(|| format!("cannot write {}", part.display()))?;
        let result = self.read_file(from, None, |bytes| Ok(file.write_all(bytes)?)).await;
        drop(file);
        match result {
            Ok(done) => {
                std::fs::rename(&part, to)?;
                Ok(done)
            }
            Err(e) => {
                let _ = std::fs::remove_file(&part);
                Err(e)
            }
        }
    }

    /// The whole file, or its first `max` bytes.
    pub async fn read_file(
        &self,
        path: &str,
        max: Option<u64>,
        each: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<FileDone> {
        self.read_part(path, max.map_or(Part::All, Part::First), each).await
    }

    /// The last `max` bytes of a file, or all of it.
    pub async fn read_end(&self, path: &str, max: usize) -> Result<Vec<u8>> {
        // Two at a time, because in UTF-16 a character has at least so many.
        let surplus = |have: usize| have.saturating_sub(max).next_multiple_of(2).min(have);
        let mut end = Vec::new();
        self.read_part(path, Part::Last(max as u64), |part| {
            end.extend_from_slice(part);
            if end.len() > 2 * max {
                end.drain(..surplus(end.len()));
            }
            Ok(())
        })
        .await?;
        end.drain(..surplus(end.len()));
        Ok(end)
    }

    /// The size as the folder has it. In Windows that is an old one while a program writes.
    async fn size(&self, path: &str) -> Result<u64> {
        let at = path.rfind(['/', '\\']).map_or(0, |at| at + 1);
        let (folder, name) = path.split_at(at);
        let found = self.list(if folder.is_empty() { "." } else { folder }, Some(name), false, 1).await?;
        Ok(found.first().with_context(|| format!("the guest has no {path}"))?.size)
    }

    async fn read_part(&self, path: &str, part: Part, mut each: impl FnMut(&[u8]) -> Result<()>) -> Result<FileDone> {
        let mut hash = Sha256::new();
        let mut size = 0u64;
        let mut take = |bytes: &[u8]| {
            hash.update(bytes);
            size += bytes.len() as u64;
            each(bytes)
        };
        match self.config.channel() {
            Channel::Helper => {
                let (offset, max) = match part {
                    Part::All => (0, None),
                    Part::First(max) => (0, Some(max)),
                    Part::Last(max) => (self.size(path).await?.saturating_sub(max) & !1, None),
                };
                let op = Op::FileRead { path: path.into(), offset, max };
                let mut exchange = self.helper().await?.open(op).await?;
                let sent: FileDone = loop {
                    match exchange.next().await? {
                        Event::Bytes(bytes) => take(&bytes)?,
                        Event::End => {}
                        Event::Done(value) => break serde_json::from_value(value)?,
                    }
                };
                let sha256 = hex(&hash.finalize());
                if sent.sha256 != sha256 {
                    bail!("{path} was damaged on its way out of the VM");
                }
                Ok(FileDone { size, sha256 })
            }
            Channel::Agent => {
                self.agent().read(path, part, take).await?;
                Ok(FileDone { size, sha256: hex(&hash.finalize()) })
            }
            Channel::Ssh => {
                let mut command = self.ssh().command().await?;
                let program = match part {
                    Part::All => "cat".to_owned(),
                    Part::First(max) => format!("head -c {max}"),
                    Part::Last(max) => format!("tail -c {max}"),
                };
                let mut child = command.arg(format!("{program} -- {}", ssh::quote(path))).spawn()?;
                let mut out = child.stdout.take().context("no output")?;
                let mut buffer = vec![0; 256 * 1024];
                loop {
                    match out.read(&mut buffer).await? {
                        0 => break,
                        n => take(&buffer[..n])?,
                    }
                }
                let rest = child.wait_with_output().await?;
                if !rest.status.success() {
                    bail!("cannot read {path}: {}", String::from_utf8_lossy(&rest.stderr).trim());
                }
                Ok(FileDone { size, sha256: hex(&hash.finalize()) })
            }
            Channel::None => bail!("there is no way to read files of this VM"),
        }
    }

    pub async fn push(&self, from: &Path, to: &str) -> Result<FileDone> {
        let file = std::fs::File::open(from).with_context(|| format!("cannot read {}", from.display()))?;
        self.write_file(to, file).await
    }

    pub async fn write_file(&self, path: &str, mut source: impl Read + Send) -> Result<FileDone> {
        let mut hash = Sha256::new();
        let mut size = 0u64;
        let mut fill = |buffer: &mut [u8]| -> Result<usize> {
            let n = source.read(buffer)?;
            hash.update(&buffer[..n]);
            size += n as u64;
            Ok(n)
        };
        match self.config.channel() {
            Channel::Helper => {
                let mut exchange = self.helper().await?.open(Op::FileWrite { path: path.into() }).await?;
                let mut buffer = vec![0; 512 * 1024];
                loop {
                    let n = fill(&mut buffer)?;
                    if n == 0 {
                        break;
                    }
                    exchange.send(&buffer[..n]).await?;
                    // A disk that is full or a name that is not allowed shows early.
                    if let Some(Event::Done(_)) = exchange.arrived()? {
                        bail!("the helper did not take all of {path}");
                    }
                }
                exchange.finish_sending().await?;
                let written: FileDone = loop {
                    if let Event::Done(value) = exchange.next().await? {
                        break serde_json::from_value(value)?;
                    }
                };
                let sha256 = hex(&hash.finalize());
                if written.sha256 != sha256 {
                    bail!("{path} was damaged on its way into the VM");
                }
                Ok(FileDone { size, sha256 })
            }
            Channel::Agent => {
                self.agent().write(path, fill).await?;
                Ok(FileDone { size, sha256: hex(&hash.finalize()) })
            }
            Channel::Ssh => {
                let mut command = self.ssh().command().await?;
                let folder = path.rsplit_once('/').map(|(f, _)| f).filter(|f| !f.is_empty()).unwrap_or(".");
                command.arg(format!("mkdir -p -- {} && cat > {}", ssh::quote(folder), ssh::quote(path)));
                let mut child = command.stdin(std::process::Stdio::piped()).spawn()?;
                let mut stdin = child.stdin.take().context("no input")?;
                let mut buffer = vec![0; 256 * 1024];
                loop {
                    let n = fill(&mut buffer)?;
                    // If the other side has given up, it says why.
                    if n == 0 || stdin.write_all(&buffer[..n]).await.is_err() {
                        break;
                    }
                }
                drop(stdin);
                let done = child.wait_with_output().await?;
                if !done.status.success() {
                    bail!("cannot write {path}: {}", String::from_utf8_lossy(&done.stderr).trim());
                }
                Ok(FileDone { size, sha256: hex(&hash.finalize()) })
            }
            Channel::None => bail!("there is no way to write files into this VM"),
        }
    }

    pub async fn list(&self, path: &str, pattern: Option<&str>, recursive: bool, max: usize) -> Result<Vec<FileEntry>> {
        if self.config.channel() == Channel::Helper {
            let op = Op::FileList { path: path.into(), pattern: pattern.map(Into::into), recursive, max };
            return self.helper().await?.ask(op).await;
        }
        if self.config.os == Os::Windows {
            bail!("listing files needs the guest helper. Use `run` with Get-ChildItem");
        }
        let depth = if recursive { "" } else { "-maxdepth 1" };
        let name = pattern.map(|p| format!("-name {}", ssh::quote(p))).unwrap_or_default();
        // The exit code is that of `head`, so ask before whether it can work at all.
        let find = format!(
            "find {path} -maxdepth 0 -printf '' && \
             find {path} -mindepth 1 {depth} {name} -printf '%y\\t%s\\t%T@\\t%p\\n' 2>/dev/null | head -n {max}",
            path = ssh::quote(path)
        );
        let script = Script { text: find, args: Vec::new(), shell: Shell::Cmd, run_as: RunAs::Admin, cwd: None };
        let text = self.run(script, Duration::from_secs(60)).await?.ok("listing files")?;
        Ok(text
            .lines()
            .filter_map(|line| {
                let mut parts = line.splitn(4, '\t');
                Some(FileEntry {
                    dir: parts.next()? == "d",
                    size: parts.next()?.parse().ok()?,
                    modified_ms: (parts.next()?.parse::<f64>().ok()? * 1000.0) as i64,
                    path: parts.next()?.to_owned(),
                })
            })
            .collect())
    }
}

/// Runs a future as a job whose state others can watch.
fn local(work: impl Future<Output = Result<Output>> + Send + 'static) -> Remote {
    let (tx, state) = watch::channel(LocalJob::default());
    let task = tokio::spawn(async move {
        let result = work.await;
        tx.send_modify(|job| match result {
            Ok(output) => {
                job.output = output.bytes;
                job.code = Some(output.code);
            }
            Err(e) => job.error = Some(format!("{e:#}")),
        });
    });
    Remote::Local { state, stop: Arc::new(task.abort_handle()) }
}

/// Runs a local program (ssh) whose output can be read while it runs.
fn stream(mut command: tokio::process::Command) -> Remote {
    let (tx, state) = watch::channel(LocalJob::default());
    let task = tokio::spawn(async move {
        let run = async {
            let mut child = command.spawn().context("could not run ssh")?;
            let (mut out, mut err) =
                (child.stdout.take().context("no output")?, child.stderr.take().context("no output")?);
            let (mut a, mut b) = (vec![0; 64 * 1024], vec![0; 16 * 1024]);
            let (mut out_open, mut err_open) = (true, true);
            while out_open || err_open {
                let part = tokio::select! {
                    n = out.read(&mut a), if out_open => { let n = n?; out_open = n > 0; &a[..n] }
                    n = err.read(&mut b), if err_open => { let n = n?; err_open = n > 0; &b[..n] }
                };
                tx.send_modify(|job| job.keep(part));
            }
            Ok::<i32, anyhow::Error>(child.wait().await?.code().unwrap_or(-1))
        };
        let result = run.await;
        tx.send_modify(|job| match result {
            Ok(code) => job.code = Some(code),
            Err(e) => job.error = Some(format!("{e:#}")),
        });
    });
    Remote::Local { state, stop: Arc::new(task.abort_handle()) }
}

async fn by_agent_run(agent: Agent, script: Script, windows: bool, user: Option<String>) -> Result<Output> {
    let name = format!("qemu-mcp-{:016x}", helper::random());
    if !windows {
        let file = format!("/tmp/{name}");
        // Nobody else in the guest may read it.
        let line = format!("(umask 077; : > {file}); exec > {file} 2>&1\n{}", posix_line(&script));
        let mut args = vec!["/bin/sh".to_owned(), "-c".into(), line];
        if let Some(user) = user.filter(|_| script.run_as == RunAs::User) {
            args.splice(0..0, ["runuser".into(), "-u".into(), user, "--".into()]);
        }
        return agent.run("setsid", &args, &file, &file, windows).await;
    }
    let (shell, text) = match script.shell {
        Shell::None => (Shell::Cmd, batch_line(&script.text, &script.args)),
        shell => (shell, script.text),
    };
    let (extension, text) = windows_script(shell, &text, script.cwd.as_deref());
    let path = format!(r"C:\Windows\Temp\{name}");
    let file = format!("{path}.{extension}");
    let mut source = text.as_bytes();
    agent.write(&file, |buffer| Ok(Read::read(&mut source, buffer)?)).await?;
    let (program, args) = script_command(shell, &file);
    let line = format!("{program} {} > {path}.out 2>&1", args.join(" "));
    agent.run("cmd.exe", &["/d".into(), "/c".into(), line], &format!("{path}.out"), &format!("{path}.*"), windows).await
}

/// A program and its arguments as a line of a batch file.
fn batch_line(program: &str, args: &[String]) -> String {
    let mut line = format!("\"{}\"", program.replace('%', "%%"));
    for arg in args {
        line.push(' ');
        for c in windows_word(arg).chars() {
            match c {
                '%' => line += "%%",
                // Also the quotes, so that they only count for the program.
                '^' | '&' | '|' | '<' | '>' | '(' | ')' | '"' => line.extend(['^', c]),
                c => line.push(c),
            }
        }
    }
    line
}

/// An argument the way programs on Windows take their command line apart.
fn windows_word(word: &str) -> String {
    if !word.is_empty() && !word.contains([' ', '\t', '"']) {
        return word.to_owned();
    }
    let mut text = String::from('"');
    let mut slashes = 0;
    for c in word.chars() {
        match c {
            '\\' => slashes += 1,
            '"' => {
                // Backslashes only count in front of a quote.
                text.extend(std::iter::repeat_n('\\', slashes + 1));
                slashes = 0;
            }
            _ => slashes = 0,
        }
        text.push(c);
    }
    text.extend(std::iter::repeat_n('\\', slashes));
    text.push('"');
    text
}

fn posix_line(script: &Script) -> String {
    let mut line = script.cwd.as_ref().map(|c| format!("cd {} || exit 1\n", ssh::quote(c))).unwrap_or_default();
    if script.shell == Shell::None {
        let words = std::iter::once(&script.text).chain(&script.args).map(|w| ssh::quote(w));
        line += &words.collect::<Vec<_>>().join(" ");
    } else {
        line += &script.text;
    }
    line
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_without_a_shell_is_quoted() {
        let script = Script {
            text: "ls".into(),
            args: vec!["a b".into()],
            shell: Shell::None,
            run_as: RunAs::Admin,
            cwd: Some("/tmp".into()),
        };
        assert_eq!(posix_line(&script), "cd '/tmp' || exit 1\n'ls' 'a b'");
    }

    #[test]
    fn arguments_survive_a_batch_file() {
        let words = [r"C:\a b\", r#"say "hi""#, "50%", "a&b", ""].map(String::from);
        let line = batch_line(r"C:\Program Files\x.exe", &words);
        assert_eq!(line, r#""C:\Program Files\x.exe" ^"C:\a b\\^" ^"say \^"hi\^"^" 50%% a^&b ^"^""#);
    }

    #[test]
    fn tails() {
        assert_eq!(tail("abc", 5), "abc");
        assert_eq!(tail("abcdef", 2), "…ef");
    }
}

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use qemu_mcp_proto::Shell;
use schemars::JsonSchema;
use serde::Deserialize;

use super::Context;
use crate::config::Os;
use crate::guest::{Remote, RunAs, Script, ssh};
use crate::reply::{Reply, from_guest, head, hinted, human_size};
use crate::vm::{Job, Vm};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum ShellArg {
    Powershell,
    /// As in a .cmd file: a percent sign is written %%.
    Cmd,
    /// /bin/sh of a Linux guest.
    Sh,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunArgs {
    vm: Option<String>,
    /// A command or a whole script. It is sent as a file, so quotes need no escaping.
    command: String,
    /// powershell for Windows and sh for Linux by default.
    shell: Option<ShellArg>,
    /// admin by default. system runs outside of the desktop and needs the guest agent.
    #[serde(default)]
    r#as: RunAs,
    cwd: Option<String>,
    /// After this many seconds the command becomes a job, 120 by default, 1500 at most.
    timeout_s: Option<u64>,
    /// Return at once with a job number.
    #[serde(default)]
    background: bool,
}

pub async fn run(cx: &Context, args: RunArgs) -> Result<Reply> {
    let vm = cx.vm(&args.vm)?;
    let shell = match (args.shell, vm.config.os) {
        (Some(ShellArg::Powershell), _) | (None, Os::Windows) => Shell::Powershell,
        _ => Shell::Cmd,
    };
    let script = Script { text: args.command.clone(), args: Vec::new(), shell, run_as: args.r#as, cwd: args.cwd };
    let limit = if args.background { 0 } else { args.timeout_s.unwrap_or(120).min(1500) };
    run_job(cx, &vm, script, &args.command, Duration::from_secs(limit)).await
}

/// Starts a command as a job and returns its output if it ends in time.
async fn run_job(cx: &Context, vm: &Arc<Vm>, script: Script, title: &str, limit: Duration) -> Result<Reply> {
    let remote = vm.guest.start(script).await?;
    let command = head(title.lines().next().unwrap_or_default(), 100);
    let number = {
        let mut state = vm.state();
        let number = state.next_job;
        state.next_job += 1;
        let job = Job { remote: remote.clone(), command, started: Instant::now(), seen: 0, finished: false };
        state.jobs.insert(number, job);
        number
    };
    let reply = follow(cx, vm, number, &remote, limit).await;
    // It has ended and all of its output is in the answer, so nobody will ask for it.
    let jobs = &mut vm.state().jobs;
    if jobs.get(&number).is_some_and(|job| job.finished) {
        jobs.remove(&number);
    }
    reply
}

/// Waits for a job, tells about it now and then, and returns what is new.
async fn follow(cx: &Context, vm: &Arc<Vm>, number: u32, remote: &Remote, limit: Duration) -> Result<Reply> {
    let begin = Instant::now();
    let state = loop {
        let left = limit.saturating_sub(begin.elapsed());
        let state = vm.guest.job_state(remote, left.min(Duration::from_secs(20))).await;
        let state = match state {
            Ok(state) => state,
            Err(e) => {
                if let Some(job) = vm.state().jobs.get_mut(&number) {
                    job.finished = true;
                }
                return Err(e);
            }
        };
        if !state.running || begin.elapsed() >= limit {
            break state;
        }
        cx.progress(format!(
            "Job {number} runs for {} s, {} of output",
            begin.elapsed().as_secs(),
            human_size(state.output_bytes)
        ));
    };
    let offset = vm.state().jobs.get(&number).map_or(0, |j| j.seen);
    let bytes = vm.guest.job_output(remote, offset).await?;
    let seen = offset + bytes.len() as u64;
    let left = state.output_bytes.saturating_sub(seen);
    if let Some(job) = vm.state().jobs.get_mut(&number) {
        job.seen = seen;
        job.finished = !state.running && left == 0;
    }
    let output = String::from_utf8_lossy(&bytes).replace("\r\n", "\n");
    let head = match state.code {
        _ if state.running => {
            format!(
                "Job {number} is still running. job with number={number} returns its new output, wait_for with job_end={number} waits for it."
            )
        }
        Some(0) => "Exit code 0.".to_owned(),
        code => format!("Failed with exit code {}.", code.unwrap_or(-1)),
    };
    let mut reply = Reply::text(head);
    if output.trim().is_empty() {
        reply = reply.and_text(if offset > 0 { "No new output." } else { "No output." });
    } else {
        reply = reply.and_text(from_guest("output", &output));
    }
    if left > 0 {
        let rest = human_size(left);
        reply =
            reply.and_text(format!("Another {rest} of output wait. job with number={number} returns the next part."));
    }
    reply.failed = !state.running && state.code != Some(0);
    Ok(reply)
}

pub fn remote_job(vm: &Vm, number: u32) -> Result<Remote> {
    let state = vm.state();
    let known: Vec<String> = state.jobs.keys().map(u32::to_string).collect();
    match state.jobs.get(&number) {
        Some(job) => Ok(job.remote.clone()),
        None if known.is_empty() => bail!("there is no job {number}, and no other one"),
        None => bail!("there is no job {number}. Known jobs: {}", known.join(", ")),
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum JobAction {
    /// All jobs of this VM.
    #[default]
    List,
    /// State and output since the last question.
    Output,
    Kill,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JobArgs {
    vm: Option<String>,
    /// output if number is given, else list.
    action: Option<JobAction>,
    number: Option<u32>,
    /// Wait up to this many seconds for the end of the job.
    #[serde(default)]
    wait_s: u64,
}

pub async fn job(cx: &Context, args: JobArgs) -> Result<Reply> {
    let vm = cx.vm(&args.vm)?;
    let action = args.action.unwrap_or(if args.number.is_some() { JobAction::Output } else { JobAction::List });
    if let JobAction::List = action {
        let open: Vec<(u32, Remote)> =
            vm.state().jobs.iter().filter(|(_, j)| !j.finished).map(|(n, j)| (*n, j.remote.clone())).collect();
        for (number, remote) in open {
            let ended = vm.guest.job_state(&remote, Duration::ZERO).await.is_ok_and(|now| !now.running);
            if let Some(job) = vm.state().jobs.get_mut(&number) {
                job.finished = ended;
            }
        }
        let state = vm.state();
        let lines = state.jobs.iter().map(|(number, job)| {
            let what = if job.finished { "ended" } else { "running" };
            format!("{number}  {what}  started {} s ago  {}", job.started.elapsed().as_secs(), job.command)
        });
        let text = lines.collect::<Vec<_>>().join("\n");
        return Ok(Reply::text(if text.is_empty() { "No jobs.".into() } else { text }));
    }
    let Some(number) = args.number else { bail!("give the number of the job") };
    let remote = remote_job(&vm, number)?;
    if let JobAction::Kill = action {
        vm.guest.job_kill(&remote).await?;
        if let Some(job) = vm.state().jobs.get_mut(&number) {
            job.finished = true;
        }
        return Ok(Reply::text(format!("Job {number} was stopped, with the programs it had started.")));
    }
    follow(cx, &vm, number, &remote, Duration::from_secs(args.wait_s.min(1500))).await
}

// -------------------------------------------------------------------- processes

#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum ProcessAction {
    #[default]
    List,
    /// With everything it has started.
    Kill,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProcessesArgs {
    vm: Option<String>,
    #[serde(default)]
    action: ProcessAction,
    /// For list: part of the name or command line. For kill: ID or exact name.
    process: Option<String>,
}

pub async fn processes(cx: &Context, args: ProcessesArgs) -> Result<Reply> {
    let vm = cx.vm(&args.vm)?;
    let windows = vm.config.os == Os::Windows;
    let wait = Duration::from_secs(60);
    if let ProcessAction::Kill = args.action {
        let Some(process) = &args.process else { bail!("name the process to kill") };
        let text = match (windows, process.parse::<u32>().is_ok()) {
            (true, true) => format!("taskkill.exe /T /F /PID {process}"),
            (true, false) if process.contains('.') => format!("taskkill.exe /T /F /IM {}", ps_quote(process)),
            (true, false) => format!("taskkill.exe /T /F /IM {}", ps_quote(&format!("{process}.exe"))),
            (false, true) => format!("kill {process}"),
            (false, false) => format!("pkill -x {}", ssh::quote(process)),
        };
        let output = vm.guest.run(script_for(&vm, text), wait).await?.ok("ending the process")?;
        return Ok(Reply::text(from_guest("result", &output)));
    }
    let text = if windows {
        "Get-CimInstance Win32_Process | Sort-Object ProcessId | ForEach-Object { '{0}\t{1}\t{2:n0} MB\t{3}\t{4}' -f \
         $_.ProcessId, $_.ParentProcessId, ($_.WorkingSetSize / 1MB), $_.Name, $_.CommandLine }"
    } else {
        "ps -eo pid=,ppid=,rss=,comm=,args="
    };
    let output = vm.guest.run(script_for(&vm, text), wait).await?.ok("listing the processes")?;
    let filter = args.process.unwrap_or_default().to_lowercase();
    let lines: Vec<&str> = output.lines().filter(|l| l.to_lowercase().contains(&filter)).collect();
    if lines.is_empty() {
        return Ok(Reply::text(format!("No process matches \"{filter}\".")));
    }
    let head = "ID, parent, memory, name, command line";
    Ok(Reply::text(format!("{} processes: {head}", lines.len())).and_text(from_guest("processes", &lines.join("\n"))))
}

pub async fn process_exists(vm: &Vm, process: &str) -> Result<bool> {
    let text = match (vm.config.os == Os::Windows, process.parse::<u32>().is_ok()) {
        (true, true) => format!("if (Get-Process -Id {process} -ErrorAction SilentlyContinue) {{ 'yes' }}"),
        (true, false) => {
            let name = process.to_lowercase();
            let name = name.strip_suffix(".exe").unwrap_or(&name);
            format!("if (Get-Process -Name {} -ErrorAction SilentlyContinue) {{ 'yes' }}", ps_quote(name))
        }
        (false, true) => format!("kill -0 {process} 2>/dev/null && echo yes; true"),
        (false, false) => format!("pgrep -x {} >/dev/null && echo yes; true", ssh::quote(process)),
    };
    let output = vm.guest.run(script_for(vm, text), Duration::from_secs(60)).await?;
    Ok(output.text().contains("yes"))
}

pub fn script_for(vm: &Vm, text: impl Into<String>) -> Script {
    let mut script = Script::powershell(text);
    if vm.config.os != Os::Windows {
        script.shell = Shell::Cmd;
    }
    script
}

/// One string for PowerShell.
pub fn ps_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

// -------------------------------------------------------------------- software

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum SoftwareAction {
    Search,
    Install,
    Upgrade,
    /// What is installed.
    List,
    Uninstall,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SoftwareArgs {
    vm: Option<String>,
    action: SoftwareAction,
    /// What to search for, or exact winget IDs such as "WiresharkFoundation.Wireshark",
    /// separated by spaces.
    package: Option<String>,
}

pub async fn software(cx: &Context, args: SoftwareArgs) -> Result<Reply> {
    let vm = cx.vm(&args.vm)?;
    if vm.config.os != Os::Windows {
        return Err(hinted("winget only exists on Windows", "use run with the package manager of this guest"));
    }
    let package = args.package.unwrap_or_default();
    if package.is_empty() && !matches!(args.action, SoftwareAction::List | SoftwareAction::Upgrade) {
        bail!("name the package");
    }
    let quiet = "--accept-source-agreements --disable-interactivity";
    let each = |verb: &str, options: &str| {
        let ids: Vec<String> = package.split_whitespace().map(ps_quote).collect();
        let winget = format!("winget {verb} --exact --id $id {options} {quiet}");
        // winget does not let an administrator install what is meant for one user. For everybody it does.
        format!(
            "$failed = 0\nforeach ($id in @({})) {{\n  \"== $id\"\n  {winget}\n  \
             if ($LASTEXITCODE -eq {FOR_ONE_USER}) {{ {winget} --scope machine }}\n  \
             if ($LASTEXITCODE -ne 0) {{ $failed = $LASTEXITCODE }}\n}}\n$global:LASTEXITCODE = $failed",
            ids.join(", ")
        )
    };
    let text = match args.action {
        SoftwareAction::Search => format!("winget search {} {quiet}", ps_quote(&package)),
        SoftwareAction::List if package.is_empty() => format!("winget list {quiet}"),
        SoftwareAction::List => format!("winget list {} {quiet}", ps_quote(&package)),
        SoftwareAction::Install => each("install", "--silent --accept-package-agreements"),
        SoftwareAction::Upgrade if package.is_empty() => format!("winget upgrade {quiet}"),
        SoftwareAction::Upgrade => each("upgrade", "--silent --accept-package-agreements"),
        SoftwareAction::Uninstall => each("uninstall", "--silent"),
    };
    let title = format!("winget {:?} {package}", args.action).to_lowercase();
    let mut reply = run_job(cx, &vm, Script::powershell(text), &title, Duration::from_secs(1500)).await?;
    for block in &mut reply.blocks {
        if let crate::reply::Block::Text { text } = block {
            *text = narrow(&without_progress_bars(text));
        }
    }
    if reply.failed && args.action == SoftwareAction::Install {
        reply = reply.and_text(
            "Next: some programs can only be installed without administrator rights: \
             run with as=user and `winget install --exact --id ID --silent --accept-package-agreements`",
        );
    }
    Ok(reply)
}

/// APPINSTALLER_CLI_ERROR_INSTALLER_PROHIBITS_ELEVATION and its like, as winget exits with it.
const FOR_ONE_USER: i32 = -1978335107;

/// winget draws its progress with block characters and spinners, one line per step.
fn without_progress_bars(text: &str) -> String {
    let is_noise = |line: &str| {
        let line = line.rsplit('\r').next().unwrap_or(line).trim();
        line.contains(['█', '▒']) || matches!(line, "-" | "\\" | "|" | "/")
    };
    let kept: Vec<&str> = text.lines().filter(|l| !is_noise(l)).collect();
    kept.join("\n")
}

/// winget pads its tables to the longest name of all. That is mostly blanks.
fn narrow(text: &str) -> String {
    let is_ruler = |line: &str| line.len() > 10 && line.bytes().all(|b| b == b'-');
    let columns = |line: &str| line.split("  ").map(str::trim).filter(|c| !c.is_empty()).collect::<Vec<_>>().join("  ");
    text.lines().filter(|l| !is_ruler(l.trim_end())).map(columns).collect::<Vec<_>>().join("\n")
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InstallFileArgs {
    vm: Option<String>,
    /// Installer on the host, relative to the project.
    host_path: String,
    /// Switches in place of the recognised ones.
    args: Option<Vec<String>>,
}

pub async fn install_file(cx: &Context, args: InstallFileArgs) -> Result<Reply> {
    let vm = cx.vm(&args.vm)?;
    if vm.config.os != Os::Windows {
        return Err(hinted("this is for Windows installers", "use file_push and run"));
    }
    let path = cx.readable(&vm, &args.host_path)?;
    let name = path.file_name().context("this is not a file")?.to_string_lossy().into_owned();
    let kind = Installer::recognise(&path)?;
    let remote = format!(r"{}\inbox\{name}", qemu_mcp_proto::GUEST_DIR);
    cx.progress(format!("Copying {name}"));
    vm.guest.push(&path, &remote).await?;
    let file = ps_quote(&remote);
    let words = |words: &[String]| words.iter().map(|w| ps_quote(w)).collect::<Vec<_>>().join(", ");
    let command = match (&args.args, kind) {
        (_, Installer::Msix) => format!("Add-AppxPackage -Path {file}"),
        (given, Installer::Msi) => {
            let switches = given.clone().unwrap_or_else(|| vec!["/qn".into(), "/norestart".into()]);
            start_and_wait("'msiexec.exe'", &format!("'/i', ('\"' + {file} + '\"'), {}", words(&switches)))
        }
        (Some(given), _) if given.is_empty() => start_and_wait(&file, ""),
        (Some(given), _) => start_and_wait(&file, &words(given)),
        (None, kind) => match kind.switches() {
            Some(switches) => start_and_wait(&file, &words(&switches.iter().map(|s| (*s).into()).collect::<Vec<_>>())),
            None => {
                return Err(hinted(
                    format!("{name} was copied to {remote}, but its installer type is unknown"),
                    "call install_file again with args such as [\"/S\"], or use launch and click through it",
                ));
            }
        },
    };
    let mut reply =
        run_job(cx, &vm, Script::powershell(command), &format!("install {name}"), Duration::from_secs(1500)).await?;
    let text = reply.plain();
    if text.contains("exit code 3010") || text.contains("exit code 1641") {
        reply.failed = false;
        reply = reply.and_text("The installation succeeded and needs a restart: guest_reboot.");
    }
    Ok(reply.and_text(format!("Recognised as {kind:?}. The installer stays in {remote}.")))
}

/// `-Wait` would also wait for the program that an installer starts at its end. The handle
/// has to be read before the end, or there is no exit code.
fn start_and_wait(file: &str, list: &str) -> String {
    let list = if list.is_empty() { String::new() } else { format!(" -ArgumentList @({list})") };
    format!(
        "$p = Start-Process -FilePath {file}{list} -PassThru\n$null = $p.Handle\n$p.WaitForExit()\nexit $p.ExitCode"
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Installer {
    Msi,
    Msix,
    Inno,
    Nsis,
    Burn,
    InstallShield,
    Squirrel,
    Unknown,
}

impl Installer {
    fn recognise(path: &Path) -> Result<Self> {
        let extension = path.extension().unwrap_or_default().to_string_lossy().to_lowercase();
        match extension.as_str() {
            "msi" => return Ok(Self::Msi),
            "msix" | "appx" | "msixbundle" | "appxbundle" => return Ok(Self::Msix),
            _ => {}
        }
        // The marks are in the program itself, in front of the packed files.
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut std::io::Read::take(std::fs::File::open(path)?, 8 << 20), &mut bytes)?;
        Ok(Self::from_bytes(&bytes))
    }

    fn from_bytes(bytes: &[u8]) -> Self {
        let has = |mark: &str| {
            let wide: Vec<u8> = mark.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let find = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
            find(mark.as_bytes()) || find(&wide)
        };
        if has("Inno Setup") {
            Self::Inno
        } else if has("NullsoftInst") || has("Nullsoft.NSIS") {
            Self::Nsis
        } else if has(".wixburn") || has("WixBundle") {
            Self::Burn
        } else if has("InstallShield") {
            Self::InstallShield
        } else if has("SquirrelTemp") {
            Self::Squirrel
        } else {
            Self::Unknown
        }
    }

    fn switches(self) -> Option<&'static [&'static str]> {
        Some(match self {
            Self::Inno => &["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/SP-"],
            Self::Nsis => &["/S"],
            Self::Burn => &["/quiet", "/norestart"],
            Self::InstallShield => &["/s", "/w", "/v/qn"],
            Self::Squirrel => &["--silent"],
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installers_are_recognised() {
        let wide: Vec<u8> = "xxInno Setup".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(Installer::from_bytes(&wide), Installer::Inno);
        assert_eq!(Installer::from_bytes(b"..NullsoftInst.."), Installer::Nsis);
        assert_eq!(Installer::from_bytes(b"MZ"), Installer::Unknown);
        assert_eq!(Installer::recognise(Path::new("/x/Setup.MSI")).unwrap(), Installer::Msi);
    }

    #[test]
    fn progress_bars_are_dropped() {
        assert_eq!(without_progress_bars("a\n  ██▒ 3 MB\n -\nb"), "a\nb");
    }

    #[test]
    fn tables_without_padding() {
        let table = "Name           Id              Version\n-------------------------------------\n7-Zip 26  7zip.7zip     26.02";
        assert_eq!(narrow(table), "Name  Id  Version\n7-Zip 26  7zip.7zip  26.02");
    }
}

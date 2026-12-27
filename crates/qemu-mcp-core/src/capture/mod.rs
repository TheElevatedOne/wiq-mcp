//! Recordings of what a device or a program does, with labels that make them readable.

mod changes;
mod labels;
mod network;
mod usbmon;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use qemu_mcp_proto::{GUEST_DIR, Shell};
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::task::AbortHandle;

use crate::config::ImageFormat;
use crate::guest::{Remote, RunAs, Script};
use crate::reply::{hinted, human_size};
use crate::screen::{difference, encode};
use crate::tools::ps_quote;
use crate::vm::Vm;

pub use usbmon::check as check_usbmon;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// USBPcap in the guest: what Windows sees.
    Usb,
    /// usbmon on the Linux host: what reaches the device, including resets.
    UsbHost,
    /// All network traffic of the guest.
    Network,
    /// File, registry and process activity, with Process Monitor.
    FilesRegistry,
    /// A picture of the screen whenever it changes.
    Screen,
}

pub struct Capture {
    pub kind: Kind,
    pub started: Instant,
    /// Files on the host. The first one carries the labels.
    files: Vec<PathBuf>,
    /// Clock of the guest minus clock of the host, in seconds.
    offset: f64,
    marks: usize,
    running: Running,
}

enum Running {
    Usbpcap(Vec<(Remote, String)>),
    Usbmon(usbmon::Recorder),
    Pktmon(String),
    Procmon { program: String, base: String },
    Screen(AbortHandle),
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Running::Screen(task) = self {
            task.abort();
        }
    }
}

impl Capture {
    pub fn describe(&self) -> String {
        format!("{:?} for {} s, {} labels", self.kind, self.started.elapsed().as_secs(), self.marks)
    }

    pub async fn start(vm: &Arc<Vm>, kind: Kind, name: &str, dir: &Path) -> Result<Self> {
        let mut offset = 0.0;
        if !matches!(kind, Kind::UsbHost | Kind::Screen) {
            let before = chrono::Utc::now().timestamp_millis();
            let info = vm.guest.info().await?;
            let after = chrono::Utc::now().timestamp_millis();
            offset = (info.unix_ms - (before + after) / 2) as f64 / 1000.0;
        }
        let base = format!(r"{GUEST_DIR}\captures\{name}");
        if matches!(kind, Kind::Usb | Kind::Network | Kind::FilesRegistry) {
            let folder = format!(r"{GUEST_DIR}\captures");
            let make = format!(
                "New-Item -ItemType Directory -Force -Path {} | Out-Null\n{}",
                ps_quote(&folder),
                remove(&[&format!("{base}.*"), &format!("{base}-hub*")])
            );
            vm.guest.run(Script::powershell(make), Duration::from_secs(30)).await?.ok("creating the folder")?;
        }
        let (files, running) = match kind {
            Kind::Usb => usbpcap(vm, &base, name, dir).await?,
            Kind::UsbHost => {
                let file = dir.join(format!("{name}.pcap"));
                let recorder = usbmon::Recorder::start(&file, vm.watched.clone())?;
                (vec![file], Running::Usbmon(recorder))
            }
            Kind::Network => {
                let etl = format!("{base}.etl");
                let text = format!(
                    "pktmon stop 2>&1 | Out-Null\npktmon start --capture --comp nics --pkt-size 0 --file-size 1024 --file-name {}",
                    ps_quote(&etl)
                );
                vm.guest.run(Script::powershell(text), Duration::from_secs(60)).await?.ok("pktmon start")?;
                (vec![dir.join(format!("{name}.pcapng"))], Running::Pktmon(etl))
            }
            Kind::FilesRegistry => {
                let program = find_procmon(vm).await?;
                let text = format!(
                    "Start-Process -FilePath {} -ArgumentList @('/AcceptEula', '/Quiet', '/Minimized', '/BackingFile', ('\"' + {} + '\"'))\n\
                     Start-Sleep -Seconds 3\nif (-not (Get-Process -Name 'Procmon*')) {{ 'Process Monitor did not start'; exit 1 }}",
                    ps_quote(&program),
                    ps_quote(&format!("{base}.pml"))
                );
                vm.guest.run(Script::powershell(text), Duration::from_secs(60)).await?.ok("Process Monitor")?;
                (vec![dir.join(format!("{name}.csv"))], Running::Procmon { program, base })
            }
            Kind::Screen => {
                let folder = dir.join(name);
                std::fs::create_dir_all(&folder)?;
                (vec![folder.clone()], Running::Screen(film(vm.clone(), folder)))
            }
        };
        Ok(Self { kind, started: Instant::now(), files, offset, marks: 0, running })
    }

    /// Writes a label with the time of the clock that the recording uses.
    pub fn mark(&mut self, label: &str, at: f64) -> Result<()> {
        for file in &self.files {
            labels::append(file, label, at + self.offset)?;
        }
        self.marks += 1;
        Ok(())
    }

    /// Ends the recording and brings its files to the host.
    pub async fn stop(self, vm: &Arc<Vm>) -> Result<String> {
        let long = Duration::from_secs(1200);
        let mut notes = Vec::new();
        match &self.running {
            Running::Usbpcap(parts) => {
                for ((remote, from), to) in parts.iter().zip(&self.files) {
                    vm.guest.job_kill(remote).await?;
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    vm.guest.pull(from, to).await?;
                    let _ = vm.guest.run(Script::powershell(remove(&[from])), Duration::from_secs(30)).await;
                    // A capture without packets is only the header of the file.
                    if parts.len() > 1 && std::fs::metadata(to)?.len() <= 24 {
                        std::fs::remove_file(to)?;
                        let _ = std::fs::remove_file(labels::path(to));
                    }
                }
            }
            Running::Usbmon(recorder) => {
                let packets = recorder.finish()?;
                notes.push(format!("{packets} packets"));
            }
            Running::Pktmon(etl) => {
                let pcap = etl.replace(".etl", ".pcapng");
                let text = format!(
                    "pktmon stop | Out-Null\npktmon etl2pcap {} --out {}\nRemove-Item -LiteralPath {}",
                    ps_quote(etl),
                    ps_quote(&pcap),
                    ps_quote(etl)
                );
                vm.guest.run(Script::powershell(text), long).await?.ok("pktmon stop")?;
                vm.guest.pull(&pcap, &self.files[0]).await?;
                let _ = vm.guest.run(Script::powershell(remove(&[&pcap])), Duration::from_secs(30)).await;
                let file = self.files[0].clone();
                notes.push(match tokio::task::spawn_blocking(move || network::servers(&file)).await? {
                    Ok(text) => text,
                    Err(e) => format!("The recording cannot be summed up: {e:#}"),
                });
            }
            Running::Procmon { program, base } => {
                let text = format!(
                    "$p = {}\nStart-Process -FilePath $p -ArgumentList '/Terminate' -Wait\n\
                     while (Get-Process -Name 'Procmon*') {{ Start-Sleep -Milliseconds 300 }}\n\
                     Start-Process -FilePath $p -Wait -ArgumentList @('/AcceptEula', '/Quiet', '/OpenLog', ('\"' + {} + '\"'), '/SaveApplyFilter', '/SaveAs', ('\"' + {} + '\"'))\n\
                     [int][TimeZoneInfo]::Local.GetUtcOffset([DateTime]::Now).TotalMinutes",
                    ps_quote(program),
                    ps_quote(&format!("{base}.pml")),
                    ps_quote(&format!("{base}.csv"))
                );
                let output = vm.guest.run(Script::powershell(text), long).await?.ok("exporting the recording")?;
                let csv = format!("{base}.csv");
                vm.guest.pull(&csv, &self.files[0]).await?;
                let _ = vm.guest.run(Script::powershell(remove(&[&csv])), Duration::from_secs(30)).await;
                let file = self.files[0].clone();
                notes.push(match tokio::task::spawn_blocking(move || changes::summary(&file)).await? {
                    Ok(text) => text,
                    Err(e) => format!("The recording cannot be summed up: {e:#}"),
                });
                if let Some(minutes) = output.lines().last().and_then(|l| l.trim().parse::<i32>().ok()) {
                    notes.push(labels::in_guest_time(&self.files[0], minutes));
                }
                notes.push(format!("The original is {base}.pml in the VM."));
            }
            Running::Screen(task) => {
                task.abort();
                let pictures = std::fs::read_dir(&self.files[0]).map(|d| d.count()).unwrap_or(0);
                notes.push(format!("{pictures} pictures, named by the time in ms since the start"));
            }
        }
        let mut lines = vec![format!("{:?} capture of {} s:", self.kind, self.started.elapsed().as_secs())];
        for file in self.files.iter().filter(|f| f.exists()) {
            let size = if file.is_dir() { String::new() } else { human_size(std::fs::metadata(file)?.len()) };
            lines.push(format!("{}  {size}", file.display()));
            let labels = labels::path(file);
            if labels.exists() {
                lines.push(format!("{}  labels", labels.display()));
            }
        }
        lines.extend(notes.into_iter().filter(|n| !n.is_empty()));
        Ok(lines.join("\n"))
    }
}

/// A command that removes files of earlier or finished captures from the guest.
fn remove(patterns: &[&str]) -> String {
    let list: Vec<String> = patterns.iter().map(|p| ps_quote(p)).collect();
    format!("Remove-Item -Path {} -Force -ErrorAction SilentlyContinue\nexit 0", list.join(", "))
}

/// One recorder per root hub, because USBPcap cannot tell on which one the device is.
async fn usbpcap(vm: &Arc<Vm>, base: &str, name: &str, dir: &Path) -> Result<(Vec<PathBuf>, Running)> {
    let find = "$p = @(\"$env:ProgramFiles\\USBPcap\\USBPcapCMD.exe\", \"$env:ProgramFiles\\Wireshark\\extcap\\USBPcapCMD.exe\") \
                | Where-Object { Test-Path $_ } | Select-Object -First 1\nif (-not $p) { exit 2 }\n$p\n& $p --extcap-interfaces";
    let output = vm.guest.run(Script::powershell(find), Duration::from_secs(60)).await?;
    let missing = || {
        hinted(
            "USBPcap is not installed in the VM",
            "software install desowin.USBPcap, then guest_reboot. Or use kind=usb_host, which needs nothing in Windows",
        )
    };
    if output.code == 2 {
        return Err(missing());
    }
    let text = output.text();
    let program = text.lines().next().context("no answer from USBPcap")?.trim().to_owned();
    let hubs: Vec<&str> = text
        .lines()
        .filter_map(|l| l.split_once("{value=")?.1.split('}').next())
        .filter(|h| h.contains("USBPcap"))
        .collect();
    if hubs.is_empty() {
        return Err(hinted("USBPcap finds no USB controller", "guest_reboot, because its driver starts with Windows"));
    }
    let mut files = Vec::new();
    let mut parts = Vec::new();
    for (index, hub) in hubs.iter().enumerate() {
        let suffix = if hubs.len() == 1 { String::new() } else { format!("-hub{}", index + 1) };
        let remote_file = format!("{base}{suffix}.pcap");
        let script = Script {
            text: program.clone(),
            args: ["-d", hub, "-o", &remote_file, "-A", "--inject-descriptors"].map(String::from).to_vec(),
            shell: Shell::None,
            run_as: RunAs::Admin,
            cwd: None,
        };
        let remote = vm.guest.start(script).await?;
        if !vm.guest.job_state(&remote, Duration::from_millis(700)).await?.running {
            let output = vm.guest.job_output(&remote, 0).await?;
            bail!("USBPcap ended at once: {}", String::from_utf8_lossy(&output).trim());
        }
        parts.push((remote, remote_file));
        files.push(dir.join(format!("{name}{suffix}.pcap")));
    }
    Ok((files, Running::Usbpcap(parts)))
}

async fn find_procmon(vm: &Arc<Vm>) -> Result<String> {
    let text = "$places = @(\"$env:LOCALAPPDATA\\Microsoft\\WinGet\\Packages\", \"$env:ProgramFiles\\WinGet\\Packages\", 'C:\\Tools', 'C:\\SysinternalsSuite')\n\
                $found = $places | Where-Object { Test-Path $_ } | ForEach-Object { Get-ChildItem $_ -Recurse -Filter 'Procmon64.exe' -ErrorAction SilentlyContinue } | Select-Object -First 1 -ExpandProperty FullName\n\
                if (-not $found) { $found = (Get-Command Procmon64.exe, Procmon.exe -ErrorAction SilentlyContinue | Select-Object -First 1).Source }\n\
                $found\nexit 0";
    let output = vm.guest.run(Script::powershell(text), Duration::from_secs(60)).await?.text();
    match output.trim() {
        "" => Err(hinted(
            "Process Monitor is not installed in the VM",
            "software install Microsoft.Sysinternals.ProcessMonitor, then start the capture again",
        )),
        path => Ok(path.to_owned()),
    }
}

fn film(vm: Arc<Vm>, folder: PathBuf) -> AbortHandle {
    tokio::spawn(async move {
        let begin = Instant::now();
        let mut last = None;
        loop {
            if let Ok(picture) = crate::backend::on(&vm.backend, |b| b.screenshot()).await
                && last.as_ref().is_none_or(|l| difference(l, &picture) > 0.0005)
            {
                if let Ok((bytes, _)) = encode(&picture, ImageFormat::Png) {
                    let _ = std::fs::write(folder.join(format!("{:08}.png", begin.elapsed().as_millis())), bytes);
                }
                last = Some(picture);
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
    .abort_handle()
}

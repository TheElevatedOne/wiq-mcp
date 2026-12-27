use anyhow::{Result, bail};
use schemars::JsonSchema;
use serde::Deserialize;

use super::Context;
use crate::capture::{Capture, Kind};
use crate::config::UsbPattern;
use crate::reply::{Reply, hinted};
use crate::{state_diff as diff, usb as devices};

#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum UsbAction {
    #[default]
    List,
    Attach,
    Detach,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UsbArgs {
    vm: Option<String>,
    #[serde(default)]
    action: UsbAction,
    /// vendor:product such as 045e:028e, vendor alone, part of the name, or a port such as
    /// 1-4. detach without it takes everything back.
    device: Option<String>,
}

pub async fn usb(cx: &Context, args: UsbArgs) -> Result<Reply> {
    match args.action {
        UsbAction::List => {
            let vm = cx.any_vm(&args.vm)?;
            let allowed: Vec<UsbPattern> =
                vm.config.usb.allow.iter().map(|p| UsbPattern::parse(p)).collect::<Result<_>>()?;
            let taken: Vec<_> = vm.state().usb.iter().map(|a| (a.device.bus, a.device.address)).collect();
            let mut lines: Vec<String> = devices::devices()?
                .iter()
                .filter(|d| !d.hub)
                .map(|d| {
                    let state = if taken.contains(&(d.bus, d.address)) {
                        "in the VM"
                    } else if allowed.iter().any(|p| p.matches(d.vendor, d.product)) {
                        "can be attached"
                    } else {
                        "belongs to the host"
                    };
                    format!("{}  {}  port {}  {state}", d.id(), d.name, d.port)
                })
                .collect();
            lines.push(format!(
                "Allowed by the config: {}",
                match vm.config.usb.allow.as_slice() {
                    [] => "nothing".into(),
                    allow => allow.join(", "),
                }
            ));
            Ok(Reply::text(lines.join("\n")))
        }
        UsbAction::Attach => {
            let vm = cx.vm(&args.vm)?;
            let Some(device) = &args.device else { bail!("name the device") };
            let _turn = vm.hardware().await?;
            let attachment = vm.usb_attach(device).await?;
            vm.remember();
            let follow = if vm.config.usb.follow_id_changes {
                " If it returns with another ID, it is attached again by itself."
            } else {
                ""
            };
            Ok(Reply::text(format!(
                "{} {} is in the VM now and gone from the host.{follow}",
                attachment.device.id(),
                attachment.device.name
            )))
        }
        UsbAction::Detach => {
            let vm = cx.vm(&args.vm)?;
            let _turn = vm.hardware().await?;
            let lines = vm.usb_detach(args.device.as_deref()).await?;
            vm.remember();
            if lines.is_empty() {
                return Ok(Reply::text("No such device is in the VM."));
            }
            Ok(Reply::text(lines.join("\n")))
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum CaptureAction {
    Start,
    /// Write a label with the present time into all running captures. Labels that start with
    /// "seen" note what the app shows, others name the change you are about to make.
    Mark,
    Stop,
    List,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CaptureArgs {
    vm: Option<String>,
    action: CaptureAction,
    /// For start.
    kind: Option<Kind>,
    /// Name of the files, for start. mark and stop without it mean all captures.
    name: Option<String>,
    /// For mark, such as "vibration 40%".
    label: Option<String>,
    /// Folder on the host for the files, relative to the project. The captures folder without it.
    host_folder: Option<String>,
}

pub async fn capture(cx: &Context, args: CaptureArgs) -> Result<Reply> {
    let now = chrono::Utc::now().timestamp_micros() as f64 / 1e6;
    let vm = cx.vm(&args.vm)?;
    match args.action {
        CaptureAction::Start => {
            let Some(kind) = args.kind else {
                bail!("choose a kind: usb, usb_host, network, files_registry or screen");
            };
            let name = match args.name {
                Some(name) => name,
                None => {
                    let time = chrono::Local::now().format("%H%M%S");
                    format!("{}-{time}", format!("{kind:?}").to_lowercase())
                }
            };
            if name.is_empty()
                || !name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
                || name.starts_with('.')
            {
                bail!("the name may only contain letters, digits, -, _ and .");
            }
            if vm.state().captures.contains_key(&name) {
                bail!("a capture called {name} is already running");
            }
            let same = vm.state().captures.values().any(|c| c.kind == kind);
            if same {
                bail!("a {kind:?} capture is already running. Stop it first");
            }
            let dir = match &args.host_folder {
                Some(folder) => cx.writable(&vm, &cx.host_path(folder))?,
                None => cx.output_dir(&vm)?,
            };
            std::fs::create_dir_all(&dir)?;
            let files = std::fs::read_dir(&dir)?.flatten().map(|e| e.file_name().to_string_lossy().into_owned());
            let mut same_name = files
                .filter(|f| f.strip_prefix(&name).is_some_and(|rest| rest.is_empty() || rest.starts_with(['.', '-'])));
            if let Some(file) = same_name.next() {
                bail!("{file} from an earlier capture is in {} already. Choose another name", dir.display());
            }
            if matches!(kind, Kind::UsbHost) && vm.state().usb.is_empty() {
                return Err(hinted(
                    "usb_host only records devices that are in the VM, and there is none",
                    "attach the device with usb first. Its next restart is then recorded too",
                ));
            }
            let capture = Capture::start(&vm, kind, &name, &dir).await?;
            vm.state().captures.insert(name.clone(), capture);
            Ok(Reply::text(format!(
                "Recording {name}. Call capture mark before every change, then capture stop. Files go to {}.",
                dir.display()
            )))
        }
        CaptureAction::Mark => {
            let Some(label) = &args.label else { bail!("give a label") };
            let mut state = vm.state();
            if state.captures.is_empty() {
                return Err(hinted("no capture is running", "call capture with action=start"));
            }
            if let Some(name) = &args.name {
                let Some(capture) = state.captures.get_mut(name) else { bail!("no capture called {name} is running") };
                capture.mark(label, now)?;
            } else {
                for capture in state.captures.values_mut() {
                    capture.mark(label, now)?;
                }
            }
            Ok(Reply::text(format!("Marked \"{label}\".")))
        }
        CaptureAction::Stop => {
            let taken: Vec<(String, Capture)> = {
                let mut state = vm.state();
                match &args.name {
                    Some(name) => state.captures.remove_entry(name).into_iter().collect(),
                    None => std::mem::take(&mut state.captures).into_iter().collect(),
                }
            };
            if taken.is_empty() {
                bail!("no such capture is running");
            }
            let mut reply = Reply::default();
            for (name, capture) in taken {
                cx.progress(format!("Stopping {name} and copying its files"));
                match capture.stop(&vm).await {
                    Ok(text) => reply = reply.and_text(text),
                    Err(e) => {
                        reply = reply.and_text(Reply::failure(&e.context(name)).plain());
                        reply.failed = true;
                    }
                }
            }
            Ok(reply)
        }
        CaptureAction::List => {
            let state = vm.state();
            let lines: Vec<String> = state.captures.iter().map(|(n, c)| format!("{n}: {}", c.describe())).collect();
            Ok(Reply::text(if lines.is_empty() { "No capture is running.".into() } else { lines.join("\n") }))
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum DiffAction {
    /// Record the present state under a name.
    Take,
    /// Compare two recorded states.
    Compare,
    List,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StateDiffArgs {
    vm: Option<String>,
    action: DiffAction,
    /// For take, such as "before".
    name: Option<String>,
    /// For compare. "before" by default.
    before: Option<String>,
    /// For compare. The present state, recorded now, by default.
    after: Option<String>,
    /// Folders to look at in place of the usual ones, for take.
    folders: Option<Vec<String>>,
}

pub async fn state_diff(cx: &Context, args: StateDiffArgs) -> Result<Reply> {
    let vm = match args.action {
        DiffAction::List => cx.any_vm(&args.vm)?,
        _ => cx.vm(&args.vm)?,
    };
    let dir = diff::folder(&vm);
    let check = |name: &str| -> Result<()> {
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || "-_".contains(c)) {
            bail!("the name may only contain letters, digits, - and _");
        }
        Ok(())
    };
    let folders = args.folders.unwrap_or_else(|| diff::FOLDERS.map(String::from).to_vec());
    let registry = diff::REGISTRY.map(String::from).to_vec();
    match args.action {
        DiffAction::List => {
            let mut names: Vec<String> = std::fs::read_dir(&dir)
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| Some(e.file_name().to_str()?.strip_suffix(".gz")?.to_owned()))
                .collect();
            names.sort();
            Ok(Reply::text(if names.is_empty() { "Nothing was recorded yet.".into() } else { names.join("\n") }))
        }
        DiffAction::Take => {
            let name = args.name.unwrap_or_else(|| "before".into());
            check(&name)?;
            cx.progress("Reading files and registry of the guest");
            let count = diff::take(&vm, &name, folders, registry).await?;
            Ok(Reply::text(format!("Recorded {count} files and registry values as \"{name}\".")))
        }
        DiffAction::Compare => {
            let before = args.before.unwrap_or_else(|| "before".into());
            check(&before)?;
            let before = dir.join(format!("{before}.gz"));
            if !before.exists() {
                return Err(hinted(
                    "there is nothing to compare with",
                    "call state_diff with action=take before the change",
                ));
            }
            let after = match args.after {
                Some(name) => name,
                None => {
                    cx.progress("Reading files and registry of the guest");
                    diff::take(&vm, "now", folders, registry).await?;
                    "now".into()
                }
            };
            check(&after)?;
            let after = dir.join(format!("{after}.gz"));
            let found = tokio::task::spawn_blocking(move || diff::compare(&before, &after)).await??;
            let (short, all) = diff::report(&found);
            let path =
                cx.output_dir(&vm)?.join(format!("changes-{}.txt", chrono::Local::now().format("%Y%m%d-%H%M%S")));
            std::fs::write(&path, all)?;
            Ok(Reply::text(short).and_text(format!("Full report: {}", path.display())))
        }
    }
}

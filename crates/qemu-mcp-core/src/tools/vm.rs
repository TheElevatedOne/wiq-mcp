use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use schemars::JsonSchema;
use serde::Deserialize;

use super::{Context, run::script_for, screen};
use crate::backend::{Power, on};
use crate::config::{Channel, Guarded, Os};
use crate::reply::{Reply, hinted, human_size};
use crate::vm::{Vm, available_ram};
use crate::{doctor as checks, setup as guest_setup};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StatusArgs {
    /// Only this VM. All of the config without it.
    vm: Option<String>,
}

pub async fn status(cx: &Context, args: StatusArgs) -> Result<Reply> {
    let mut text = format!("RAM available on the host: {}\n", human_size(available_ram().unwrap_or(0)));
    let names = match args.vm {
        Some(name) => vec![name],
        None => {
            // A VM that is in use can have lost its place in the config.
            let mut names: Vec<String> =
                cx.daemon.vms().iter().filter(|vm| vm.in_use()).map(|vm| vm.name.clone()).collect();
            match cx.daemon.config() {
                Ok(config) => names.extend(config.vm.keys().cloned()),
                Err(e) if names.is_empty() => return Err(e),
                Err(e) => text += &format!("The config cannot be used: {e:#}\n"),
            }
            names.sort();
            names.dedup();
            names
        }
    };
    if names.is_empty() {
        bail!("the config has no VM yet: {}", crate::config::Config::path().display());
    }
    for name in names {
        let vm = cx.daemon.vm(Some(&name))?;
        text += &match describe(cx, &vm).await {
            Ok(text) => text,
            Err(e) => format!("\n{name}: {e:#}\n"),
        };
    }
    Ok(Reply::text(text))
}

async fn describe(cx: &Context, vm: &Vm) -> Result<String> {
    let power = on(&vm.backend, |b| b.power()).await?;
    let mut text = format!("\n{}: {power}", vm.name);
    if let Some(bytes) = on(&vm.backend, |b| b.memory_bytes()).await? {
        text += &format!(", {} RAM", human_size(bytes));
    }
    if vm.is_starting_or_saving() {
        text += ", being started or saved right now";
    }
    text.push('\n');
    let helper = vm.guest.helper_connected().await.map(|h| h.version.clone());
    let outdated = vm.in_use() && cx.daemon.config().is_ok_and(|c| c.text != vm.global.text);
    let state = vm.state();
    match &state.holder {
        Some(holder) => {
            let who =
                if holder.session.id == cx.session.id { "this session".into() } else { holder.session.describe() };
            let minutes = (chrono::Utc::now().timestamp() - holder.since) / 60;
            text += &format!("  used by {who} for {minutes} min: {}\n", holder.purpose);
        }
        None if power.is_on() && state.ours.is_none() => text += "  nobody here uses it; somebody else started it\n",
        None => text += "  free\n",
    }
    if !power.is_on() {
        return Ok(text);
    }
    if let Some((at, error)) = &state.save_failed {
        text += &format!("  the last save failed {} min ago: {error}\n", at.elapsed().as_secs() / 60);
    }
    if outdated {
        text += "  the config has changed since. That counts after the next vm_save\n";
    }
    if let Some(version) = helper {
        text += &format!("  helper {version} connected\n");
    }
    for attachment in &state.usb {
        let place =
            if attachment.address.is_some() { "in the VM" } else { "off the bus, attached again when it returns" };
        text += &format!("  USB {} {}: {place}\n", attachment.device.id(), attachment.device.name);
    }
    for (number, job) in state.jobs.iter().filter(|(_, job)| !job.finished) {
        text += &format!("  job {number}, {} s: {}\n", job.started.elapsed().as_secs(), job.command);
    }
    for (name, capture) in &state.captures {
        text += &format!("  capture {name}: {}\n", capture.describe());
    }
    for (port, forward) in &state.forwards {
        text += &format!("  guest port {port} is 127.0.0.1:{} here\n", forward.local);
    }
    if let Some(log) = &state.log {
        text += &format!("  log of this run: {}\n", log.dir.display());
    }
    Ok(text)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StartArgs {
    /// VM from the config. Only needed if there are several.
    vm: Option<String>,
    /// What this session wants to do, for other sessions that are waiting.
    #[serde(default)]
    purpose: String,
}

pub async fn start(cx: &Context, args: StartArgs) -> Result<Reply> {
    let vm = cx.any_vm(&args.vm)?;
    let lines = vm.start(&cx.session, &args.purpose, &cx.progress).await?;
    let reply = Reply::text(lines.join("\n"));
    match screen::settle(&vm, Duration::from_secs(4)).await {
        Ok((picture, _)) => {
            let mut shown = screen::show(cx, &vm, picture, None)?;
            let mut blocks = reply.blocks;
            blocks.append(&mut shown.blocks);
            Ok(Reply { blocks, failed: false })
        }
        Err(e) => Ok(reply.and_text(format!("No screenshot: {e:#}"))),
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SaveArgs {
    vm: Option<String>,
    /// Only give the VM free for another session that is about to use it.
    #[serde(default)]
    leave_running: bool,
}

pub async fn save(cx: &Context, args: SaveArgs) -> Result<Reply> {
    let vm = cx.any_vm(&args.vm)?;
    if args.leave_running {
        vm.check_holder(&cx.session)?;
        let ours = vm.state().ours.is_some();
        vm.release();
        if !ours {
            return Ok(Reply::text(format!(
                "{} is free and keeps running, because somebody else started it.",
                vm.name
            )));
        }
        let when = match vm.global.defaults.idle_save_minutes {
            0 => "It is not saved by itself, because idle_save_minutes is 0.".to_owned(),
            minutes => format!("It is saved after {minutes} min if nobody uses it."),
        };
        return Ok(Reply::text(format!("{} is free and keeps running. {when}", vm.name)));
    }
    cx.take_over(&vm, "Save it anyway").await?;
    Ok(Reply::text(vm.save(&cx.session, &cx.progress).await?.join("\n")))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PauseArgs {
    vm: Option<String>,
    /// true freezes the VM, false lets it continue.
    on: bool,
}

pub async fn pause(cx: &Context, args: PauseArgs) -> Result<Reply> {
    let vm = cx.vm(&args.vm)?;
    let freeze = args.on;
    on(&vm.backend, move |b| b.pause(freeze)).await?;
    if freeze {
        return Ok(Reply::text("Paused. Other tools do not work until vm_pause with on=false."));
    }
    let _ = vm.guest.sync_clock().await;
    Ok(Reply::text("The VM continues."))
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum CheckpointAction {
    Create,
    List,
    /// Needs the user's consent.
    Restore,
    Delete,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CheckpointArgs {
    vm: Option<String>,
    action: CheckpointAction,
    /// Letters, digits, - and _.
    name: Option<String>,
    /// What the VM looks like at this moment, for create.
    #[serde(default)]
    description: String,
}

pub async fn checkpoint(cx: &Context, args: CheckpointArgs) -> Result<Reply> {
    let vm = match args.action {
        CheckpointAction::List => cx.any_vm(&args.vm)?,
        _ => cx.vm(&args.vm)?,
    };
    if vm.backend.libvirt().is_none() {
        bail!("checkpoints need backend = \"libvirt\"");
    }
    if let CheckpointAction::List = args.action {
        let found = on(&vm.backend, |b| b.libvirt().unwrap().checkpoints()).await?;
        if found.is_empty() {
            return Ok(Reply::text(format!("{} has no checkpoints.", vm.name)));
        }
        let lines = found.iter().map(|c| {
            let time = chrono::DateTime::from_timestamp(c.created, 0)
                .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
                .unwrap_or_default();
            format!("{}{}  {time}  {}", c.name, if c.current { " (current)" } else { "" }, c.description)
        });
        return Ok(Reply::text(lines.collect::<Vec<_>>().join("\n")));
    }
    let Some(name) = args.name else { bail!("name the checkpoint") };
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || "-_".contains(c)) {
        bail!("the name of a checkpoint may only contain letters, digits, - and _");
    }
    let begin = Instant::now();
    match args.action {
        CheckpointAction::Create => {
            if !vm.state().usb.is_empty() {
                return Err(hinted(
                    "a USB device is attached, and it cannot be part of a checkpoint",
                    "detach it with usb, create the checkpoint, then attach it again",
                ));
            }
            let captures = vm.state().captures.len();
            if captures > 0 {
                bail!("stop the running captures first");
            }
            // No device may come into the VM meanwhile, and no save may begin.
            let _turn = vm.hardware().await?;
            cx.progress("Writing disk and memory. The VM stands still meanwhile");
            vm.guest.disconnect().await;
            let (id, description) = (name.clone(), args.description);
            on(&vm.backend, move |b| b.libvirt().unwrap().checkpoint_create(&id, &description)).await?;
            let _ = vm.guest.sync_clock().await;
            Ok(Reply::text(format!("Checkpoint {name} was created in {} s.", begin.elapsed().as_secs())))
        }
        CheckpointAction::Restore => {
            let question = format!(
                "Put the virtual machine {} back to the checkpoint \"{name}\"? Everything done in it since then is lost.",
                vm.name
            );
            cx.consent(&vm, Guarded::CheckpointRestore, question).await?;
            let _ = vm.usb_detach(None).await;
            vm.guest.disconnect().await;
            let id = name.clone();
            on(&vm.backend, move |b| b.libvirt().unwrap().checkpoint_restore(&id)).await?;
            // The VM may have got a new number, and jobs of the old time are gone.
            let run_id = on(&vm.backend, |b| b.run_id()).await?;
            {
                let mut state = vm.state();
                state.jobs.clear();
                state.captures.clear();
                state.pipes.clear();
                if state.ours.is_some() {
                    state.ours = run_id;
                }
            }
            vm.remember();
            let lines = vm.start(&cx.session, "", &cx.progress).await?;
            let reply = Reply::text(format!("{} is back at the checkpoint {name}.\n{}", vm.name, lines.join("\n")));
            screen::look(cx, &vm, reply).await
        }
        CheckpointAction::Delete => {
            cx.progress("Merging the checkpoint into the disk");
            let id = name.clone();
            on(&vm.backend, move |b| b.libvirt().unwrap().checkpoint_delete(&id)).await?;
            Ok(Reply::text(format!("Checkpoint {name} was deleted. The VM itself has not changed.")))
        }
        CheckpointAction::List => unreachable!(),
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NetworkArgs {
    vm: Option<String>,
    on: bool,
}

pub async fn network(cx: &Context, args: NetworkArgs) -> Result<Reply> {
    let vm = cx.vm(&args.vm)?;
    if !args.on && vm.config.channel() == Channel::Ssh {
        bail!("this VM is reached over its network, so it cannot be turned off");
    }
    let up = args.on;
    on(&vm.backend, move |b| b.set_network(up)).await?;
    Ok(Reply::text(if up {
        "The network cable is plugged in."
    } else {
        "The network cable is pulled. This stays so after vm_save, until vm_network with on=true."
    }))
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum PowerAction {
    /// Ask the guest to shut down.
    Shutdown,
    /// Cut the power. Unsaved work is lost.
    PowerOff,
    /// Delete the saved state, so that the next start boots.
    DiscardSavedState,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PowerArgs {
    vm: Option<String>,
    action: PowerAction,
}

pub async fn power(cx: &Context, args: PowerArgs) -> Result<Reply> {
    let vm = cx.any_vm(&args.vm)?;
    cx.take_over(&vm, "Go on anyway").await?;
    let power = on(&vm.backend, |b| b.power()).await?;
    if vm.state().holder.is_some() || power.is_on() {
        vm.check_holder(&cx.session)?;
    }
    let starts = vm.starts();
    let lines = match args.action {
        PowerAction::Shutdown => {
            ask_for_foreign(cx, &vm, "Shut down").await?;
            vm.turn_off(&cx.session, false, &cx.progress).await?
        }
        PowerAction::PowerOff => {
            let question = format!("Cut the power of the virtual machine {}? Unsaved work in it is lost.", vm.name);
            cx.consent(&vm, Guarded::PowerOff, question).await?;
            vm.turn_off(&cx.session, true, &cx.progress).await?
        }
        PowerAction::DiscardSavedState => {
            if power != (Power::Off { saved: true }) {
                bail!("{} has no saved state: {power}", vm.name);
            }
            let question = format!(
                "Delete the saved state of the virtual machine {}? Programs that are open in it are lost, and it boots next time.",
                vm.name
            );
            cx.consent(&vm, Guarded::DiscardSavedState, question).await?;
            vm.discard_saved_state(&cx.session, starts).await?;
            vec![format!("{} will boot at the next vm_start.", vm.name)]
        }
    };
    Ok(Reply::text(lines.join("\n")))
}

/// A VM that this program did not start belongs to the user, with everything open in it.
async fn ask_for_foreign(cx: &Context, vm: &Vm, what: &str) -> Result<()> {
    if vm.is_our_run().await? || !on(&vm.backend, |b| b.power()).await?.is_on() {
        return Ok(());
    }
    let question = format!("{what} the virtual machine {}? It was started by somebody else, not by qemu-mcp.", vm.name);
    cx.consent(vm, Guarded::PowerOff, question).await
}

/// Seconds since the guest has booted.
async fn uptime(vm: &Vm) -> Option<u64> {
    if vm.config.channel() == Channel::Helper {
        return vm.guest.info().await.ok().map(|i| i.uptime_s);
    }
    let text = match vm.config.os {
        Os::Windows => "[int]((Get-Date) - (Get-CimInstance Win32_OperatingSystem).LastBootUpTime).TotalSeconds",
        _ => "cut -d. -f1 /proc/uptime",
    };
    let output = vm.guest.run(script_for(vm, text), Duration::from_secs(20)).await.ok()?;
    output.text().trim().parse().ok()
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RebootArgs {
    vm: Option<String>,
}

pub async fn reboot(cx: &Context, args: RebootArgs) -> Result<Reply> {
    let vm = cx.vm(&args.vm)?;
    ask_for_foreign(cx, &vm, "Restart").await?;
    if !vm.state().usb.is_empty() {
        cx.progress("USB devices stay in the VM and are found again after the restart");
    }
    let command = match vm.config.os {
        Os::Windows => "shutdown.exe /r /t 1 /f",
        _ => "systemctl reboot || reboot",
    };
    let begin = Instant::now();
    let limit = vm.config.start_timeout(false);
    // The answer may get lost, because the guest goes down.
    let _ =
        tokio::time::timeout(Duration::from_secs(20), vm.guest.run(script_for(&vm, command), Duration::from_secs(15)))
            .await;
    {
        let mut state = vm.state();
        state.jobs.clear();
        state.captures.clear();
        state.pipes.clear();
        state.forwards.clear();
    }
    loop {
        cx.progress(format!("Restarting the guest, {} s", begin.elapsed().as_secs()));
        tokio::time::sleep(Duration::from_secs(2)).await;
        // The old connection may look alive although nobody is behind it. While the guest
        // still shuts down it answers too, so only a young guest counts.
        vm.guest.disconnect().await;
        if vm.guest.ready().await
            && let Some(age) = uptime(&vm).await
            && age <= begin.elapsed().as_secs()
        {
            break;
        }
        if begin.elapsed() > limit {
            let reply =
                Reply::failure(&hinted("the guest does not answer after the restart", "look at the screenshot"));
            return screen::look(cx, &vm, reply).await;
        }
    }
    let _ = vm.guest.sync_clock().await;
    let reply = Reply::text(format!("The guest was restarted and is ready after {} s.", begin.elapsed().as_secs()));
    screen::look(cx, &vm, reply).await
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetupArgs {
    vm: Option<String>,
}

pub async fn setup(cx: &Context, args: SetupArgs) -> Result<Reply> {
    let vm = cx.any_vm(&args.vm)?;
    guest_setup::run(cx, &vm).await
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DoctorArgs {
    vm: Option<String>,
}

pub async fn doctor(cx: &Context, args: DoctorArgs) -> Result<Reply> {
    let vm = cx.any_vm(&args.vm)?;
    Ok(Reply::text(checks::run(&vm).await))
}

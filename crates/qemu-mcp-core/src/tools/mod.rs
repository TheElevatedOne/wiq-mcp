//! The tools: one table for the MCP server, the terminal and the daemon.

mod bridge;
pub mod files;
mod run;
pub mod screen;
mod ui;
mod vm;
mod watch;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use schemars::{JsonSchema, Schema, generate::SchemaSettings};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::oneshot;

use crate::backend::{Power, on};
use crate::config::{Guarded, check_inside, expand};
use crate::daemon::Daemon;
use crate::ipc::Session;
use crate::reply::{Block, Reply, hinted};
use crate::vm::{Progress, Vm};

pub use bridge::{Forward, Pipe};
pub use run::ps_quote;

/// What a tool does to its surroundings, for the hints of MCP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    Reads,
    Changes,
    Destroys,
}

pub struct Tool {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub effect: Effect,
    pub schema: Value,
    /// Only for the terminal.
    pub hidden: bool,
}

#[derive(Clone)]
pub struct Context {
    pub daemon: Arc<Daemon>,
    pub session: Session,
    pub progress: Progress,
    /// Asks the user a yes-or-no question.
    pub confirm: Arc<dyn Fn(String) -> oneshot::Receiver<bool> + Send + Sync>,
    /// Above 0 inside of `batch`.
    pub depth: u32,
}

macro_rules! tools {
    ($($(#[$hidden:ident])? $name:literal $effect:ident $args:ty => $function:path, $title:literal, $text:literal;)*) => {
        pub fn all() -> Vec<Tool> {
            vec![$(Tool {
                name: $name,
                title: $title,
                description: $text,
                effect: Effect::$effect,
                schema: schema::<$args>(),
                hidden: tools!(@hidden $($hidden)?),
            }),*]
        }

        async fn dispatch(cx: &Context, name: &str, args: Value) -> Result<Reply> {
            match name {
                $($name => $function(cx, parse::<$args>(name, args)?).await,)*
                _ => bail!("there is no tool called \"{name}\""),
            }
        }
    };
    (@hidden) => { false };
    (@hidden $hidden:ident) => { true };
}

tools! {
    "vm_status" Reads vm::StatusArgs => vm::status, "VM status",
        "State of the virtual machines: running, saved or off, which session uses them, RAM needed and free, ways into the guest, USB devices, jobs and captures. Works without vm_start.";
    "vm_start" Changes vm::StartArgs => vm::start, "Start a VM",
        "Start the virtual machine (Windows or another guest) for this session and wait until it can be used. Continues from its saved state, so programs are open as they were left. Returns a screenshot. Call this before any other tool. Only one session at a time can use a VM.";
    "vm_save" Changes vm::SaveArgs => vm::save, "Save a VM",
        "Finish: stop captures, give USB devices back to the host, save the VM's state and turn it off, so that other sessions can use the VM and the RAM. Call it as soon as the work in the VM is done. An unused VM is also saved after a while.";
    "vm_pause" Changes vm::PauseArgs => vm::pause, "Pause a VM",
        "Freeze the VM for a short break, or let it continue. A paused VM needs no CPU but keeps its RAM.";
    "vm_checkpoint" Destroys vm::CheckpointArgs => vm::checkpoint, "Checkpoints",
        "Create, list, restore or delete checkpoints: disk and memory of the running VM at one moment. Create one before installing something risky or unknown. Restoring loses everything since then and needs the user's consent.";
    "vm_network" Changes vm::NetworkArgs => vm::network, "Network on or off",
        "Pull or plug the virtual network cable. Turn the network off before running untrusted programs. All other tools keep working without it.";
    "vm_power" Destroys vm::PowerArgs => vm::power, "Shut down or cut the power",
        "Shut the guest down properly, cut its power, or discard its saved state. Not needed in normal use: vm_save ends the work. Cutting the power and discarding need the user's consent.";
    "guest_reboot" Changes vm::RebootArgs => vm::reboot, "Reboot the guest",
        "Restart the guest's operating system, for drivers and installers that need it, and wait until the desktop is back. Open programs are closed.";

    "screenshot" Reads screen::ScreenshotArgs => screen::screenshot, "Screenshot",
        "Picture of the VM's screen, a region of it in full resolution (for small text) or one window. Works even when the guest hangs or shows an admin prompt. mouse and find_text use the pixels of the last picture.";
    "mouse" Changes screen::MouseArgs => screen::mouse, "Mouse",
        "Click, double-click, right-click, move, drag or scroll in the VM. x and y are pixels of the last picture you got. Prefer ui_act where ui_tree shows the control.";
    "keyboard" Changes screen::KeyboardArgs => screen::keyboard, "Keyboard",
        "Type text or press keys such as enter, win+r, ctrl+s, alt+f4, ctrl+alt+delete in the VM. Use via=host for admin (UAC) prompts and the lock screen, which programs in the guest cannot reach.";
    "wait_for" Reads screen::WaitArgs => screen::wait_for, "Wait for something",
        "Wait inside one call until text appears on the screen, a window or control exists, the screen stops changing, a process or job ends, or a file exists. Use it in place of repeated screenshots.";
    "find_text" Reads screen::FindTextArgs => screen::find_text, "Find text on the screen (OCR)",
        "Read the text on the screen or in one window with OCR and return where it is, in pixels of the last picture. For programs whose controls ui_tree cannot see.";
    "batch" Changes screen::BatchArgs => screen::batch, "Several actions in one call",
        "Run several tools one after another and get one answer, for example click, keyboard, wait_for, screenshot. Stops at the first failure.";

    "windows" Changes ui::WindowsArgs => ui::windows, "Windows",
        "List the open windows of the guest, or focus, close, minimize, maximize, restore or move one.";
    "ui_tree" Reads ui::TreeArgs => ui::tree, "Controls of a window",
        "The controls of a window (UI Automation) with references such as @e12 for ui_act: buttons, fields, lists, their values and states. The most reliable way to operate a program.";
    "ui_act" Changes ui::ActArgs => ui::act, "Use a control",
        "Press a button, set a field, toggle, select, expand, collapse, focus or scroll to a control that ui_tree returned. Works without moving the mouse and without focus. If a control does not react to that, use click.";
    "launch" Changes ui::LaunchArgs => ui::launch, "Start a program with a window",
        "Start a program so that it is visible on the guest's desktop, wait for its window and return a screenshot. For commands whose output you want, use run.";
    "clipboard" Changes ui::ClipboardArgs => ui::clipboard, "Clipboard of the guest",
        "Read or set the guest's own clipboard. It is not linked to the clipboard of the host.";

    "run" Changes run::RunArgs => run::run, "Run a command",
        "Run a PowerShell, cmd or shell command in the VM and get its output and exit code: services, registry, event log, scheduled tasks, builds, scripts. A command that takes longer than timeout_s continues as a job.";
    "job" Changes run::JobArgs => run::job, "Background jobs",
        "State and new output of commands that run in the background, or stop them.";
    "processes" Changes run::ProcessesArgs => run::processes, "Processes",
        "List the guest's processes with memory, parents and command lines, or kill one.";
    "software" Changes run::SoftwareArgs => run::software, "Install software (winget)",
        "Search, install, upgrade, list or uninstall Windows software with winget, without prompts. Finds tools such as Wireshark, Process Monitor, x64dbg, ILSpy, Python and 7-Zip.";
    "install_file" Changes run::InstallFileArgs => run::install_file, "Install from a file",
        "Copy an installer (.exe, .msi, .msix) from the host into the VM and run it silently. Recognises common installer types and their switches.";

    "file_push" Changes files::PushArgs => files::push, "Copy into the VM",
        "Copy files or folders from the host into the VM. Checked with a hash. Works without a network.";
    "file_pull" Changes files::PullArgs => files::pull, "Copy out of the VM",
        "Copy files or folders from the VM to the host, by default into the captures folder of this project. Checked with a hash. This is how results leave the VM.";
    "file_read" Reads files::ReadArgs => files::read, "Read a text file in the VM",
        "Read a text file of the guest, or its end. For large or binary files use file_pull.";
    "file_write" Destroys files::WriteArgs => files::write, "Write a text file in the VM",
        "Create or replace a text file in the guest.";
    "file_list" Reads files::ListArgs => files::list, "List files in the VM",
        "List a folder of the guest, optionally with everything below it and filtered by a pattern such as *.log.";

    "usb" Changes watch::UsbArgs => watch::usb, "USB devices",
        "Hand a USB device of the host, such as a game controller, to the VM and take it back, or list the devices. Only devices the config allows. A device that changes its product ID is attached again by itself.";
    "capture" Changes watch::CaptureArgs => watch::capture, "Record USB, network, files or screen",
        "Record what happens: usb (USBPcap in the guest), usb_host (usbmon on Linux), network (pktmon), files_registry (Process Monitor), screen (pictures). Call mark with a label before every change you make, so that the recording can be read later. stop copies the files to the host.";
    "state_diff" Changes watch::StateDiffArgs => watch::state_diff, "What did it change?",
        "Record files and registry before and after an installation or a setting, and compare: changed files, registry keys, services, autostart entries and installed programs.";

    "guest_mcp" Changes bridge::GuestMcpArgs => bridge::guest_mcp, "MCP servers inside the VM",
        "Start a stdio MCP server inside the VM (for example for x64dbg, WinDbg or Process Monitor), list its tools and call them.";
    "forward" Changes bridge::ForwardArgs => bridge::forward, "Reach a port of the VM",
        "Make a TCP port of the guest's localhost reachable as 127.0.0.1 on the host, without the network of the VM.";
    "devtools" Changes bridge::DevtoolsArgs => bridge::devtools, "Drive WebView2 and Electron apps",
        "List the pages of an app that was launched with a DevTools port (launch with devtools_port), and run JavaScript in them. More reliable than clicking in apps made of web pages.";

    #[hidden] "setup" Changes vm::SetupArgs => vm::setup, "Prepare a VM", "Install the drivers, guest agent and helper in a Windows guest.";
    #[hidden] "doctor" Reads vm::DoctorArgs => vm::doctor, "Find problems", "Check the config, the VM and the guest.";
}

/// Calls that go on when the session that made them is gone.
pub fn survives_its_caller(tool: &str) -> bool {
    // A usb or capture call that is cut off half-way leaves something in the VM that nobody
    // knows about.
    matches!(tool, "vm_start" | "vm_save" | "vm_checkpoint" | "vm_power" | "guest_reboot" | "setup" | "usb" | "capture")
}

fn schema<T: JsonSchema>() -> Value {
    let schema: Schema = SchemaSettings::draft2020_12()
        .with(|s| {
            s.meta_schema = None;
            s.inline_subschemas = true;
        })
        .into_generator()
        .into_root_schema_for::<T>();
    let mut value = serde_json::to_value(schema).expect("schemas are JSON");
    if let Some(object) = value.as_object_mut() {
        object.remove("title");
        object.remove("description");
        object.entry("properties").or_insert_with(|| serde_json::json!({}));
    }
    value
}

fn parse<T: DeserializeOwned>(tool: &str, args: Value) -> Result<T> {
    let args = if args.is_null() { serde_json::json!({}) } else { args };
    serde_json::from_value(args).with_context(|| format!("wrong arguments for {tool}"))
}

/// Runs a tool, logs it, and shapes its answer.
pub async fn call(cx: &Context, name: &str, args: Value) -> Reply {
    let begin = Instant::now();
    let vm_name = args.get("vm").and_then(Value::as_str).map(str::to_owned);
    // The log of the run ends with vm_save, so take it before.
    let vm = cx.daemon.vm(vm_name.as_deref()).ok();
    let log = vm.as_ref().and_then(|vm| vm.log());
    let _using = vm.as_ref().map(|vm| vm.using(&cx.session));
    let result = match cx.check_awake(name, vm.as_deref()).await {
        Ok(()) => dispatch(cx, name, args.clone()).await,
        Err(error) => Err(error),
    };
    let mut reply = result.unwrap_or_else(|error| Reply::failure(&error));
    let Some(vm) = vm else { return reply };
    if cx.depth == 0 {
        let events = {
            let mut state = vm.state();
            let mine = state.holder.as_ref().is_some_and(|h| h.session.id == cx.session.id);
            if mine {
                state.last_used = Instant::now();
                std::mem::take(&mut state.events)
            } else {
                Vec::new()
            }
        };
        if !events.is_empty() {
            reply = reply.and_text(format!("Meanwhile: {}", events.join("; ")));
        }
    }
    if let Some(log) = log.or_else(|| vm.log()) {
        log.record(&cx.session.id, name, &args, &reply.plain(), reply.failed, begin.elapsed().as_millis());
        if cx.depth == 0 {
            shorten(&mut reply, vm.global.defaults.max_text, |text| log.keep("output.txt", text.as_bytes()));
        }
    }
    reply
}

/// Runs a tool to its end, even if the batch that contains it is cancelled.
async fn detached(cx: &Context, name: &str, args: Value) -> Reply {
    fn start(cx: Context, name: String, args: Value) -> tokio::task::JoinHandle<Reply> {
        tokio::spawn(async move { call(&cx, &name, args).await })
    }
    start(cx.clone(), name.to_owned(), args).await.unwrap_or_else(|e| Reply::failure(&e.into()))
}

/// Moves the middle of long texts into a file.
fn shorten(reply: &mut Reply, max: usize, keep: impl Fn(&str) -> Result<PathBuf>) {
    for block in &mut reply.blocks {
        let Block::Text { text } = block else { continue };
        let count = text.chars().count();
        if count <= max {
            continue;
        }
        let head: String = text.chars().take(max / 4).collect();
        let end: String = text.chars().skip(count - max * 3 / 4).collect();
        let place = match keep(text) {
            Ok(path) => format!("the whole text is in {} on the host", path.display()),
            Err(e) => format!("the rest could not be kept: {e}"),
        };
        *text = format!("{head}\n[… {} characters left out; {place} …]\n{end}", count - max);
    }
}

impl Context {
    /// The VM, if this session uses it.
    fn vm(&self, name: &Option<String>) -> Result<Arc<Vm>> {
        let vm = self.daemon.vm(name.as_deref())?;
        vm.check_holder(&self.session)?;
        Ok(vm)
    }

    /// Nothing inside a paused VM answers, and finding that out by waiting takes long.
    async fn check_awake(&self, tool: &str, vm: Option<&Vm>) -> Result<()> {
        let needs_guest = !tool.starts_with("vm_") && !matches!(tool, "screenshot" | "usb" | "batch");
        let Some(vm) = vm.filter(|vm| needs_guest && vm.check_holder(&self.session).is_ok()) else { return Ok(()) };
        let state = on(&vm.backend, |b| Ok((b.power()?, b.why_paused()))).await;
        // While it is being saved it is paused as well, and says so itself.
        if let Ok((Power::Paused, why)) = state
            && !vm.state().closing
        {
            let why = why.map_or(String::new(), |why| format!(": {why}"));
            return Err(hinted(format!("{} is paused{why}", vm.name), "call vm_pause with on=false"));
        }
        Ok(())
    }

    fn any_vm(&self, name: &Option<String>) -> Result<Arc<Vm>> {
        self.daemon.vm(name.as_deref())
    }

    /// Asks the user if the config wants that for this action.
    async fn consent(&self, vm: &Vm, action: Guarded, question: String) -> Result<()> {
        if !vm.config.confirm.actions.contains(&action) {
            return Ok(());
        }
        if self.ask(question).await {
            return Ok(());
        }
        Err(hinted(
            "the user has not agreed, so nothing was done",
            "go on without it, or ask the user. They can also run the same call in a terminal with \
             `qemu-mcp call`, which asks them there",
        ))
    }

    async fn ask(&self, question: String) -> bool {
        let answer = (self.confirm)(question);
        matches!(tokio::time::timeout(Duration::from_secs(600), answer).await, Ok(Ok(true)))
    }

    /// The user can take a VM from a session, at a terminal and after a question. Another
    /// session cannot, and gets the usual refusal later.
    async fn take_over(&self, vm: &Vm, what: &str) -> Result<()> {
        let Some(holder) = vm.other_holder(&self.session).filter(|_| self.session.person) else { return Ok(()) };
        let purpose = if holder.purpose.is_empty() { "no purpose given" } else { &holder.purpose };
        let who = holder.session.describe();
        if self.ask(format!("{} is in use by {who}: {purpose}. {what}?", vm.name)).await {
            vm.take_from(&holder, &self.session)?;
        }
        Ok(())
    }

    /// Folders of the host that may be read or written: the config, or this project.
    fn folders(&self, configured: &[String]) -> Vec<String> {
        if !configured.is_empty() {
            return configured.to_vec();
        }
        let cwd = &self.session.cwd;
        if dirs::home_dir().as_ref() == Some(cwd) || cwd.parent().is_none() {
            return Vec::new();
        }
        vec![cwd.display().to_string()]
    }

    fn host_path(&self, path: &str) -> PathBuf {
        self.session.cwd.join(expand(path))
    }

    fn readable(&self, vm: &Vm, path: &str) -> Result<PathBuf> {
        check_inside(&self.host_path(path), &self.folders(&vm.config.files.read), "read")
    }

    fn writable(&self, vm: &Vm, path: &Path) -> Result<PathBuf> {
        check_inside(&self.session.cwd.join(path), &self.folders(&vm.config.files.write), "write")
    }

    /// Where results go if no path was named: `captures` in the project, invisible to git.
    fn output_dir(&self, vm: &Vm) -> Result<PathBuf> {
        let dir = self.session.cwd.join(expand(&vm.global.defaults.output_dir));
        let Ok(dir) = self.writable(vm, &dir) else {
            return Ok(vm.log().map(|l| l.dir.clone()).unwrap_or_else(crate::state_dir));
        };
        if !dir.exists() {
            std::fs::create_dir_all(&dir)?;
            std::fs::write(dir.join(".gitignore"), "*\n")?;
        }
        Ok(dir)
    }

    pub fn progress(&self, text: impl Into<String>) {
        (self.progress)(text.into());
    }
}

/// `1 file`, `3 files`
fn count(number: usize, noun: &str) -> String {
    format!("{number} {noun}{}", if number == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tool_has_a_flat_schema() {
        for tool in all() {
            assert_eq!(tool.schema["type"], "object", "{}", tool.name);
            assert!(!tool.schema.to_string().contains("$ref"), "{}", tool.name);
            assert!(tool.description.len() > 20 && tool.description.len() < 2000, "{}", tool.name);
        }
    }

    #[test]
    fn long_text_keeps_its_ends() {
        let mut reply = Reply::text(format!("start{}end", "x".repeat(5000)));
        shorten(&mut reply, 400, |_| Ok(PathBuf::from("/f")));
        let text = reply.plain();
        assert!(text.starts_with("start") && text.ends_with("end") && text.contains("/f") && text.len() < 700);
    }
}

//! A second process of the helper that starts one program for it.
//!
//! - It can have the rights of a normal user. Windows can start a program with the token of
//!   the desktop, but takes only 1024 characters then and opens a console window.
//! - Visible programs are started by the shell, which loads parts of other programs and may
//!   ask the user a question. Neither can hold up the helper this way.
//!
//! Both talk through a folder: `request.json` goes in, `progress.json` comes back.

use std::collections::BTreeMap;
use std::fs::File;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use qemu_mcp_proto::Fault;
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{ERROR_PRIVILEGE_NOT_HELD, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Security::{
    DuplicateTokenEx, SecurityImpersonation, TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY,
    TOKEN_DUPLICATE, TOKEN_QUERY, TokenPrimary,
};
use windows::Win32::System::Threading::{
    CREATE_PROCESS_LOGON_FLAGS, CREATE_SUSPENDED, CreateProcessWithTokenW, GetExitCodeProcess, OpenProcess,
    OpenProcessToken, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, ResumeThread, STARTUPINFOW,
    WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::{GetShellWindow, GetWindowThreadProcessId};
use windows::core::PWSTR;

use crate::group::Group;
use crate::jobs::{OUTPUT, quiet, quote};
use crate::session::{fault, fault_with};
use crate::system::Handle;
use crate::{environment, launch, window};

/// The helper with this option and a folder is such a process.
pub const OPTION: &str = "--start";
const REQUEST: &str = "request.json";
const PROGRESS: &str = "progress.json";

#[derive(Serialize, Deserialize)]
pub struct Request {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub env: BTreeMap<String, String>,
    pub how: How,
}

#[derive(Serialize, Deserialize)]
pub enum How {
    /// Without a window, the output goes into a file. The process ends like the program.
    Quiet,
    /// Like a double click. The process tells how the program ended if that is soon.
    Visible { watch_ms: u64 },
}

#[derive(Default, Serialize, Deserialize)]
pub struct Progress {
    /// 0 if Windows has only passed the work on to a program that was already running.
    pub pid: u32,
    /// The file name of what this process runs.
    pub program: String,
    pub exit_code: Option<i32>,
    error: Option<String>,
}

/// Runs the second process. `group` gets it before it does anything.
pub fn start(folder: &Path, request: &Request, limited: bool, group: Option<&Group>) -> Result<Handle, Fault> {
    environment::check(&request.env)?;
    let text = serde_json::to_vec(request).map_err(fault)?;
    std::fs::write(folder.join(REQUEST), text).map_err(fault)?;
    let helper = std::env::current_exe().map_err(fault)?;
    let words = [&helper.to_string_lossy(), OPTION, &folder.to_string_lossy()].map(quote);
    let like_the_desktop = if limited { run_like_the_desktop(&words.join(" "))? } else { None };
    let (process, thread) = match like_the_desktop {
        Some((process, thread)) => (process, Some(thread)),
        None => {
            let child = Command::new(helper).arg(OPTION).arg(folder).spawn().map_err(fault)?;
            (Handle::from(child), None)
        }
    };
    if let Some(group) = group {
        group.add(process.0);
    }
    if let Some(thread) = thread {
        // SAFETY: the handle is open.
        unsafe { ResumeThread(thread.0) };
    }
    Ok(process)
}

/// `None` as long as nothing has happened yet.
pub fn progress(folder: &Path, process: &Handle) -> Result<Option<Progress>, Fault> {
    let has_ended = process.exit_code().is_some();
    let bytes = std::fs::read(folder.join(PROGRESS)).unwrap_or_default();
    match serde_json::from_slice::<Progress>(&bytes) {
        Ok(Progress { error: Some(error), .. }) => Err(fault(error)),
        Ok(progress) => Ok(Some(progress)),
        Err(_) if has_ended => Err(fault("the process that should start the program ended without a word")),
        Err(_) => Ok(None),
    }
}

/// Starts a program with the rights that the desktop has: those of a normal program,
/// although the helper is an administrator. Returns its process and its halted thread, or
/// nothing if the helper is none and has the same rights itself.
fn run_like_the_desktop(line: &str) -> Result<Option<(Handle, Handle)>, Fault> {
    let mut line: Vec<u16> = line.encode_utf16().chain([0]).collect();
    let desktop = desktop().ok_or_else(|| {
        fault_with(
            "there is no desktop, and its rights are needed to start a program like a normal user",
            "wait until the user has signed in, or start it as admin",
        )
    })?;
    // SAFETY: all pointers belong to local variables that outlive the calls.
    unsafe {
        let desktop = Handle(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, desktop).map_err(fault)?);
        let mut token = HANDLE::default();
        OpenProcessToken(desktop.0, TOKEN_DUPLICATE, &mut token).map_err(fault)?;
        let token = Handle(token);
        let mut primary = HANDLE::default();
        let access =
            TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY | TOKEN_DUPLICATE | TOKEN_ADJUST_DEFAULT | TOKEN_ADJUST_SESSIONID;
        DuplicateTokenEx(token.0, access, None, SecurityImpersonation, TokenPrimary, &mut primary).map_err(fault)?;
        let primary = Handle(primary);
        let startup = STARTUPINFOW { cb: size_of::<STARTUPINFOW>() as u32, ..Default::default() };
        let mut info = PROCESS_INFORMATION::default();
        let started = CreateProcessWithTokenW(
            primary.0,
            CREATE_PROCESS_LOGON_FLAGS(0),
            None,
            Some(PWSTR(line.as_mut_ptr())),
            CREATE_SUSPENDED,
            None,
            None,
            &startup,
            &mut info,
        );
        match started {
            Ok(()) => Ok(Some((Handle(info.hProcess), Handle(info.hThread)))),
            Err(e) if e.code() == ERROR_PRIVILEGE_NOT_HELD.to_hresult() => Ok(None),
            Err(e) => Err(fault(format!("Windows does not start programs with normal rights: {}", e.message()))),
        }
    }
}

/// The process that shows the desktop. Right after the user has signed in, the helper may run
/// before it.
fn desktop() -> Option<u32> {
    let begin = Instant::now();
    loop {
        let mut pid = 0;
        // SAFETY: the pointer belongs to a local variable. Without a desktop the call fails.
        unsafe { GetWindowThreadProcessId(GetShellWindow(), Some(&mut pid)) };
        if pid != 0 {
            return Some(pid);
        }
        if begin.elapsed() > Duration::from_secs(15) {
            return None;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// What the second process does. Returns its exit code.
pub fn main(folder: &Path) -> i32 {
    let tell = |progress: &Progress| {
        let _ = std::fs::write(folder.join(PROGRESS), serde_json::to_vec(progress).unwrap_or_default());
    };
    match begin(folder, &tell) {
        Ok(code) => code,
        Err(fault) => {
            tell(&Progress { error: Some(fault.message), ..Default::default() });
            1
        }
    }
}

fn begin(folder: &Path, tell: &dyn Fn(&Progress)) -> Result<i32, Fault> {
    let bytes = std::fs::read(folder.join(REQUEST)).map_err(fault)?;
    let request: Request = serde_json::from_slice(&bytes).map_err(fault)?;
    environment::refresh();
    for (name, value) in &request.env {
        // SAFETY: this process has no other thread.
        unsafe { std::env::set_var(name, value) };
    }
    let (process, watch) = match request.how {
        How::Quiet => {
            let output = File::create(folder.join(OUTPUT)).map_err(fault)?;
            let mut command = quiet(&request.program, &request.args, request.cwd.as_deref())?;
            command.stdin(Stdio::null()).stderr(output.try_clone().map_err(fault)?).stdout(output);
            let child = command.spawn().map_err(|e| fault(format!("could not start {}: {e}", request.program)))?;
            (Some(Handle::from(child)), None)
        }
        How::Visible { watch_ms } => (launch::open(&request)?, Some(Duration::from_millis(watch_ms))),
    };
    let Some(process) = process else {
        tell(&Progress::default());
        return Ok(0);
    };
    let mut now = Progress { pid: process.pid(), program: window::program_of(&process), ..Default::default() };
    tell(&now);
    let Some(code) = process.wait(watch) else { return Ok(0) };
    if watch.is_some() {
        now.exit_code = Some(code);
        tell(&now);
    }
    Ok(code)
}

impl Handle {
    /// How the process ended, if it has.
    pub fn exit_code(&self) -> Option<i32> {
        self.wait(Some(Duration::ZERO))
    }

    /// Waits for the end of the process, and gives up after `patience`.
    pub fn wait(&self, patience: Option<Duration>) -> Option<i32> {
        const FOR_EVER: u32 = u32::MAX;
        let patience = patience.map_or(FOR_EVER, |p| p.as_millis().min(u128::from(FOR_EVER - 1)) as u32);
        let mut code = 0;
        // SAFETY: the handle is open as long as `self` exists.
        let ended = unsafe {
            WaitForSingleObject(self.0, patience) == WAIT_OBJECT_0 && GetExitCodeProcess(self.0, &mut code).is_ok()
        };
        ended.then_some(code as i32)
    }
}

//! Programs that the user of the desktop can see.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use qemu_mcp_proto::{Fault, Launched, Window};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx};
use windows::Win32::UI::Shell::{
    SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, PCWSTR};

use crate::environment;
use crate::jobs::{new_folder, quote};
use crate::session::{Answer, Call, fault, fault_with, value};
use crate::starter::{self, How, Progress, Request};
use crate::system::Handle;
use crate::window;

pub struct What {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub env: BTreeMap<String, String>,
}

pub fn launch(call: &Call, what: What, limited: bool, window_wait_ms: u64) -> Answer {
    let before: HashSet<i64> = window::list().iter().map(|w| w.hwnd).collect();
    let front = window::front();
    let folder = new_folder().map_err(fault)?;
    let What { program, args, cwd, env } = what;
    let request = Request { program, args, cwd, env, how: How::Visible { watch_ms: window_wait_ms + 5000 } };
    let process = starter::start(&folder, &request, limited, None)?;
    let begin = Instant::now();
    let patience = Duration::from_millis(window_wait_ms);
    let mut now = Progress::default();
    let mut has_started = false;
    let mut ended: Option<Instant> = None;
    let mut found: Option<Window> = None;
    while !call.is_cancelled() {
        if ended.is_none() {
            match starter::progress(&folder, &process) {
                Ok(Some(progress)) => {
                    has_started = true;
                    now = progress;
                    // Without a process the work has gone to a program that was already running.
                    ended = (now.exit_code.is_some() || now.pid == 0).then(Instant::now);
                }
                Ok(None) => {}
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&folder);
                    return Err(e);
                }
            }
        }
        // Many programs show their window from a second process. And before a program starts,
        // Windows may show a window with a question.
        let any = begin.elapsed() > Duration::from_millis(1500);
        let mut new: Vec<Window> = window::list().into_iter().filter(|w| !before.contains(&w.hwnd)).collect();
        new.sort_by_key(|w| w.pid != now.pid);
        found = new.into_iter().next().filter(|w| any || w.pid == now.pid);
        // One that has failed starts no second one. One that has not may have done so, and
        // apps from the store are slow.
        let grace = Duration::from_secs(if now.exit_code.unwrap_or(0) == 0 { 8 } else { 2 });
        let is_over = begin.elapsed() >= patience && (has_started || begin.elapsed() > Duration::from_secs(20));
        if found.is_some() || is_over || ended.is_some_and(|at| at.elapsed() > grace) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = std::fs::remove_dir_all(&folder);
    if found.is_none() && !has_started {
        return Err(fault_with(
            format!("Windows has not started {} for {} seconds", request.program, begin.elapsed().as_secs()),
            "it may ask the user something first: take a screenshot",
        ));
    }
    if ended.is_some() {
        // The program that was already running shows it in the window that it has.
        found = found.or_else(|| window::list().into_iter().find(|w| w.focused && Some(w.hwnd) != front));
    }
    // A program that a background process has started may stay behind the other windows.
    let found = found.map(|w| window::bring_to_front(w.hwnd).unwrap_or(w));
    value(Launched { pid: now.pid, window: found, exit_code: now.exit_code })
}

/// Through the shell, so that documents, shortcuts and URLs work. Runs in a process of its
/// own, see `starter`.
pub fn open(what: &Request) -> Result<Option<Handle>, Fault> {
    let file = HSTRING::from(&what.program);
    let parameters = HSTRING::from(what.args.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" "));
    // Like a double click, which starts a program in its own folder.
    let own = Path::new(&what.program).parent().filter(|p| p.is_absolute()).map(Path::to_owned);
    let folder = what.cwd.as_ref().map(PathBuf::from).or(own).unwrap_or_else(environment::home);
    let folder = HSTRING::from(folder.as_path());
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        // Without a message loop the shell has to finish everything before it returns.
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC,
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(parameters.as_ptr()),
        lpDirectory: PCWSTR(folder.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // SAFETY: the strings outlive the call. Parts of the shell need this kind of apartment.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        ShellExecuteExW(&mut info).map_err(|e| fault(format!("could not start {}: {}", what.program, e.message())))?;
    }
    Ok((!info.hProcess.is_invalid()).then_some(Handle(info.hProcess)))
}

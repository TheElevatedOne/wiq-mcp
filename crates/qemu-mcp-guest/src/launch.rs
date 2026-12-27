//! Programs that the user of the desktop can see.

use std::collections::{BTreeMap, HashSet};
use std::time::{Duration, Instant};

use qemu_mcp_proto::{Fault, Launched, Window};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx};
use windows::Win32::UI::Shell::{
    SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, PCWSTR};

use crate::jobs::{new_folder, quote};
use crate::session::{Answer, Call, fault, value};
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
                    ended = now.exit_code.map(|_| Instant::now());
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
        found = window::list()
            .into_iter()
            .filter(|w| !before.contains(&w.hwnd))
            .find(|w| any || (now.pid != 0 && w.pid == now.pid));
        let is_over = begin.elapsed() >= patience && (has_started || begin.elapsed() > Duration::from_secs(20));
        if found.is_some() || is_over || ended.is_some_and(|at| at.elapsed() > Duration::from_secs(4)) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = std::fs::remove_dir_all(&folder);
    // A program that a background process has started may stay behind the other windows.
    let found = found.map(|w| if w.focused { w } else { window::bring_to_front(&w).unwrap_or(w) });
    value(Launched { pid: now.pid, window: found, exit_code: now.exit_code })
}

/// Through the shell, so that documents, shortcuts and URLs work. Runs in a process of its
/// own, see `starter`.
pub fn open(what: &Request) -> Result<Option<Handle>, Fault> {
    let file = HSTRING::from(&what.program);
    let parameters = HSTRING::from(what.args.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" "));
    let folder = what.cwd.as_ref().map(HSTRING::from);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        // Without a message loop the shell has to finish everything before it returns.
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC,
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(parameters.as_ptr()),
        lpDirectory: folder.as_ref().map_or(PCWSTR::null(), |f| PCWSTR(f.as_ptr())),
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

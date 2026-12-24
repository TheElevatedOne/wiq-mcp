//! Programs that the user of the desktop can see.

use std::collections::{BTreeMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use qemu_mcp_proto::{Launched, Window};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, WAIT_OBJECT_0};
use windows::Win32::Security::{
    DuplicateTokenEx, SecurityImpersonation, TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY,
    TOKEN_DUPLICATE, TOKEN_QUERY, TokenPrimary,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_PROCESS_LOGON_FLAGS, CreateProcessWithTokenW, GetExitCodeProcess, GetProcessId,
    OpenProcess, OpenProcessToken, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, STARTUPINFOW,
    WaitForSingleObject,
};
use windows::Win32::UI::Shell::{SEE_MASK_FLAG_NO_UI, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows::Win32::UI::WindowsAndMessaging::{GetShellWindow, GetWindowThreadProcessId, SW_SHOWNORMAL};
use windows::core::{HSTRING, PCWSTR, PWSTR};

use crate::jobs::quote;
use crate::session::{Answer, Call, fault, value};
use crate::window;

pub struct What {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub env: BTreeMap<String, String>,
    pub limited: bool,
}

pub fn launch(call: &Call, what: What, window_wait_ms: u64) -> Answer {
    let before: HashSet<i64> = window::list().iter().map(|w| w.hwnd).collect();
    let process = if what.limited { start_limited(&what) } else { start_elevated(&what) };
    let process = process.map_err(|e| fault(format!("could not start {}: {}", what.program, e.message())))?;
    // SAFETY: the handle is open until the end of this function, or null.
    let pid = process.map_or(0, |p| unsafe { GetProcessId(p) });
    let begin = Instant::now();
    let patience = Duration::from_millis(window_wait_ms);
    let mut ended: Option<(i32, Instant)> = None;
    let mut found: Option<Window> = None;
    while begin.elapsed() < patience && !call.is_cancelled() {
        std::thread::sleep(Duration::from_millis(150));
        let new: Vec<Window> = window::list().into_iter().filter(|w| !before.contains(&w.hwnd)).collect();
        found = new.iter().find(|w| pid != 0 && w.pid == pid).cloned();
        // Many programs show their window from a second process.
        if found.is_none() && begin.elapsed() > Duration::from_millis(1500) {
            found = new.into_iter().next();
        }
        if found.is_some() {
            break;
        }
        if let (Some(process), None) = (process, ended) {
            let mut code = 0;
            // SAFETY: the handle is still open.
            let over = unsafe { WaitForSingleObject(process, 0) == WAIT_OBJECT_0 };
            if over && unsafe { GetExitCodeProcess(process, &mut code) }.is_ok() && !what.limited {
                ended = Some((code as i32, Instant::now()));
            }
        }
        if ended.is_some_and(|(_, at)| at.elapsed() > Duration::from_secs(4)) {
            break;
        }
    }
    if let Some(process) = process {
        // SAFETY: the handle is ours.
        let _ = unsafe { CloseHandle(process) };
    }
    value(Launched { pid, window: found, exit_code: ended.map(|(code, _)| code) })
}

/// Through the shell, so that documents, shortcuts and URLs work. The program inherits the
/// rights of the helper.
fn start_elevated(what: &What) -> windows::core::Result<Option<HANDLE>> {
    /// The environment belongs to the whole process.
    static ENVIRONMENT: Mutex<()> = Mutex::new(());
    let file = HSTRING::from(&what.program);
    let parameters = HSTRING::from(what.args.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" "));
    let folder = what.cwd.as_ref().map(HSTRING::from);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI,
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(parameters.as_ptr()),
        lpDirectory: folder.as_ref().map_or(PCWSTR::null(), |f| PCWSTR(f.as_ptr())),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    let _alone = ENVIRONMENT.lock().unwrap_or_else(|e| e.into_inner());
    let old: Vec<_> = what.env.keys().map(|k| (k, std::env::var_os(k))).collect();
    // SAFETY: Windows guards its environment with a lock. The strings outlive the call.
    unsafe {
        for (name, value) in &what.env {
            std::env::set_var(name, value);
        }
        let result = ShellExecuteExW(&mut info);
        for (name, value) in old {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
        result?;
    }
    Ok((!info.hProcess.is_invalid()).then_some(info.hProcess))
}

/// `start` of cmd finds programs, documents and URLs like the shell does.
fn start_limited(what: &What) -> windows::core::Result<Option<HANDLE>> {
    let mut line = String::new();
    for (name, value) in &what.env {
        line += &format!("set \"{name}={value}\" && ");
    }
    line += "start \"\" ";
    line += &std::iter::once(&what.program).chain(&what.args).map(|w| quote(w)).collect::<Vec<_>>().join(" ");
    let (handle, _) = run_limited(&format!("cmd.exe /d /s /c \"{line}\""), what.cwd.as_deref())?;
    Ok(Some(handle))
}

/// Runs a command line with the rights that the desktop itself has: those of a normal
/// program, although the helper is an administrator.
pub fn run_limited(line: &str, cwd: Option<&str>) -> windows::core::Result<(HANDLE, u32)> {
    let mut line: Vec<u16> = line.encode_utf16().chain([0]).collect();
    let folder = cwd.map(HSTRING::from);
    // SAFETY: all pointers belong to local variables that outlive the calls.
    unsafe {
        let shell: HWND = GetShellWindow();
        let mut pid = 0;
        GetWindowThreadProcessId(shell, Some(&mut pid));
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?;
        let mut token = HANDLE::default();
        let opened = OpenProcessToken(process, TOKEN_DUPLICATE, &mut token);
        let _ = CloseHandle(process);
        opened?;
        let mut primary = HANDLE::default();
        let access =
            TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY | TOKEN_DUPLICATE | TOKEN_ADJUST_DEFAULT | TOKEN_ADJUST_SESSIONID;
        let copied = DuplicateTokenEx(token, access, None, SecurityImpersonation, TokenPrimary, &mut primary);
        let _ = CloseHandle(token);
        copied?;
        let startup = STARTUPINFOW { cb: size_of::<STARTUPINFOW>() as u32, ..Default::default() };
        let mut info = PROCESS_INFORMATION::default();
        let folder = folder.as_ref().map_or(PCWSTR::null(), |f| PCWSTR(f.as_ptr()));
        let started = CreateProcessWithTokenW(
            primary,
            CREATE_PROCESS_LOGON_FLAGS(0),
            PCWSTR::null(),
            Some(PWSTR(line.as_mut_ptr())),
            CREATE_NO_WINDOW,
            None,
            folder,
            &startup,
            &mut info,
        );
        let _ = CloseHandle(primary);
        started?;
        let _ = CloseHandle(info.hThread);
        Ok((info.hProcess, info.dwProcessId))
    }
}

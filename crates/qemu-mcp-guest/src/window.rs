use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use qemu_mcp_proto::{Rect, Window, WindowAct};
use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, HANDLE, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, GetThreadDesktop, GetUserObjectInformationW, HDESK,
    OpenInputDesktop, UOI_NAME,
};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentThreadId, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_MENU;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GA_ROOTOWNER, GetAncestor, GetClassNameW, GetForegroundWindow, GetLastActivePopup, GetWindowRect,
    GetWindowTextW, GetWindowThreadProcessId, IsHungAppWindow, IsIconic, IsWindow, IsWindowVisible, IsZoomed,
    PostMessageW, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOZORDER,
    SetForegroundWindow, SetWindowPos, ShowWindowAsync, WM_CLOSE,
};
use windows::core::{BOOL, PWSTR};

use crate::input::{nudge, tap};
use crate::session::{Answer, fault, fault_with, value};
use crate::system::Handle;

/// The program that asks whether another one may run as an admin.
const PROMPT: &str = "consent.exe";
pub const PROMPT_IS_OPEN: &str = "an admin prompt is open";

pub fn handle(hwnd: i64) -> HWND {
    HWND(hwnd as isize as *mut _)
}

fn number(hwnd: HWND) -> i64 {
    hwnd.0 as isize as i64
}

/// Windows shows admin prompts and the lock screen on a desktop of its own. No program can see
/// that or type into it, whatever its rights are.
pub fn covered_by() -> Option<&'static str> {
    // SAFETY: the desktop is closed again. The other one belongs to this thread.
    let (is_ours, front) = unsafe {
        let is_ours = match OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) {
            Ok(shown) => {
                let own = GetThreadDesktop(GetCurrentThreadId()).map(desktop_name).unwrap_or_default();
                let name = desktop_name(shown);
                let _ = CloseDesktop(shown);
                name == own
            }
            Err(e) => e.code() != ERROR_ACCESS_DENIED.to_hresult(),
        };
        (is_ours, GetForegroundWindow())
    };
    // Windows can be told to show the prompt among the other windows, but it takes no input there.
    if is_ours && !process_of(front).eq_ignore_ascii_case(PROMPT) {
        return None;
    }
    let is_prompt = is_ours || is_running(PROMPT);
    Some(if is_prompt { PROMPT_IS_OPEN } else { "the guest is locked, or waits for somebody to sign in" })
}

fn process_of(window: HWND) -> String {
    let mut pid = 0;
    // SAFETY: the pointer belongs to a local variable. Without a window the call fails.
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    process_name(pid)
}

fn desktop_name(desktop: HDESK) -> String {
    let mut buffer = [0u16; 256];
    let mut size = 0;
    // SAFETY: the buffer has the size that is passed.
    let read = unsafe {
        let to = Some(buffer.as_mut_ptr().cast());
        GetUserObjectInformationW(HANDLE(desktop.0), UOI_NAME, to, size_of_val(&buffer) as u32, Some(&mut size))
    };
    let length = if read.is_ok() { (size as usize / 2).saturating_sub(1).min(buffer.len()) } else { 0 };
    String::from_utf16_lossy(&buffer[..length])
}

fn is_running(program: &str) -> bool {
    let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    // SAFETY: the entry belongs to this function and tells its size.
    unsafe {
        let Ok(all) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).map(Handle) else { return false };
        let mut more = Process32FirstW(all.0, &mut entry).is_ok();
        while more {
            let name = String::from_utf16_lossy(&entry.szExeFile);
            if name.split('\0').next().is_some_and(|name| name.eq_ignore_ascii_case(program)) {
                return true;
            }
            more = Process32NextW(all.0, &mut entry).is_ok();
        }
    }
    false
}

pub fn exists(hwnd: i64) -> bool {
    // SAFETY: any number may be passed.
    unsafe { IsWindow(Some(handle(hwnd))) }.as_bool()
}

/// The window that a user would call the one in front. Windows sometimes gives the focus to
/// one that nobody can see, such as the overflow of the taskbar.
pub fn front() -> Option<i64> {
    let windows = list();
    let window = windows.iter().find(|w| w.focused).or_else(|| windows.iter().find(|w| !w.minimized))?;
    Some(window.hwnd)
}

/// Visible windows with a title, front to back.
pub fn list() -> Vec<Window> {
    unsafe extern "system" fn collect(hwnd: HWND, list: LPARAM) -> BOOL {
        // SAFETY: `list` is the vector below, which outlives EnumWindows.
        unsafe { (*(list.0 as *mut Vec<HWND>)).push(hwnd) };
        true.into()
    }
    let mut handles: Vec<HWND> = Vec::new();
    // SAFETY: see above.
    let _ = unsafe { EnumWindows(Some(collect), LPARAM(&raw mut handles as isize)) };
    handles.into_iter().filter_map(describe).collect()
}

fn describe(hwnd: HWND) -> Option<Window> {
    // SAFETY: a window may disappear at any time; all of these calls then only fail.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || attribute::<u32>(hwnd, DWMWA_CLOAKED.0).unwrap_or(0) != 0 {
            return None;
        }
        let mut buffer = [0u16; 512];
        let length = GetWindowTextW(hwnd, &mut buffer);
        let title = String::from_utf16_lossy(&buffer[..length.max(0) as usize]);
        let length = GetClassNameW(hwnd, &mut buffer);
        let class = String::from_utf16_lossy(&buffer[..length.max(0) as usize]);
        if title.is_empty() || class == "Progman" {
            return None;
        }
        let rect = frame(hwnd).or_else(|| outer(hwnd))?;
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        Some(Window {
            hwnd: number(hwnd),
            title,
            class,
            pid,
            process: process_name(pid),
            rect: Rect { x: rect.left, y: rect.top, w: rect.right - rect.left, h: rect.bottom - rect.top },
            minimized: IsIconic(hwnd).as_bool(),
            focused: GetForegroundWindow() == hwnd,
        })
    }
}

/// What one sees of a window.
fn frame(hwnd: HWND) -> Option<RECT> {
    attribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS.0)
}

/// The window with the invisible borders that Windows adds for resizing.
fn outer(hwnd: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    // SAFETY: the pointer belongs to a local variable.
    unsafe { GetWindowRect(hwnd, &mut rect) }.ok()?;
    Some(rect)
}

fn attribute<T: Default>(hwnd: HWND, which: i32) -> Option<T> {
    let mut value = T::default();
    let which = windows::Win32::Graphics::Dwm::DWMWINDOWATTRIBUTE(which);
    // SAFETY: the pointer belongs to a local variable of the size that is passed.
    unsafe { DwmGetWindowAttribute(hwnd, which, (&raw mut value).cast(), size_of::<T>() as u32) }.ok()?;
    Some(value)
}

fn process_name(pid: u32) -> String {
    // SAFETY: any number may be passed.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.map(Handle);
    process.map_or_else(|_| String::new(), |process| program_of(&process))
}

/// The file name of the program that a process runs.
pub fn program_of(process: &Handle) -> String {
    let mut buffer = [0u16; 1024];
    let mut size = buffer.len() as u32;
    // SAFETY: the buffer has the size that is passed.
    let named =
        unsafe { QueryFullProcessImageNameW(process.0, PROCESS_NAME_WIN32, PWSTR(buffer.as_mut_ptr()), &mut size) };
    let path = String::from_utf16_lossy(&buffer[..if named.is_ok() { size as usize } else { 0 }]);
    path.rsplit('\\').next().unwrap_or_default().to_owned()
}

/// None of this waits for the program that owns the window, because it may hang.
pub fn act(hwnd: i64, act: WindowAct) -> Answer {
    let window = handle(hwnd);
    // SAFETY: a window may disappear at any time; all of these calls then only fail.
    unsafe {
        if !exists(hwnd) {
            return Err(fault("this window is gone"));
        }
        match act {
            WindowAct::Focus => return focus(window),
            WindowAct::Close => PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0)).map_err(fault)?,
            WindowAct::Minimize => _ = ShowWindowAsync(window, SW_MINIMIZE),
            WindowAct::Maximize => _ = ShowWindowAsync(window, SW_MAXIMIZE),
            WindowAct::Restore => _ = ShowWindowAsync(window, SW_RESTORE),
            WindowAct::Move(rect) => return place(window, rect),
        }
    }
    value(())
}

fn place(window: HWND, to: Rect) -> Answer {
    // SAFETY: as above.
    unsafe {
        // A maximized window would keep its state and look broken.
        if IsZoomed(window).as_bool() || IsIconic(window).as_bool() {
            let _ = ShowWindowAsync(window, SW_RESTORE);
            wait_until(|| !IsZoomed(window).as_bool() && !IsIconic(window).as_bool());
        }
        // The list shows the visible frame, so the place is meant for that as well.
        let border = match (outer(window), frame(window)) {
            (Some(outer), Some(frame)) => RECT {
                left: frame.left - outer.left,
                top: frame.top - outer.top,
                right: outer.right - frame.right,
                bottom: outer.bottom - frame.bottom,
            },
            _ => RECT::default(),
        };
        let (x, y) = (to.x - border.left, to.y - border.top);
        let (w, h) = (to.w + border.left + border.right, to.h + border.top + border.bottom);
        let how = SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
        SetWindowPos(window, None, x, y, w, h, how).map_err(fault)?;
    }
    value(())
}

/// Up to a second.
fn wait_until(is_done: impl Fn() -> bool) -> bool {
    let begin = Instant::now();
    while !is_done() {
        if begin.elapsed() > Duration::from_secs(1) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

/// Returns the window as it is afterwards, if that has worked.
pub fn bring_to_front(hwnd: i64) -> Option<Window> {
    let window = handle(hwnd);
    let now = describe(window)?;
    if now.focused {
        return Some(now);
    }
    focus(window).ok()?;
    describe(window)
}

fn focus(window: HWND) -> Answer {
    // SAFETY: as above.
    unsafe {
        if IsIconic(window).as_bool() {
            let _ = ShowWindowAsync(window, SW_RESTORE);
            wait_until(|| !IsIconic(window).as_bool());
        }
        // A window with an open dialog cannot have the focus, its dialog can.
        let target = GetLastActivePopup(window);
        let target = if IsWindowVisible(target).as_bool() { target } else { window };
        for attempt in 0..6 {
            // Windows only lets the program take the focus from which the last input came.
            match attempt {
                0..3 => nudge(),
                3 => share_input(GetForegroundWindow(), target),
                // Closes an open menu, which also keeps the focus. But it opens the menu of
                // some programs.
                _ => tap(VK_MENU),
            }
            let _ = SetForegroundWindow(target);
            std::thread::sleep(Duration::from_millis(60));
            let front = GetForegroundWindow();
            if front == target || front == window || GetAncestor(front, GA_ROOTOWNER) == window {
                return value(());
            }
        }
    }
    Err(fault_with("Windows did not give the focus to this window", "click into it with mouse"))
}

/// Threads that share their input also share the right to set the window in front.
fn share_input(front: HWND, target: HWND) {
    // SAFETY: as above.
    let (is_hung, there) = unsafe {
        (IsHungAppWindow(front).as_bool() || IsHungAppWindow(target).as_bool(), GetWindowThreadProcessId(front, None))
    };
    if is_hung || there == 0 {
        return;
    }
    // Windows only notices after 5 seconds that a program hangs, and before that this would
    // hang with it. So it happens on a thread that may be left behind.
    let target = number(target);
    let (done, is_done) = channel();
    std::thread::spawn(move || {
        // SAFETY: as above.
        unsafe {
            let here = GetCurrentThreadId();
            if AttachThreadInput(here, there, true).as_bool() {
                let _ = SetForegroundWindow(handle(target));
                let _ = AttachThreadInput(here, there, false);
            }
        }
        let _ = done.send(());
    });
    let _ = is_done.recv_timeout(Duration::from_secs(1));
}

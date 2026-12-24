use std::time::Duration;

use qemu_mcp_proto::{Rect, Window, WindowAct};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_MENU;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetForegroundWindow, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
    IsWindow, IsWindowVisible, PostMessageW, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SWP_NOZORDER, SetForegroundWindow,
    SetWindowPos, ShowWindow, WM_CLOSE,
};
use windows::core::{BOOL, PWSTR};

use crate::input::tap;
use crate::session::{Answer, fault, fault_with, value};

pub fn handle(hwnd: i64) -> HWND {
    HWND(hwnd as isize as *mut _)
}

pub fn foreground() -> i64 {
    // SAFETY: no pointers are passed.
    unsafe { GetForegroundWindow() }.0 as isize as i64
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
    let front = foreground();
    handles.into_iter().filter_map(|hwnd| describe(hwnd, front)).collect()
}

fn describe(hwnd: HWND, front: i64) -> Option<Window> {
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
        let mut rect = RECT::default();
        match attribute::<RECT>(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS.0) {
            Some(frame) => rect = frame,
            None => GetWindowRect(hwnd, &mut rect).ok()?,
        }
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let number = hwnd.0 as isize as i64;
        Some(Window {
            hwnd: number,
            title,
            class,
            pid,
            process: process_name(pid),
            rect: Rect { x: rect.left, y: rect.top, w: rect.right - rect.left, h: rect.bottom - rect.top },
            minimized: IsIconic(hwnd).as_bool(),
            focused: number == front,
        })
    }
}

fn attribute<T: Default>(hwnd: HWND, which: i32) -> Option<T> {
    let mut value = T::default();
    let which = windows::Win32::Graphics::Dwm::DWMWINDOWATTRIBUTE(which);
    // SAFETY: the pointer belongs to a local variable of the size that is passed.
    unsafe { DwmGetWindowAttribute(hwnd, which, (&raw mut value).cast(), size_of::<T>() as u32) }.ok()?;
    Some(value)
}

fn process_name(pid: u32) -> String {
    let mut buffer = [0u16; 1024];
    let mut size = buffer.len() as u32;
    // SAFETY: the buffer has the size that is passed.
    unsafe {
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return String::new() };
        let result = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buffer.as_mut_ptr()), &mut size);
        let _ = CloseHandle(process);
        if result.is_err() {
            return String::new();
        }
    }
    let path = String::from_utf16_lossy(&buffer[..size as usize]);
    path.rsplit('\\').next().unwrap_or_default().to_owned()
}

pub fn act(hwnd: i64, act: WindowAct) -> Answer {
    let window = handle(hwnd);
    // SAFETY: a window may disappear at any time; all of these calls then only fail.
    unsafe {
        if !IsWindow(Some(window)).as_bool() {
            return Err(fault("this window is gone"));
        }
        match act {
            WindowAct::Focus => return focus(window),
            WindowAct::Close => PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0)).map_err(fault)?,
            WindowAct::Minimize => _ = ShowWindow(window, SW_MINIMIZE),
            WindowAct::Maximize => _ = ShowWindow(window, SW_MAXIMIZE),
            WindowAct::Restore => _ = ShowWindow(window, SW_RESTORE),
            WindowAct::Move(r) => SetWindowPos(window, None, r.x, r.y, r.w, r.h, SWP_NOZORDER).map_err(fault)?,
        }
    }
    value(())
}

/// Windows only lets a program take the focus after input, so press Alt first.
fn focus(window: HWND) -> Answer {
    // SAFETY: as above.
    unsafe {
        if IsIconic(window).as_bool() {
            let _ = ShowWindow(window, SW_RESTORE);
        }
        for _ in 0..5 {
            tap(VK_MENU);
            let _ = SetForegroundWindow(window);
            std::thread::sleep(Duration::from_millis(80));
            if GetForegroundWindow() == window {
                return value(());
            }
        }
    }
    Err(fault_with("Windows did not give the focus to this window", "click into it with mouse"))
}

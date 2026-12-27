use std::time::Duration;

use qemu_mcp_proto::Fault;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE,
    MAPVK_VK_TO_VSC, MapVirtualKeyW, SendInput, VIRTUAL_KEY, VK_RETURN, VK_TAB,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
};
use windows::core::w;

use crate::session::{Answer, Call, fault, fault_with, value};

/// CF_UNICODETEXT
const TEXT: u32 = 13;

/// Notepad of Windows 11 loses and repeats characters that come faster than every 8 ms.
const TYPING_PAUSE: Duration = Duration::from_millis(10);

fn key(vk: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    }
}

fn send(events: &[INPUT]) -> bool {
    // SAFETY: the events are complete and their size is the real one.
    unsafe { SendInput(events, size_of::<INPUT>() as i32) == events.len() as u32 }
}

/// Down and up again, with the code of the real key, because some programs only look at that.
fn press(vk: VIRTUAL_KEY) -> Vec<INPUT> {
    // SAFETY: no pointers are passed.
    let scan = unsafe { MapVirtualKeyW(u32::from(vk.0), MAPVK_VK_TO_VSC) } as u16;
    vec![key(vk, scan, KEYBD_EVENT_FLAGS(0)), key(vk, scan, KEYEVENTF_KEYUP)]
}

pub fn tap(vk: VIRTUAL_KEY) {
    send(&press(vk));
}

/// Input that does nothing: the mouse moves by 0 pixels.
pub fn nudge() {
    send(&[INPUT { r#type: INPUT_MOUSE, ..Default::default() }]);
}

/// Types any character, whatever the keyboard layout is.
pub fn type_text(call: &Call, text: &str) -> Answer {
    let nothing = VIRTUAL_KEY(0);
    for c in text.replace("\r\n", "\n").chars() {
        if call.is_cancelled() {
            break;
        }
        let mut units = [0; 2];
        // All events of a character go out together, or others may get between them.
        let events: Vec<INPUT> = match c {
            '\n' | '\r' => press(VK_RETURN),
            '\t' => press(VK_TAB),
            _ => c
                .encode_utf16(&mut units)
                .iter()
                .flat_map(|&u| {
                    [key(nothing, u, KEYEVENTF_UNICODE), key(nothing, u, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP)]
                })
                .collect(),
        };
        if !send(&events) {
            return Err(fault_with(
                "Windows refused the input, as it does while an admin prompt or the lock screen is open",
                "use keyboard with via=host",
            ));
        }
        std::thread::sleep(TYPING_PAUSE);
    }
    value(())
}

/// The clipboard needs an owner, and that has to be a window of the same thread.
struct Owner(HWND);

impl Owner {
    fn new() -> windows::core::Result<Self> {
        // SAFETY: the names are constants. Such a window is never visible.
        let window = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                None,
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        };
        window.map(Self)
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        // SAFETY: the window belongs to this thread.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

/// Another program may hold the clipboard for a moment.
fn with_clipboard<T>(use_it: impl FnOnce() -> windows::core::Result<T>) -> Result<T, Fault> {
    let owner = Owner::new().map_err(fault)?;
    for _ in 0..40 {
        // SAFETY: the clipboard is closed again before its owner goes.
        unsafe {
            if OpenClipboard(Some(owner.0)).is_ok() {
                let result = use_it();
                let _ = CloseClipboard();
                return result.map_err(fault);
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(fault("another program does not release the clipboard"))
}

pub fn clipboard_get() -> Answer {
    // SAFETY: Windows owns the memory while the clipboard is open, and tells its size.
    let text = with_clipboard(|| unsafe {
        if IsClipboardFormatAvailable(TEXT).is_err() {
            return Ok(None);
        }
        let memory = HGLOBAL(GetClipboardData(TEXT)?.0);
        let units = GlobalLock(memory).cast::<u16>();
        if units.is_null() {
            return Ok(None);
        }
        let units_all = std::slice::from_raw_parts(units, GlobalSize(memory) / 2);
        let length = units_all.iter().position(|u| *u == 0).unwrap_or(units_all.len());
        let text = String::from_utf16_lossy(&units_all[..length]);
        let _ = GlobalUnlock(memory);
        Ok(Some(text))
    })?;
    value(text.map(|t| t.replace("\r\n", "\n")))
}

pub fn clipboard_set(text: &str) -> Answer {
    // Programs expect lines to end with both characters.
    let text = text.replace("\r\n", "\n").replace('\n', "\r\n");
    let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
    // SAFETY: the block has room for all units. Windows owns it after SetClipboardData.
    with_clipboard(|| unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, units.len() * 2)?;
        let to = GlobalLock(memory).cast::<u16>();
        std::ptr::copy_nonoverlapping(units.as_ptr(), to, units.len());
        let _ = GlobalUnlock(memory);
        if let Err(e) = EmptyClipboard().and_then(|()| SetClipboardData(TEXT, Some(HANDLE(memory.0)))) {
            let _ = GlobalFree(Some(memory));
            return Err(e);
        }
        Ok(())
    })?;
    value(())
}

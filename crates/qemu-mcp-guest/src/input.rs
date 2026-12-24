use std::time::Duration;

use qemu_mcp_proto::Fault;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, SendInput,
    VIRTUAL_KEY, VK_RETURN, VK_TAB,
};

use crate::session::{Answer, fault, fault_with, value};

/// CF_UNICODETEXT
const TEXT: u32 = 13;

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

pub fn tap(vk: VIRTUAL_KEY) {
    send(&[key(vk, 0, KEYBD_EVENT_FLAGS(0)), key(vk, 0, KEYEVENTF_KEYUP)]);
}

/// Types any character, whatever the keyboard layout is.
pub fn type_text(text: &str) -> Answer {
    let nothing = VIRTUAL_KEY(0);
    for c in text.replace("\r\n", "\n").chars() {
        let mut units = [0; 2];
        let events: Vec<INPUT> = match c {
            '\n' => vec![key(VK_RETURN, 0, KEYBD_EVENT_FLAGS(0)), key(VK_RETURN, 0, KEYEVENTF_KEYUP)],
            '\t' => vec![key(VK_TAB, 0, KEYBD_EVENT_FLAGS(0)), key(VK_TAB, 0, KEYEVENTF_KEYUP)],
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
        std::thread::sleep(Duration::from_millis(3));
    }
    value(())
}

/// Another program may hold the clipboard for a moment.
fn with_clipboard<T>(use_it: impl FnOnce() -> windows::core::Result<T>) -> Result<T, Fault> {
    for _ in 0..20 {
        // SAFETY: no pointers are passed, and the clipboard is closed again.
        unsafe {
            if OpenClipboard(None).is_ok() {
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
    value(text)
}

pub fn clipboard_set(text: &str) -> Answer {
    let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
    // SAFETY: the block has room for all units. Windows owns it after SetClipboardData.
    with_clipboard(|| unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, units.len() * 2)?;
        let to = GlobalLock(memory).cast::<u16>();
        std::ptr::copy_nonoverlapping(units.as_ptr(), to, units.len());
        let _ = GlobalUnlock(memory);
        EmptyClipboard()?;
        if let Err(e) = SetClipboardData(TEXT, Some(HANDLE(memory.0))) {
            let _ = GlobalFree(Some(memory));
            return Err(e);
        }
        Ok(())
    })?;
    value(())
}

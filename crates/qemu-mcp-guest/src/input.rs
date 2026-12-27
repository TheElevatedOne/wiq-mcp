use std::time::{Duration, Instant};

use qemu_mcp_proto::{Fault, Typed};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE,
    MAPVK_VK_TO_VSC, MapVirtualKeyW, SendInput, VIRTUAL_KEY, VK_CONTROL, VK_RETURN, VK_TAB, VK_V,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
};
use windows::core::w;

use crate::session::{Answer, Call, fault, fault_with, value};
use crate::ui;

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

pub fn type_text(call: &Call, text: &str, paste: bool) -> Answer {
    ui::before_typing();
    let differs = if paste {
        through_the_clipboard(call, text)?
    } else {
        type_out(call, text)?;
        ui::after_typing(text)
    };
    value(Typed { differs })
}

/// Types any character, whatever the keyboard layout is.
fn type_out(call: &Call, text: &str) -> Result<(), Fault> {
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
            return Err(refused());
        }
        std::thread::sleep(TYPING_PAUSE);
    }
    Ok(())
}

/// Fast, and no program loses any of it. The clipboard gets back what it held.
fn through_the_clipboard(call: &Call, text: &str) -> Result<Option<String>, Fault> {
    // SAFETY: the name is a constant.
    let private = unsafe { RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing")) };
    let mark = || (private, vec![0; 4]);
    let mut old = with_clipboard(|| Ok(held()))?;
    if !old.is_empty() {
        old.push(mark());
    }
    put(&[(TEXT, units(text)), mark()]).inspect_err(|_| drop(put(&old)))?;
    let begin = Instant::now();
    let (control, letter) = (press(VK_CONTROL), press(VK_V));
    // A program that has copied something and hangs may have taken all the time of the host.
    let is_sent = !call.is_cancelled() && send(&[control[0], letter[0], letter[1], control[1]]);
    let differs = if is_sent { ui::after_typing(text) } else { None };
    // The program reads the clipboard when it gets round to the keys.
    std::thread::sleep(Duration::from_millis(300).saturating_sub(begin.elapsed()));
    // Unless somebody has copied something else meanwhile. The text is typed, so a clipboard
    // that cannot be given back is no failure.
    let text = text.replace("\r\n", "\n");
    if clipboard_text().is_ok_and(|now| now.as_ref() == Some(&text)) {
        let _ = put(&old);
    }
    if is_sent { Ok(differs) } else { Err(refused()) }
}

fn refused() -> Fault {
    fault_with(
        "Windows refused the input, as it does while an admin prompt or the lock screen is open",
        "use keyboard with via=host",
    )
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
    value(clipboard_text()?)
}

fn clipboard_text() -> Result<Option<String>, Fault> {
    let bytes = with_clipboard(|| Ok(read(TEXT)))?;
    Ok(bytes.map(|bytes| {
        let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
        let end = units.iter().position(|u| *u == 0).unwrap_or(units.len());
        String::from_utf16_lossy(&units[..end]).replace("\r\n", "\n")
    }))
}

pub fn clipboard_set(text: &str) -> Answer {
    put(&[(TEXT, units(text))])?;
    value(())
}

/// As the clipboard wants it: lines end with both characters, and the text with 0.
fn units(text: &str) -> Vec<u8> {
    let text = text.replace("\r\n", "\n").replace('\n', "\r\n");
    text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect()
}

/// What the clipboard holds in formats that are plain memory and mean something without the
/// program that has copied them. The clipboard is open.
fn held() -> Vec<(u32, Vec<u8>)> {
    const FILES: u32 = 15;
    const PICTURE: u32 = 17;
    let named = [w!("HTML Format"), w!("Rich Text Format"), w!("PNG"), w!("Preferred DropEffect")];
    // SAFETY: the names are constants.
    let named = named.map(|name| unsafe { RegisterClipboardFormatW(name) });
    [TEXT, FILES, PICTURE].into_iter().chain(named).filter_map(|f| Some((f, read(f)?))).collect()
}

/// The clipboard is open.
fn read(format: u32) -> Option<Vec<u8>> {
    // SAFETY: Windows owns the memory while the clipboard is open, and tells its size.
    unsafe {
        IsClipboardFormatAvailable(format).ok()?;
        let memory = HGLOBAL(GetClipboardData(format).ok()?.0);
        let from = GlobalLock(memory).cast::<u8>();
        if from.is_null() {
            return None;
        }
        let bytes = std::slice::from_raw_parts(from, GlobalSize(memory)).to_vec();
        let _ = GlobalUnlock(memory);
        Some(bytes)
    }
}

/// Replaces what the clipboard holds.
fn put(all: &[(u32, Vec<u8>)]) -> Result<(), Fault> {
    with_clipboard(|| {
        // SAFETY: the clipboard is open.
        unsafe { EmptyClipboard() }?;
        all.iter().try_for_each(|(format, bytes)| {
            // SAFETY: the block has room for all bytes. Windows owns it after SetClipboardData.
            unsafe {
                let memory = GlobalAlloc(GMEM_MOVEABLE, bytes.len())?;
                let to = GlobalLock(memory).cast::<u8>();
                if !to.is_null() {
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), to, bytes.len());
                }
                let _ = GlobalUnlock(memory);
                SetClipboardData(*format, Some(HANDLE(memory.0))).map(drop).inspect_err(|_| {
                    let _ = GlobalFree(Some(memory));
                })
            }
        })
    })
}

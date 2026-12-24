use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use qemu_mcp_proto::{Info, VERSION};
use sha2::{Digest, Sha256};
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, FILETIME, GetLastError, HANDLE, SYSTEMTIME};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows::Win32::System::SystemInformation::{GetTickCount64, SetSystemTime};
use windows::Win32::System::Threading::{CreateMutexW, GetCurrentProcess, OpenProcessToken};
use windows::Win32::System::Time::FileTimeToSystemTime;
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
use windows::core::{HSTRING, w};

use crate::session::{Answer, fault, value};

/// Coordinates have to be real pixels, or they would not match the host's screenshots.
pub fn prepare_process() {
    // SAFETY: called once, before any window or thread exists.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    // Keeps the hash of the program that runs, also after an update has replaced the file.
    std::thread::spawn(own_hash);
}

pub fn is_only_instance() -> bool {
    for _ in 0..30 {
        // SAFETY: the name is a constant. The handle is kept on purpose, until the process ends.
        unsafe {
            let Ok(mutex) = CreateMutexW(None, false, w!("Local\\qemu-mcp-guest")) else { return true };
            if GetLastError() != ERROR_ALREADY_EXISTS {
                return true;
            }
            let _ = CloseHandle(mutex);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    false
}

fn own_hash() -> &'static str {
    static HASH: OnceLock<String> = OnceLock::new();
    HASH.get_or_init(|| {
        let bytes = std::env::current_exe().and_then(std::fs::read).unwrap_or_default();
        hex(&Sha256::digest(bytes))
    })
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn info() -> Info {
    // SAFETY: no pointers are passed.
    let (screen, uptime_s) =
        unsafe { ((GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)), GetTickCount64() / 1000) };
    Info {
        version: VERSION.into(),
        sha256: own_hash().into(),
        os: os_name(),
        user: std::env::var("USERNAME").unwrap_or_default(),
        elevated: is_elevated(),
        screen,
        unix_ms: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64),
        uptime_s,
    }
}

fn os_name() -> String {
    let read = |name: &str| {
        let mut buffer = [0u16; 128];
        let mut size = size_of_val(&buffer) as u32;
        // SAFETY: the buffer has the size that is passed.
        let result = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion"),
                &HSTRING::from(name),
                RRF_RT_REG_SZ,
                None,
                Some(buffer.as_mut_ptr().cast()),
                Some(&mut size),
            )
        };
        let length = if result.is_ok() { (size as usize / 2).saturating_sub(1) } else { 0 };
        String::from_utf16_lossy(&buffer[..length])
    };
    let build = read("CurrentBuildNumber");
    let mut name = read("ProductName");
    // Windows 11 still calls itself 10 here.
    if build.parse::<u32>().is_ok_and(|b| b >= 22000) {
        name = name.replace("Windows 10", "Windows 11");
    }
    format!("{name} {} (build {build})", read("DisplayVersion"))
}

pub fn is_elevated() -> bool {
    let mut token = HANDLE::default();
    let mut elevation = TOKEN_ELEVATION::default();
    let mut size = 0;
    // SAFETY: the pointers belong to local variables of the sizes that are passed.
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let result = GetTokenInformation(
            token,
            TokenElevation,
            Some((&raw mut elevation).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut size,
        );
        let _ = CloseHandle(token);
        result.is_ok() && elevation.TokenIsElevated != 0
    }
}

pub fn set_clock(unix_ms: i64) -> Answer {
    // FILETIME counts 100 ns since 1601.
    let ticks = (unix_ms + 11_644_473_600_000) * 10_000;
    let time = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let mut system = SYSTEMTIME::default();
    // SAFETY: the pointers belong to local variables.
    unsafe {
        FileTimeToSystemTime(&time, &mut system).map_err(fault)?;
        SetSystemTime(&system).map_err(fault)?;
    }
    value(())
}

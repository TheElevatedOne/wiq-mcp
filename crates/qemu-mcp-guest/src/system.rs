use std::os::windows::io::IntoRawHandle;
use std::process::Child;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use qemu_mcp_proto::{Info, VERSION};
use sha2::{Digest, Sha256};
use windows::Win32::Foundation::{
    CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, FILETIME,
    GetLastError, HANDLE, SYSTEMTIME,
};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows::Win32::System::SystemInformation::{GetTickCount64, SetSystemTime};
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, GetProcessId, MEMORY_PRIORITY_INFORMATION, MEMORY_PRIORITY_NORMAL,
    NORMAL_PRIORITY_CLASS, OpenMutexW, OpenProcessToken, ProcessMemoryPriority, SYNCHRONIZATION_SYNCHRONIZE,
    SetPriorityClass, SetProcessInformation,
};
use windows::Win32::System::Time::FileTimeToSystemTime;
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
use windows::core::{HSTRING, PCWSTR, w};

use crate::session::{Answer, fault, value};

/// Something of Windows that is closed when nobody needs it any more.
pub struct Handle(pub HANDLE);

// SAFETY: these handles of files, processes and the like may be used from every thread.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle is ours and still open.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

impl From<Child> for Handle {
    fn from(child: Child) -> Self {
        Self(HANDLE(child.into_raw_handle()))
    }
}

impl Handle {
    pub fn try_clone(&self) -> windows::core::Result<Self> {
        let mut copy = HANDLE::default();
        // SAFETY: the pointer belongs to a local variable, and the handle is open.
        unsafe {
            let here = GetCurrentProcess();
            DuplicateHandle(here, self.0, here, &mut copy, 0, false, DUPLICATE_SAME_ACCESS)?;
        }
        Ok(Self(copy))
    }

    /// Of a process.
    pub fn pid(&self) -> u32 {
        // SAFETY: the handle is open.
        unsafe { GetProcessId(self.0) }
    }
}

pub fn prepare_process() {
    // SAFETY: called once, before any window or thread exists. The pointer belongs to a
    // local variable of the size that is passed.
    unsafe {
        // Coordinates have to be real pixels, or they would not match the host's screenshots.
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        // The Task Scheduler starts programs below normal priority, and all that the helper
        // starts would inherit that.
        let _ = SetPriorityClass(GetCurrentProcess(), NORMAL_PRIORITY_CLASS);
        let memory = MEMORY_PRIORITY_INFORMATION { MemoryPriority: MEMORY_PRIORITY_NORMAL };
        let size = size_of_val(&memory) as u32;
        let _ = SetProcessInformation(GetCurrentProcess(), ProcessMemoryPriority, (&raw const memory).cast(), size);
    }
    // Keeps the hash of the program that runs, also after an update has replaced the file.
    std::thread::spawn(own_hash);
}

/// Every helper holds this until it ends.
const MUTEX: PCWSTR = w!("Local\\qemu-mcp-guest");

pub fn is_only_instance() -> bool {
    for _ in 0..150 {
        // SAFETY: the name is a constant. The handle is kept on purpose, until the process ends.
        unsafe {
            // Without the rights of the other helper this fails: then there is one as well.
            if let Ok(mutex) = CreateMutexW(None, false, MUTEX) {
                if GetLastError() != ERROR_ALREADY_EXISTS {
                    return true;
                }
                let _ = CloseHandle(mutex);
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

pub fn another_instance() -> bool {
    // SAFETY: the name is a constant.
    match unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, MUTEX) }.map(Handle) {
        Ok(_) => true,
        Err(e) => e.code() == ERROR_ACCESS_DENIED.to_hresult(),
    }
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
    let mut size = size_of::<TOKEN_ELEVATION>() as u32;
    // SAFETY: the pointers belong to local variables of the sizes that are passed.
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let token = Handle(token);
        let to = (&raw mut elevation).cast();
        GetTokenInformation(token.0, TokenElevation, Some(to), size, &mut size).is_ok()
            && elevation.TokenIsElevated != 0
    }
}

pub fn set_clock(unix_ms: i64) -> Answer {
    // FILETIME counts 100 ns since 1601.
    let ticks = unix_ms.checked_add(11_644_473_600_000).and_then(|ms| ms.checked_mul(10_000));
    let ticks = ticks.ok_or_else(|| fault("there is no such time"))?;
    let time = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let mut system = SYSTEMTIME::default();
    // SAFETY: the pointers belong to local variables.
    unsafe {
        FileTimeToSystemTime(&time, &mut system).map_err(fault)?;
        SetSystemTime(&system).map_err(fault)?;
    }
    value(())
}

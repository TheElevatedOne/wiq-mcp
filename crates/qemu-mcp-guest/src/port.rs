//! The virtio-serial port. Reading and writing overlap, because a plain handle would make
//! every write wait for the end of the pending read.

use std::io;

use qemu_mcp_proto::PORT_NAME;
use windows::Win32::Foundation::{CloseHandle, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING, ReadFile, WriteFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::core::HSTRING;

/// Longer than this nobody on the host reads the port.
const WRITE_PATIENCE_MS: u32 = 30_000;

pub struct Port(HANDLE);

// SAFETY: a file handle may be used from every thread.
unsafe impl Send for Port {}
unsafe impl Sync for Port {}

impl Drop for Port {
    fn drop(&mut self) {
        // SAFETY: the handle is ours and still open.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

struct Event(HANDLE);

impl Event {
    fn new() -> io::Result<Self> {
        // SAFETY: no pointers are passed.
        Ok(Self(unsafe { CreateEventW(None, true, false, None) }?))
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: the handle is ours and still open.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

impl Port {
    pub fn open() -> io::Result<Self> {
        let path = HSTRING::from(format!(r"\\.\Global\{PORT_NAME}"));
        let access = (GENERIC_READ | GENERIC_WRITE).0;
        // SAFETY: `path` outlives the call.
        let handle =
            unsafe { CreateFileW(&path, access, FILE_SHARE_NONE, None, OPEN_EXISTING, FILE_FLAG_OVERLAPPED, None) }?;
        Ok(Self(handle))
    }

    /// Waits for bytes. 0 means that the host has closed its side.
    pub fn read(&self, buffer: &mut [u8]) -> io::Result<usize> {
        self.overlapped(INFINITE, |handle, overlapped| unsafe {
            ReadFile(handle, Some(buffer), None, Some(overlapped))
        })
    }

    pub fn write_all(&self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            let part = &bytes[..bytes.len().min(32 * 1024)];
            let written = self.overlapped(WRITE_PATIENCE_MS, |handle, overlapped| unsafe {
                WriteFile(handle, Some(part), None, Some(overlapped))
            })?;
            if written == 0 {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            bytes = &bytes[written..];
        }
        Ok(())
    }

    fn overlapped(
        &self,
        patience: u32,
        start: impl FnOnce(HANDLE, *mut OVERLAPPED) -> windows::core::Result<()>,
    ) -> io::Result<usize> {
        let event = Event::new()?;
        let mut overlapped = OVERLAPPED { hEvent: event.0, ..Default::default() };
        if let Err(e) = start(self.0, &mut overlapped)
            && e.code() != ERROR_IO_PENDING.to_hresult()
        {
            return Err(e.into());
        }
        let mut count = 0;
        // SAFETY: `overlapped` and the buffer stay in place until the operation has ended,
        // because the last call waits for that also after a cancellation.
        unsafe {
            if WaitForSingleObject(event.0, patience) != WAIT_OBJECT_0 {
                let _ = CancelIoEx(self.0, Some(&overlapped));
            }
            GetOverlappedResult(self.0, &overlapped, &mut count, true)?;
        }
        Ok(count as usize)
    }
}

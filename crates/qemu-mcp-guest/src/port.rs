//! The virtio-serial port. Reading and writing overlap, because a plain handle would make
//! every write wait for the end of the pending read.
//!
//! How the driver of virtio-win behaves (vioserial/sys/Port.c):
//! - A read that waits stays when the host leaves, and goes on with the bytes of the next
//!   host. Only a new read without a host fails.
//! - A write without a host fails at once, also in the moment in which the host has just
//!   come and its first bytes are already here.
//! - A write that waits cannot be cancelled. QEMU drops its bytes when the host leaves.

use std::io;
use std::time::{Duration, Instant};

use qemu_mcp_proto::PORT_NAME;
use windows::Win32::Foundation::{ERROR_IO_PENDING, ERROR_NO_SYSTEM_RESOURCES, GENERIC_READ, GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING, ReadFile, WriteFile,
};
use windows::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::CreateEventW;
use windows::core::HSTRING;

use crate::system::Handle;

/// Tests set this to the name of a pipe.
const PATH_VARIABLE: &str = "QEMU_MCP_PORT";

pub struct Port(Handle);

impl Port {
    pub fn open() -> io::Result<Self> {
        let path = std::env::var(PATH_VARIABLE).unwrap_or_else(|_| format!(r"\\.\Global\{PORT_NAME}"));
        let access = (GENERIC_READ | GENERIC_WRITE).0;
        // SAFETY: the path outlives the call.
        let handle = unsafe {
            CreateFileW(&HSTRING::from(path), access, FILE_SHARE_NONE, None, OPEN_EXISTING, FILE_FLAG_OVERLAPPED, None)
        }?;
        Ok(Self(Handle(handle)))
    }

    /// Waits for bytes. `None` means that no host is there.
    pub fn read(&self, buffer: &mut [u8]) -> io::Result<Option<usize>> {
        let read =
            self.overlapped(|handle, overlapped| unsafe { ReadFile(handle, Some(buffer), None, Some(overlapped)) });
        match read {
            Ok(count) => Ok(Some(count).filter(|n| *n > 0)),
            Err(e) if e.code() == ERROR_NO_SYSTEM_RESOURCES.to_hresult() => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Returns when the host has taken all bytes, or when nobody has wanted them for as long
    /// as `patience`.
    pub fn write_all(&self, mut bytes: &[u8], patience: Duration) -> io::Result<()> {
        let mut refused: Option<Instant> = None;
        while !bytes.is_empty() {
            let part = &bytes[..bytes.len().min(32 * 1024)];
            let written =
                self.overlapped(|handle, overlapped| unsafe { WriteFile(handle, Some(part), None, Some(overlapped)) });
            match written {
                Ok(count @ 1..) => {
                    bytes = &bytes[count..];
                    refused = None;
                }
                Err(e) if refused.is_some_and(|since| since.elapsed() > patience) => return Err(e.into()),
                _ => {
                    refused.get_or_insert_with(Instant::now);
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
        Ok(())
    }

    fn overlapped(
        &self,
        start: impl FnOnce(HANDLE, *mut OVERLAPPED) -> windows::core::Result<()>,
    ) -> windows::core::Result<usize> {
        // SAFETY: no pointers are passed.
        let event = Handle(unsafe { CreateEventW(None, true, false, None) }?);
        let mut overlapped = OVERLAPPED { hEvent: event.0, ..Default::default() };
        if let Err(e) = start(self.0.0, &mut overlapped)
            && e.code() != ERROR_IO_PENDING.to_hresult()
        {
            return Err(e);
        }
        let mut count = 0;
        // SAFETY: `overlapped` and the buffer stay in place until the operation has ended,
        // because this call waits for that.
        unsafe { GetOverlappedResult(self.0.0, &overlapped, &mut count, true) }?;
        Ok(count as usize)
    }
}

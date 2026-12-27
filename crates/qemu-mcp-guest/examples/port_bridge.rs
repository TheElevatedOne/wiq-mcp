//! For tests under Wine: a named pipe in place of the virtio-serial port, joined to a TCP
//! port of this computer in place of QEMU.
//!
//!     port_bridge.exe <pipe> <tcp port>
//!
//! It behaves like QEMU and the driver do: hosts come and go without the guest being told,
//! what the guest writes without a host is thrown away, and a host that does not read stops
//! the guest.

#[cfg(windows)]
fn main() {
    let mut args = std::env::args().skip(1);
    let (Some(pipe), Some(port)) = (args.next(), args.next().and_then(|p| p.parse().ok())) else {
        eprintln!("port_bridge.exe <pipe> <tcp port>");
        std::process::exit(2);
    };
    if let Err(e) = bridge::run(&pipe, port) {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
mod bridge {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use windows::Win32::Foundation::{CloseHandle, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, HANDLE};
    use windows::Win32::Storage::FileSystem::{FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile};
    use windows::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
    };
    use windows::Win32::System::Threading::CreateEventW;
    use windows::core::{Error, HSTRING, Result};

    struct Pipe(HANDLE);

    // SAFETY: a pipe handle may be used from every thread.
    unsafe impl Send for Pipe {}
    unsafe impl Sync for Pipe {}

    impl Pipe {
        fn new(name: &str) -> Result<Self> {
            let mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT;
            let access = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
            // SAFETY: the name outlives the call.
            let handle = unsafe { CreateNamedPipeW(&HSTRING::from(name), access, mode, 1, 65536, 65536, 0, None) };
            if handle.is_invalid() { Err(Error::from_thread()) } else { Ok(Self(handle)) }
        }

        fn finish(&self, start: impl FnOnce(*mut OVERLAPPED) -> Result<()>) -> Result<usize> {
            // SAFETY: `overlapped` and the buffer of `start` stay in place until the operation has ended.
            unsafe {
                let event = CreateEventW(None, true, false, None)?;
                let mut overlapped = OVERLAPPED { hEvent: event, ..Default::default() };
                let mut count = 0;
                let result = match start(&mut overlapped) {
                    Err(e) if e.code() != ERROR_IO_PENDING.to_hresult() => Err(e),
                    _ => GetOverlappedResult(self.0, &overlapped, &mut count, true),
                };
                let _ = CloseHandle(event);
                result.map(|()| count as usize)
            }
        }

        fn wait_for_guest(&self) -> Result<()> {
            match self.finish(|o| unsafe { ConnectNamedPipe(self.0, Some(o)) }) {
                Err(e) if e.code() != ERROR_PIPE_CONNECTED.to_hresult() => Err(e),
                _ => Ok(()),
            }
        }

        fn read(&self, buffer: &mut [u8]) -> Result<usize> {
            self.finish(|o| unsafe { ReadFile(self.0, Some(buffer), None, Some(o)) })
        }

        fn write(&self, bytes: &[u8]) -> Result<usize> {
            self.finish(|o| unsafe { WriteFile(self.0, Some(bytes), None, Some(o)) })
        }
    }

    pub fn run(name: &str, port: u16) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let pipe = Arc::new(Pipe::new(name)?);
        let listener = TcpListener::bind(("127.0.0.1", port))?;
        let host: Arc<Mutex<Option<TcpStream>>> = Arc::default();
        let (from_guest, to_host) = (pipe.clone(), host.clone());
        std::thread::spawn(move || {
            let mut buffer = vec![0; 65536];
            while from_guest.wait_for_guest().is_ok() {
                while let Ok(n) = from_guest.read(&mut buffer) {
                    let host = to_host.lock().unwrap().as_ref().and_then(|h| h.try_clone().ok());
                    if let Some(mut host) = host {
                        let _ = host.write_all(&buffer[..n]);
                    }
                }
                // SAFETY: the handle is open as long as the pipe exists.
                let _ = unsafe { DisconnectNamedPipe(from_guest.0) };
            }
        });
        for stream in listener.incoming() {
            let mut stream = stream?;
            stream.set_nodelay(true)?;
            *host.lock().unwrap() = Some(stream.try_clone()?);
            // The driver hands over one page at a time.
            let mut buffer = [0; 4096];
            while let Ok(n @ 1..) = stream.read(&mut buffer) {
                let mut rest = &buffer[..n];
                while !rest.is_empty() {
                    match pipe.write(rest) {
                        Ok(written) => rest = &rest[written..],
                        // No helper has opened the port yet.
                        Err(_) => std::thread::sleep(Duration::from_millis(20)),
                    }
                }
            }
            *host.lock().unwrap() = None;
        }
        Ok(())
    }
}

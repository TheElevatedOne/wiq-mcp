//! Streams between the host and something in the guest.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::windows::io::AsRawHandle;
use std::process::Stdio;
use std::sync::Arc;

use windows::Win32::Foundation::HANDLE;

use crate::environment;
use crate::group::Group;
use crate::jobs::quiet;
use crate::session::{Answer, ByteSender, Call, fault, fault_with, value};

pub fn tcp(call: &Call, port: u16) -> Answer {
    // Some programs only listen on the IPv6 address.
    let stream =
        TcpStream::connect(("127.0.0.1", port)).or_else(|e| TcpStream::connect(("::1", port)).map_err(|_| e)).map_err(
            |e| fault_with(format!("nothing listens on port {port} of the guest: {e}"), "is the program running?"),
        )?;
    let _ = stream.set_nodelay(true);
    let (reading, closing) = (stream.try_clone().map_err(fault)?, stream.try_clone().map_err(fault)?);
    call.on_cancel(move || drop(closing.shutdown(Shutdown::Both)));
    let sender = call.sender();
    let from_guest = std::thread::spawn(move || copy(reading, &sender));
    feed(call, &stream);
    let _ = stream.shutdown(Shutdown::Write);
    // The program may still answer after the host has said everything.
    let _ = from_guest.join();
    value(())
}

pub fn pipe(call: &Call, program: &str, args: &[String], cwd: Option<&str>) -> Answer {
    let group = Arc::new(Group::new(true).map_err(fault)?);
    environment::refresh();
    let mut child = quiet(program, args, cwd)?
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| fault(format!("could not start {program}: {e}")))?;
    group.add(HANDLE(child.as_raw_handle()));
    let ending = group.clone();
    call.on_cancel(move || ending.end());
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(fault("the program has no input or output"));
    };
    let sender = call.sender();
    let from_guest = std::thread::spawn(move || copy(stdout, &sender));
    feed(call, stdin);
    // Many programs only answer when their input has ended.
    let _ = from_guest.join();
    value(child.wait().ok().and_then(|s| s.code()))
}

/// Everything that comes from the host goes to the program, until one of them ends.
fn feed(call: &Call, mut to: impl Write) {
    while let Some(bytes) = call.next_bytes() {
        if to.write_all(&bytes).and_then(|()| to.flush()).is_err() {
            return;
        }
    }
}

/// Everything that comes from the program goes to the host.
fn copy(mut from: impl Read, to: &ByteSender) {
    let mut buffer = vec![0; 64 * 1024];
    while let Ok(n @ 1..) = from.read(&mut buffer) {
        if to.send(&buffer[..n]).is_err() {
            break;
        }
    }
    to.end_input();
}

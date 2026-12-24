//! Streams between the host and something in the guest.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

use crate::session::{Answer, ByteSender, Call, fault, fault_with, value};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn tcp(call: &Call, port: u16) -> Answer {
    let stream = TcpStream::connect(("127.0.0.1", port)).map_err(|e| {
        fault_with(format!("nothing listens on port {port} of the guest: {e}"), "is the program running?")
    })?;
    let _ = stream.set_nodelay(true);
    let reading = stream.try_clone().map_err(fault)?;
    let sender = call.sender();
    let from_guest = std::thread::spawn(move || copy(reading, &sender));
    pump(call, &stream, || from_guest.is_finished());
    let _ = stream.shutdown(Shutdown::Write);
    // The other side may still answer after the host has said everything.
    while !from_guest.is_finished() && !call.is_cancelled() {
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = stream.shutdown(Shutdown::Both);
    value(())
}

pub fn pipe(call: &Call, program: &str, args: &[String], cwd: Option<&str>) -> Answer {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    let mut child = command.spawn().map_err(|e| fault(format!("could not start {program}: {e}")))?;
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(fault("the program has no input or output"));
    };
    let sender = call.sender();
    let from_guest = std::thread::spawn(move || copy(stdout, &sender));
    pump(call, stdin, || from_guest.is_finished());
    let _ = child.kill();
    value(child.wait().ok().and_then(|s| s.code()))
}

/// Everything that comes from the host goes to `to`, until one of the sides ends.
fn pump(call: &Call, mut to: impl Write, over: impl Fn() -> bool) {
    while !over() && !call.is_cancelled() {
        match call.incoming.recv_timeout(Duration::from_millis(250)) {
            Ok(bytes) => {
                if to.write_all(&bytes).and_then(|()| to.flush()).is_err() {
                    return;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn copy(mut from: impl Read, to: &ByteSender) {
    let mut buffer = vec![0; 64 * 1024];
    while let Ok(n) = from.read(&mut buffer) {
        if n == 0 || to.send(&buffer[..n]).is_err() {
            return;
        }
    }
}

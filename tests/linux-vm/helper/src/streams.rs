//! Files, TCP connections and programs as streams of `Data` frames.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{Ipv4Addr, Shutdown, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::RecvTimeoutError;
use std::thread::JoinHandle;
use std::time::{Duration, UNIX_EPOCH};

use qemu_mcp_proto::{FileDone, FileEntry};
use sha2::{Digest, Sha256};

use crate::session::{Answer, ByteSender, Call, fault, hex, value};

pub fn read(call: &Call, path: &str, offset: u64, max: Option<u64>) -> Answer {
    let mut file = File::open(path).map_err(|e| fault(format!("cannot read {path}: {e}")))?;
    file.seek(SeekFrom::Start(offset)).map_err(fault)?;
    let mut file = file.take(max.unwrap_or(u64::MAX));
    let mut buffer = vec![0; 256 * 1024];
    let mut hash = Sha256::new();
    let mut size = 0;
    loop {
        match file.read(&mut buffer).map_err(fault)? {
            0 => return value(FileDone { size, sha256: hex(&hash.finalize()) }),
            n => {
                hash.update(&buffer[..n]);
                call.send(&buffer[..n])?;
                size += n as u64;
            }
        }
    }
}

/// The file only gets its name when it is complete.
pub fn write(call: &Call, path: &str) -> Answer {
    let target = PathBuf::from(path);
    if let Some(folder) = target.parent() {
        std::fs::create_dir_all(folder).map_err(fault)?;
    }
    let part = PathBuf::from(format!("{path}.part"));
    let result = receive(call, &part).and_then(|done| std::fs::rename(&part, &target).map(|()| done));
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    value(result.map_err(|e| fault(format!("cannot write {path}: {e}")))?)
}

fn receive(call: &Call, path: &PathBuf) -> std::io::Result<FileDone> {
    let mut file = File::create(path)?;
    let mut hash = Sha256::new();
    let mut size = 0;
    while let Ok(bytes) = call.incoming.recv() {
        hash.update(&bytes);
        size += bytes.len() as u64;
        file.write_all(&bytes)?;
    }
    if call.is_cancelled() {
        return Err(std::io::Error::other("cancelled"));
    }
    Ok(FileDone { size, sha256: hex(&hash.finalize()) })
}

/// Only what the tests need: `*` at one end of the pattern or at both.
pub fn list(path: &str, pattern: Option<&str>, recursive: bool, max: usize) -> Answer {
    let is_meant = |name: &str| match pattern {
        None => true,
        Some(p) => match (p.strip_prefix('*'), p.strip_suffix('*')) {
            (Some(_), Some(_)) => name.contains(p.trim_matches('*')),
            (Some(end), None) => name.ends_with(end),
            (None, Some(start)) => name.starts_with(start),
            (None, None) => name == p,
        },
    };
    let mut found = Vec::new();
    let mut folders = vec![PathBuf::from(path)];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).map_err(|e| fault(format!("cannot list {path}: {e}")))?.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if recursive && meta.is_dir() {
                folders.push(entry.path());
            }
            if is_meant(&entry.file_name().to_string_lossy()) && found.len() < max {
                let modified = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok());
                found.push(FileEntry {
                    path: entry.path().to_string_lossy().into_owned(),
                    dir: meta.is_dir(),
                    size: meta.len(),
                    modified_ms: modified.map_or(0, |d| d.as_millis() as i64),
                });
            }
        }
    }
    value(found)
}

pub fn tcp(call: &Call, port: u16) -> Answer {
    let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .map_err(|e| fault(format!("nothing listens on port {port} of the guest: {e}")))?;
    let _ = stream.set_nodelay(true);
    let reading = stream.try_clone().map_err(fault)?;
    let sender = call.sender();
    let from_guest = std::thread::spawn(move || copy(reading, &sender));
    pump(call, &stream, || from_guest.is_finished());
    let _ = stream.shutdown(Shutdown::Write);
    wait_for_the_rest(call, &from_guest);
    let _ = stream.shutdown(Shutdown::Both);
    value(())
}

pub fn pipe(call: &Call, program: &str, args: &[String], cwd: Option<&str>) -> Answer {
    let mut command = Command::new(program);
    command.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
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
    wait_for_the_rest(call, &from_guest);
    let _ = child.kill();
    value(child.wait().ok().and_then(|s| s.code()))
}

/// What is behind a tunnel may still answer after its input has ended.
fn wait_for_the_rest(call: &Call, from_guest: &JoinHandle<()>) {
    while !from_guest.is_finished() && !call.is_cancelled() {
        std::thread::sleep(Duration::from_millis(5));
    }
}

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

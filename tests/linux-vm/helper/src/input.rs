//! Writes down what the kernel reports from `/dev/input/event*`, one event per line:
//! `milliseconds<TAB>device<TAB>type<TAB>code<TAB>value`.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::time::Instant;

/// `EVIOCGNAME(256)`
const GET_NAME: libc::Ioctl = 0x8100_4506_u32 as libc::Ioctl;
const EVENT: usize = size_of::<libc::input_event>();

pub fn record(path: &str) -> io::Result<()> {
    let mut devices = Vec::new();
    for entry in std::fs::read_dir("/dev/input")?.flatten() {
        if entry.file_name().to_string_lossy().starts_with("event") {
            let file = File::open(entry.path())?;
            devices.push((name_of(&file), file));
        }
    }
    let mut out = File::create(path)?;
    for (name, _) in &devices {
        writeln!(out, "0\t{name}\tready\t0\t0")?;
    }
    let begin = Instant::now();
    let mut polls: Vec<libc::pollfd> =
        devices.iter().map(|(_, f)| libc::pollfd { fd: f.as_raw_fd(), events: libc::POLLIN, revents: 0 }).collect();
    let mut buffer = [0u8; EVENT * 64];
    loop {
        // SAFETY: the pointer and the length belong to `polls`.
        if unsafe { libc::poll(polls.as_mut_ptr(), polls.len() as libc::nfds_t, -1) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut lines = String::new();
        for (poll, (name, file)) in polls.iter().zip(&mut devices) {
            if poll.revents == 0 {
                continue;
            }
            let n = file.read(&mut buffer)?;
            for event in buffer[..n].as_chunks::<EVENT>().0 {
                let at = EVENT - 8;
                let kind = u16::from_ne_bytes([event[at], event[at + 1]]);
                let code = u16::from_ne_bytes([event[at + 2], event[at + 3]]);
                let value = i32::from_ne_bytes([event[at + 4], event[at + 5], event[at + 6], event[at + 7]]);
                lines += &format!("{}\t{name}\t{kind}\t{code}\t{value}\n", begin.elapsed().as_millis());
            }
        }
        out.write_all(lines.as_bytes())?;
    }
}

fn name_of(file: &File) -> String {
    let mut name = [0u8; 256];
    // SAFETY: the kernel writes at most the 256 bytes that the request names.
    let n = unsafe { libc::ioctl(file.as_raw_fd(), GET_NAME, name.as_mut_ptr()) };
    String::from_utf8_lossy(&name[..n.max(0) as usize]).trim_end_matches('\0').to_owned()
}

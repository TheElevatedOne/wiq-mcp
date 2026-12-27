//! Stands in for `qemu-mcp-guest.exe` in the Linux test VM: the same protocol over the same
//! kind of port, without windows and controls. It also paints test pictures and records what
//! arrives from the virtual keyboard and pointer.

mod input;
mod jobs;
mod paint;
mod port;
mod session;
mod streams;

use std::process::ExitCode;
use std::time::Duration;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match words.as_slice() {
        [] => serve(),
        ["events", file] => input::record(file),
        ["paint", kind] => paint::paint(kind),
        _ => Err(std::io::Error::other("usage: qemu-mcp-test-helper [events FILE | paint bars|black|noise]")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn serve() -> std::io::Result<()> {
    loop {
        match port::Port::open() {
            Ok(port) => session::run(port),
            Err(e) => eprintln!("{e}"),
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

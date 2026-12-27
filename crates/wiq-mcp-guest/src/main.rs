//! The helper inside a Windows guest. It runs in the session of the signed-in user, talks
//! to the host over a virtio-serial port, and needs no network.
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod environment;
#[cfg(windows)]
mod files;
#[cfg(windows)]
mod group;
#[cfg(windows)]
mod input;
#[cfg(windows)]
mod jobs;
#[cfg(windows)]
mod launch;
#[cfg(windows)]
mod ocr;
#[cfg(windows)]
mod port;
#[cfg(windows)]
mod session;
#[cfg(windows)]
mod starter;
#[cfg(windows)]
mod state;
#[cfg(windows)]
mod system;
#[cfg(windows)]
mod tunnel;
#[cfg(windows)]
mod ui;
#[cfg(windows)]
mod update;
#[cfg(windows)]
mod window;

#[cfg(windows)]
fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [option, folder] if option == starter::OPTION => std::process::exit(starter::main(folder.as_ref())),
        [option, old] if option == update::OPTION && update::take_over(&old.to_string_lossy()) => return,
        _ => {}
    }
    system::prepare_process();
    // After an update the old helper needs a moment to end.
    if !system::is_only_instance() {
        return;
    }
    std::thread::spawn(|| {
        jobs::tidy();
        update::tidy();
    });
    loop {
        if let Ok(port) = port::Port::open() {
            // Nobody would start a helper again that a strange message has crashed.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| session::run(port)));
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("This is the helper for Windows guests. Build it with `make guest`.");
    std::process::exit(1);
}

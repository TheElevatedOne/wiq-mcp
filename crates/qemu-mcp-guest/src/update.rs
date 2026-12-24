use std::path::Path;
use std::process::Command;
use std::time::Duration;

use qemu_mcp_proto::GUEST_DIR;

use crate::files::receive;
use crate::session::{Answer, Call, fault, value};

/// Windows lets a running program be renamed, but not overwritten.
pub fn update(call: &Call, sha256: &str) -> Answer {
    let program = std::env::current_exe().map_err(fault)?;
    let folder = program.parent().unwrap_or(Path::new(GUEST_DIR));
    let new = folder.join("qemu-mcp-guest.new.exe");
    let old = folder.join("qemu-mcp-guest.old.exe");
    let done = receive(call, &new).map_err(fault)?;
    if done.sha256 != sha256 {
        let _ = std::fs::remove_file(&new);
        return Err(fault("the new helper was damaged on its way"));
    }
    let _ = std::fs::remove_file(&old);
    std::fs::rename(&program, &old).map_err(fault)?;
    if let Err(e) = std::fs::rename(&new, &program) {
        let _ = std::fs::rename(&old, &program);
        return Err(fault(e));
    }
    std::thread::spawn(move || {
        // The answer has to leave first. The new helper waits until this one has ended.
        std::thread::sleep(Duration::from_millis(500));
        if Command::new(&program).spawn().is_ok() {
            std::process::exit(0);
        }
        let _ = std::fs::rename(&program, &new);
        let _ = std::fs::rename(&old, &program);
    });
    value(())
}

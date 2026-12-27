use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use qemu_mcp_proto::{GUEST_DIR, TASK_NAME};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, TerminateProcess,
};

use crate::files::{receive, rename};
use crate::jobs::quiet;
use crate::session::{Answer, Call, fault, value};
use crate::system::{Handle, another_instance};

/// The new helper with this option and the number of the old one's process takes over from it.
pub const OPTION: &str = "--take-over";

/// Names of replaced programs begin like this.
const OLD: &str = "qemu-mcp-guest.old";

fn folder(program: &Path) -> &Path {
    program.parent().unwrap_or(Path::new(GUEST_DIR))
}

/// Windows lets a running program be renamed, but not overwritten or deleted.
pub fn update(call: &Call, sha256: &str) -> Answer {
    let program = std::env::current_exe().map_err(fault)?;
    let folder = folder(&program);
    let new = folder.join("qemu-mcp-guest.new.exe");
    let done = receive(call, &new).and_then(|done| {
        if done.sha256 != sha256 {
            return Err(std::io::Error::other("the new helper was damaged on its way"));
        }
        // A VM that is switched off now must not come back with half a helper.
        File::options().write(true).open(&new)?.sync_all()
    });
    if let Err(e) = done {
        let _ = std::fs::remove_file(&new);
        return Err(fault(e));
    }
    // An old one may still run, for a program that it has started.
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis());
    let old = folder.join(format!("{OLD}-{stamp:x}.exe"));
    rename(&program, &old).map_err(fault)?;
    if let Err(e) = rename(&new, &program) {
        let _ = rename(&old, &program);
        return Err(fault(e));
    }
    std::thread::spawn(move || {
        // The answer has to leave first.
        std::thread::sleep(Duration::from_millis(500));
        if stays_alive(&program) {
            // At a normal exit the libraries clean up, and may wait for threads that are gone.
            // SAFETY: this is the own process, and nothing of it is needed any more.
            let _ = unsafe { TerminateProcess(GetCurrentProcess(), 0) };
        }
        // Better an old helper than none.
        let _ = rename(&program, &new);
        let _ = rename(&old, &program);
    });
    value(())
}

/// The new helper waits until this one has ended. One that cannot run ends at once.
fn stays_alive(program: &PathBuf) -> bool {
    let me = std::process::id().to_string();
    let Ok(mut child) = Command::new(program).args([OPTION, &me]).spawn() else { return false };
    std::thread::sleep(Duration::from_millis(700));
    matches!(child.try_wait(), Ok(None))
}

/// Lets the Task Scheduler start the helper, because it only starts one again after a crash
/// that it has started itself. Returns whether that one runs, so that this one can go.
pub fn take_over(old: &str) -> bool {
    let rights = PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION;
    // SAFETY: any number may be passed.
    if let Ok(old) = unsafe { OpenProcess(rights, false, old.parse().unwrap_or(0)) }.map(Handle) {
        old.wait(Some(Duration::from_secs(10)));
    }
    // It does not start a task of which it thinks that it still runs, and says nothing.
    std::thread::sleep(Duration::from_millis(300));
    let words = ["/run", "/tn", TASK_NAME].map(String::from);
    for _ in 0..3 {
        let Ok(mut run) = quiet("schtasks.exe", &words, None) else { return false };
        run.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        if !run.status().is_ok_and(|status| status.success()) {
            return false;
        }
        for _ in 0..10 {
            std::thread::sleep(Duration::from_millis(200));
            if another_instance() {
                return true;
            }
        }
    }
    false
}

/// Removes the programs that updates have replaced.
pub fn tidy() {
    let Ok(program) = std::env::current_exe() else { return };
    let Ok(entries) = std::fs::read_dir(folder(&program)) else { return };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with(OLD) {
            // The helper before this one needs a moment to end.
            for _ in 0..20 {
                if std::fs::remove_file(entry.path()).is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
        }
    }
}

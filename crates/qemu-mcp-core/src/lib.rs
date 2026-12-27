//! Everything behind the `qemu-mcp` program: a daemon that owns virtual machines, and the
//! tools it offers to Claude and to the terminal.

pub mod backend;
pub mod capture;
pub mod config;
pub mod daemon;
pub mod doctor;
pub mod guest;
pub mod input;
pub mod ipc;
pub mod reply;
pub mod runlog;
pub mod screen;
pub mod setup;
pub mod state_diff;
#[cfg(test)]
mod testing;
pub mod tools;
pub mod usb;
pub mod vm;

use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

/// Makes a folder that only the user can look into.
pub fn private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(path)
}

/// Known hosts, inventories, the setup image.
pub fn data_dir() -> PathBuf {
    #[cfg(test)]
    return testing::folder().join("data");
    #[cfg(not(test))]
    dirs::data_dir().unwrap_or_default().join("qemu-mcp")
}

/// Logs of what was done.
pub fn state_dir() -> PathBuf {
    #[cfg(test)]
    return testing::folder().join("state");
    #[cfg(not(test))]
    dirs::state_dir().unwrap_or_default().join("qemu-mcp")
}

/// Socket and state of the daemon.
pub fn runtime_dir() -> PathBuf {
    #[cfg(test)]
    return testing::folder().join("run");
    #[cfg(not(test))]
    {
        // Without the variable, as under cron or sudo, there must not be a second daemon.
        let usual = || {
            // SAFETY: getuid has no preconditions.
            let dir = PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() }));
            dir.is_dir().then_some(dir)
        };
        dirs::runtime_dir().or_else(usual).unwrap_or_else(state_dir).join("qemu-mcp")
    }
}

//! The variables of the user. They change while the helper runs: installers add to PATH.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::Mutex;

use qemu_mcp_proto::{Fault, GUEST_DIR};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Security::{TOKEN_DUPLICATE, TOKEN_QUERY};
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use crate::session::fault;
use crate::system::Handle;

/// Takes over the present variables. Programs that are started afterwards inherit them.
pub fn refresh() {
    static ALONE: Mutex<()> = Mutex::new(());
    let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
    for (name, value) in of_the_user() {
        if std::env::var_os(&name).as_ref() != Some(&value) {
            // SAFETY: Windows guards its environment with a lock.
            unsafe { std::env::set_var(name, value) };
        }
    }
}

/// Refuses names that Windows would misunderstand, and Rust not even take.
pub fn check(variables: &BTreeMap<String, String>) -> Result<(), Fault> {
    let is_wrong =
        |(name, value): &(&String, &String)| name.is_empty() || name.contains(['=', '\0']) || value.contains('\0');
    match variables.iter().find(is_wrong) {
        Some((name, value)) => Err(fault(format!("Windows takes no variable {name:?} with the value {value:?}"))),
        None => Ok(()),
    }
}

/// Where programs run if nobody says otherwise. The Task Scheduler starts the helper in
/// System32, which is no place for the files of a command.
pub fn home() -> PathBuf {
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from).filter(|home| home.is_dir());
    home.unwrap_or_else(|| GUEST_DIR.into())
}

/// What a program would get that starts right after the user has signed in.
fn of_the_user() -> Vec<(OsString, OsString)> {
    let mut all = Vec::new();
    // SAFETY: the block consists of strings that end with 0, and ends with an empty one.
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY | TOKEN_DUPLICATE, &mut token).is_err() {
            return all;
        }
        let token = Handle(token);
        let mut block = std::ptr::null_mut();
        if CreateEnvironmentBlock(&mut block, Some(token.0), false).is_err() {
            return all;
        }
        let mut at = block.cast::<u16>().cast_const();
        while *at != 0 {
            let length = (0..).take_while(|i| *at.add(*i) != 0).count();
            let line = std::slice::from_raw_parts(at, length);
            if let Some(equals) = line.iter().position(|c| *c == u16::from(b'='))
                && equals > 0
            {
                all.push((OsString::from_wide(&line[..equals]), OsString::from_wide(&line[equals + 1..])));
            }
            at = at.add(length + 1);
        }
        let _ = DestroyEnvironmentBlock(block);
    }
    all
}

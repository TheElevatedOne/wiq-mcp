//! Messages between the host and the helper inside the guest.
//!
//! Both ends talk over one virtio-serial port. The port outlives every connection, so a
//! reader can find the rest of an old message in it: each frame starts with a magic word
//! and [`Decoder`] skips everything that does not look like a frame.

mod frame;
mod ops;
mod script;

pub use frame::{Decoder, Frame, MAX_HEADER, MAX_PAYLOAD, encode};
pub use ops::*;
pub use script::{script_command, windows_script};

/// Name of the virtio-serial port. Windows shows it as `\\.\Global\<name>`.
pub const PORT_NAME: &str = "org.qemu-mcp.helper.0";

/// Raised when host and helper can no longer understand each other.
pub const PROTOCOL: u32 = 1;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Name of the scheduled task that starts the helper at sign-in.
pub const TASK_NAME: &str = "qemu-mcp helper";

/// Folder of the helper in the guest.
pub const GUEST_DIR: &str = r"C:\ProgramData\qemu-mcp";

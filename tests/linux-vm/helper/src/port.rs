//! The virtio-serial port. Linux returns 0 bytes while nobody on the host has it open, and
//! blocks a write until somebody has.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::PathBuf;

use qemu_mcp_proto::PORT_NAME;

pub struct Port(File);

impl Port {
    pub fn open() -> io::Result<Self> {
        let path = find().ok_or_else(|| io::Error::other(format!("no port called {PORT_NAME}")))?;
        Ok(Self(File::options().read(true).write(true).open(path)?))
    }

    pub fn read(&self, buffer: &mut [u8]) -> io::Result<usize> {
        (&self.0).read(buffer)
    }

    pub fn write_all(&self, bytes: &[u8]) -> io::Result<()> {
        (&self.0).write_all(bytes)
    }
}

fn find() -> Option<PathBuf> {
    std::fs::read_dir("/sys/class/virtio-ports").ok()?.flatten().find_map(|entry| {
        let name = std::fs::read_to_string(entry.path().join("name")).ok()?;
        (name.trim() == PORT_NAME).then(|| PathBuf::from("/dev").join(entry.file_name()))
    })
}

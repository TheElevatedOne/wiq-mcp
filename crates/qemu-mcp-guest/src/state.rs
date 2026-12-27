//! A record of files and registry, for comparing two moments.

use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use flate2::{Compression, write::GzEncoder};
use qemu_mcp_proto::StateLine;
use windows::Win32::Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_64KEY, REG_DWORD, REG_EXPAND_SZ, REG_MULTI_SZ,
    REG_SZ, RegCloseKey, RegEnumKeyExW, RegEnumValueW, RegOpenKeyExW,
};
use windows::core::{HSTRING, PWSTR};

use crate::files::modified_ms;
use crate::session::{Answer, ByteSender, Call, fault, value};

/// Values longer than this are shortened, with a checksum of all of it.
const LONG: usize = 300;

struct ToHost(ByteSender);

impl Write for ToHost {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.send(bytes).map_err(|f| io::Error::other(f.message))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Recorder<'a> {
    call: &'a Call,
    out: GzEncoder<BufWriter<ToHost>>,
    count: u64,
    /// For the values of the registry, of which there are a million.
    name: Vec<u16>,
    data: Vec<u8>,
}

impl Recorder<'_> {
    fn line(&mut self, line: &StateLine) -> io::Result<()> {
        if self.call.is_cancelled() {
            return Err(io::Error::other("cancelled"));
        }
        self.count += 1;
        serde_json::to_writer(&mut self.out, line)?;
        self.out.write_all(b"\n")
    }
}

pub fn record(call: &Call, folders: &[String], registry: &[String]) -> Answer {
    let out = BufWriter::with_capacity(256 * 1024, ToHost(call.sender()));
    let mut recorder = Recorder {
        call,
        out: GzEncoder::new(out, Compression::fast()),
        count: 0,
        name: vec![0; 16384],
        data: vec![0; 64 * 1024],
    };
    for folder in folders {
        files(&mut recorder, Path::new(folder)).map_err(fault)?;
    }
    for path in registry {
        let (root, key) = path.split_once('\\').unwrap_or((path, ""));
        let hive = match root {
            "HKLM" => HKEY_LOCAL_MACHINE,
            "HKCU" => HKEY_CURRENT_USER,
            _ => return Err(fault(format!("unknown registry root {root}"))),
        };
        keys(&mut recorder, hive, key, path, 0).map_err(fault)?;
    }
    let count = recorder.count;
    recorder.out.finish().and_then(|mut out| out.flush()).map_err(fault)?;
    value(count)
}

fn files(recorder: &mut Recorder, root: &Path) -> io::Result<()> {
    let mut folders: Vec<PathBuf> = vec![root.to_owned()];
    while let Some(folder) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else { continue };
        for entry in entries.flatten() {
            // Junctions such as "Documents and Settings" would lead in circles.
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                folders.push(entry.path());
            } else if let Ok(meta) = entry.metadata() {
                let path = entry.path().to_string_lossy().into_owned();
                recorder.line(&StateLine::File(path, meta.len(), modified_ms(&meta)))?;
            }
        }
    }
    Ok(())
}

struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: the key is ours and still open.
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

fn keys(recorder: &mut Recorder, parent: HKEY, name: &str, path: &str, depth: u32) -> io::Result<()> {
    let mut opened = HKEY::default();
    // SAFETY: the pointer belongs to a local variable.
    let result = unsafe { RegOpenKeyExW(parent, &HSTRING::from(name), None, KEY_READ | KEY_WOW64_64KEY, &mut opened) };
    if result != ERROR_SUCCESS {
        return Ok(());
    }
    let key = Key(opened);
    let empty = values(recorder, &key, path)?;
    if empty {
        recorder.line(&StateLine::Key(path.to_owned()))?;
    }
    if depth > 60 {
        return Ok(());
    }
    let mut names = Vec::new();
    let mut buffer = [0u16; 256];
    for index in 0.. {
        let mut length = buffer.len() as u32;
        // SAFETY: the buffer has the length that is passed.
        let result = unsafe {
            RegEnumKeyExW(key.0, index, Some(PWSTR(buffer.as_mut_ptr())), &mut length, None, None, None, None)
        };
        if result != ERROR_SUCCESS {
            break;
        }
        names.push(String::from_utf16_lossy(&buffer[..length as usize]));
    }
    for name in names {
        keys(recorder, key.0, &name, &format!("{path}\\{name}"), depth + 1)?;
    }
    Ok(())
}

/// Returns whether the key has no values.
fn values(recorder: &mut Recorder, key: &Key, path: &str) -> io::Result<bool> {
    let mut index = 0;
    loop {
        let mut name_length = recorder.name.len() as u32;
        let mut size = recorder.data.len() as u32;
        let mut kind = 0;
        // SAFETY: both buffers have the lengths that are passed.
        let result = unsafe {
            RegEnumValueW(
                key.0,
                index,
                Some(PWSTR(recorder.name.as_mut_ptr())),
                &mut name_length,
                None,
                Some(&mut kind),
                Some(recorder.data.as_mut_ptr()),
                Some(&mut size),
            )
        };
        if result == ERROR_MORE_DATA {
            let room = (size as usize).max(recorder.data.len() * 2);
            recorder.data.resize(room, 0);
            continue;
        }
        if result != ERROR_SUCCESS {
            return Ok(index == 0);
        }
        let name = String::from_utf16_lossy(&recorder.name[..name_length as usize]);
        let value = show(kind, &recorder.data[..size as usize]);
        recorder.line(&StateLine::Value(path.to_owned(), name, value))?;
        index += 1;
    }
}

fn show(kind: u32, data: &[u8]) -> String {
    let text = if [REG_SZ.0, REG_EXPAND_SZ.0, REG_MULTI_SZ.0].contains(&kind) {
        let units: Vec<u16> = data.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
        String::from_utf16_lossy(&units).trim_end_matches('\0').replace('\0', " | ")
    } else if kind == REG_DWORD.0 && data.len() == 4 {
        u32::from_le_bytes([data[0], data[1], data[2], data[3]]).to_string()
    } else {
        format!("hex:{}", crate::system::hex(&data[..data.len().min(LONG / 2)]))
    };
    if text.chars().count() <= LONG && (data.len() <= LONG / 2 || !text.starts_with("hex:")) {
        return text;
    }
    let start: String = text.chars().take(80).collect();
    format!("{start}… ({} bytes, {:08x})", data.len(), checksum(data))
}

/// FNV-1a: enough to see that something has changed.
fn checksum(data: &[u8]) -> u32 {
    data.iter().fold(0x811c_9dc5, |hash, byte| (hash ^ u32::from(*byte)).wrapping_mul(0x0100_0193))
}

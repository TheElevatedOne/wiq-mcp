use std::fs::{File, Metadata};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use qemu_mcp_proto::{FileDone, FileEntry};
use sha2::{Digest, Sha256};
use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION};
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;

use crate::session::{Answer, Call, fault, fault_with, value};
use crate::system::hex;

pub fn read(call: &Call, path: &str, offset: u64, max: Option<u64>) -> Answer {
    let mut file = File::open(path).map_err(|e| fault(format!("cannot read {path}: {e}")))?;
    file.seek(SeekFrom::Start(offset)).map_err(fault)?;
    let mut left = max.unwrap_or(u64::MAX);
    let mut buffer = vec![0; 256 * 1024];
    let mut hash = Sha256::new();
    let mut size = 0;
    while left > 0 {
        let room = buffer.len().min(left.try_into().unwrap_or(usize::MAX));
        let n = file.read(&mut buffer[..room]).map_err(fault)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
        call.send(&buffer[..n])?;
        size += n as u64;
        left -= n as u64;
    }
    value(FileDone { size, sha256: hex(&hash.finalize()) })
}

/// The file only gets its name when it is complete.
pub fn write(call: &Call, path: &str) -> Answer {
    let target = PathBuf::from(path);
    if let Some(folder) = target.parent() {
        std::fs::create_dir_all(folder).map_err(|e| fault(format!("cannot create {}: {e}", folder.display())))?;
    }
    let mut name = target.clone().into_os_string();
    name.push(".part");
    let part = PathBuf::from(name);
    let result = receive(call, &part);
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    let done = result.map_err(|e| fault(format!("cannot write {path}: {e}")))?;
    rename(&part, &target).map_err(|e| {
        let _ = std::fs::remove_file(&part);
        let message = format!("cannot replace {path}: {e}");
        if is_in_use(&e) { fault_with(message, "a program may have it open") } else { fault(message) }
    })?;
    value(done)
}

/// A virus scanner may hold a new file for a moment.
pub fn rename(from: &Path, to: &Path) -> std::io::Result<()> {
    for _ in 0..20 {
        match std::fs::rename(from, to) {
            Err(e) if is_in_use(&e) => std::thread::sleep(Duration::from_millis(50)),
            result => return result,
        }
    }
    std::fs::rename(from, to)
}

fn is_in_use(e: &std::io::Error) -> bool {
    [ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION].iter().any(|code| e.raw_os_error() == Some(code.0 as i32))
}

pub fn receive(call: &Call, path: &Path) -> std::io::Result<FileDone> {
    let mut file = File::create(path)?;
    let mut hash = Sha256::new();
    let mut size = 0;
    while let Some(bytes) = call.next_bytes() {
        hash.update(&bytes);
        size += bytes.len() as u64;
        file.write_all(&bytes)?;
    }
    if call.is_cancelled() {
        return Err(std::io::Error::other("cancelled"));
    }
    Ok(FileDone { size, sha256: hex(&hash.finalize()) })
}

pub fn modified_ms(meta: &Metadata) -> i64 {
    let time = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok());
    time.map_or(0, |d| d.as_millis() as i64)
}

pub fn list(call: &Call, path: &str, pattern: Option<&str>, recursive: bool, max: usize) -> Answer {
    // "C:" alone means the current folder of that drive.
    let root = if path.ends_with(':') { format!("{path}\\") } else { path.to_owned() };
    // In Windows *.* also means names without a dot.
    let pattern = pattern.filter(|p| *p != "*.*").map(str::to_lowercase);
    let mut found = Vec::new();
    let mut folders = vec![PathBuf::from(&root)];
    let mut first = true;
    while let Some(folder) = folders.pop() {
        if call.is_cancelled() {
            break;
        }
        let entries = match std::fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(e) if first => return Err(fault(format!("cannot list {path}: {e}"))),
            Err(_) => continue,
        };
        first = false;
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let Ok(meta) = entry.metadata() else { continue };
            // Not into links to other folders, which could lead in circles.
            if recursive && meta.is_dir() {
                folders.push(entry.path());
            }
            let name = entry.file_name().to_string_lossy().to_lowercase();
            if pattern.as_ref().is_some_and(|p| !matches(p, &name)) {
                continue;
            }
            found.push(FileEntry {
                path: entry.path().to_string_lossy().into_owned(),
                dir: meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY.0 != 0,
                size: meta.len(),
                modified_ms: modified_ms(&meta),
            });
            if found.len() >= max {
                return value(found);
            }
        }
    }
    value(found)
}

/// `*` and `?`, both sides in lower case.
fn matches(pattern: &str, name: &str) -> bool {
    let (pattern, name): (Vec<char>, Vec<char>) = (pattern.chars().collect(), name.chars().collect());
    let (mut p, mut n) = (0, 0);
    let mut star = None;
    while n < name.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == name[n]) && pattern[p] != '*' {
            p += 1;
            n += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some((p, n));
            p += 1;
        } else if let Some((at, from)) = star {
            p = at + 1;
            n = from + 1;
            star = Some((at, from + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}

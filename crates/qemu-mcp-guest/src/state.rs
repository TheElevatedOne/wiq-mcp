//! A record of files and registry, for comparing two moments.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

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
/// So many bytes of text make one gzip member. The members follow each other in any order.
const BLOCK: usize = 1 << 20;
/// Keys down to this depth hand their subkeys to the other threads.
const SHARED_DEPTH: usize = 6;

/// What still has to be read.
enum Task {
    Folder(PathBuf),
    Key {
        /// Opening a key by its whole path takes much longer.
        parent: Arc<Key>,
        name: String,
        path: String,
        depth: usize,
    },
}

#[derive(Default)]
struct Waiting {
    tasks: Vec<Task>,
    /// Threads that have a task and may add others.
    busy: usize,
    stopped: bool,
}

#[derive(Default)]
struct Queue {
    waiting: Mutex<Waiting>,
    changed: Condvar,
}

impl Queue {
    fn lock(&self) -> MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn add(&self, tasks: impl IntoIterator<Item = Task>) {
        self.lock().tasks.extend(tasks);
        self.changed.notify_all();
    }

    /// Nothing when all is read.
    fn next(&self) -> Option<(Task, Turn<'_>)> {
        let mut waiting = self.lock();
        loop {
            if waiting.stopped {
                return None;
            }
            if let Some(task) = waiting.tasks.pop() {
                waiting.busy += 1;
                return Some((task, Turn { queue: self, read: false }));
            }
            if waiting.busy == 0 {
                return None;
            }
            waiting = self.changed.wait(waiting).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// A thread is busy with a task. If it does not get to the end, the others stop as well.
struct Turn<'a> {
    queue: &'a Queue,
    read: bool,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut waiting = self.queue.lock();
        waiting.busy -= 1;
        waiting.stopped |= !self.read;
        self.queue.changed.notify_all();
    }
}

struct Recorder<'a> {
    queue: &'a Queue,
    host: &'a Mutex<ByteSender>,
    text: Vec<u8>,
    count: u64,
    /// For the values of the registry, of which there are a million.
    name: Vec<u16>,
    data: Vec<u8>,
}

impl Recorder<'_> {
    fn line(&mut self, line: &StateLine) -> io::Result<()> {
        self.count += 1;
        serde_json::to_writer(&mut self.text, line)?;
        self.text.push(b'\n');
        if self.text.len() < BLOCK { Ok(()) } else { self.send() }
    }

    fn send(&mut self) -> io::Result<()> {
        let mut packed = GzEncoder::new(Vec::with_capacity(BLOCK / 8), Compression::fast());
        packed.write_all(&self.text)?;
        self.text.clear();
        // Held until all of the member is out: another one may not come in between.
        let host = self.host.lock().unwrap_or_else(PoisonError::into_inner);
        host.send(&packed.finish()?).map_err(|f| io::Error::other(f.message))
    }

    fn work(mut self, cancelled: &ByteSender) -> io::Result<u64> {
        while let Some((task, mut turn)) = self.queue.next() {
            if cancelled.is_cancelled() {
                return Err(io::Error::other("cancelled"));
            }
            match task {
                Task::Folder(folder) => files(&mut self, &folder)?,
                Task::Key { parent, name, path, depth } => keys(&mut self, &parent, &name, &path, depth)?,
            }
            turn.read = true;
        }
        if !self.text.is_empty() {
            self.send()?;
        }
        Ok(self.count)
    }
}

pub fn record(call: &Call, folders: &[String], registry: &[String]) -> Answer {
    let queue = Queue::default();
    queue.add(folders.iter().map(|folder| Task::Folder(folder.into())));
    for path in registry {
        let (root, name) = path.split_once('\\').unwrap_or((path, ""));
        let root = match root {
            "HKLM" => HKEY_LOCAL_MACHINE,
            "HKCU" => HKEY_CURRENT_USER,
            _ => return Err(fault(format!("unknown registry root {root}"))),
        };
        queue.add([Task::Key { parent: Arc::new(Key(root)), name: name.into(), path: path.clone(), depth: 0 }]);
    }
    let sender = call.sender();
    let host = Mutex::new(sender.clone());
    // Half of the processors: the guest has other work to do meanwhile.
    let threads = std::thread::available_parallelism().map_or(2, |n| (n.get() / 2).clamp(2, 8));
    let counts: Vec<io::Result<u64>> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                let recorder = Recorder {
                    queue: &queue,
                    host: &host,
                    text: Vec::with_capacity(BLOCK + 4096),
                    count: 0,
                    name: vec![0; 16384],
                    data: vec![0; 64 * 1024],
                };
                let sender = &sender;
                scope.spawn(move || recorder.work(sender))
            })
            .collect();
        workers.into_iter().map(|w| w.join().unwrap_or_else(|_| Err(io::Error::other("a thread broke down")))).collect()
    });
    value(counts.into_iter().sum::<io::Result<u64>>().map_err(fault)?)
}

fn files(recorder: &mut Recorder, folder: &Path) -> io::Result<()> {
    let Ok(entries) = std::fs::read_dir(folder) else { return Ok(()) };
    let mut folders = Vec::new();
    for entry in entries.flatten() {
        // Junctions such as "Documents and Settings" would lead in circles.
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            folders.push(Task::Folder(entry.path()));
        } else if let Ok(meta) = entry.metadata() {
            let path = entry.path().to_string_lossy().into_owned();
            recorder.line(&StateLine::File(path, meta.len(), modified_ms(&meta)))?;
        }
    }
    recorder.queue.add(folders);
    Ok(())
}

struct Key(HKEY);

// SAFETY: a handle of the registry belongs to the process, not to a thread.
unsafe impl Send for Key {}
// SAFETY: as above, and Windows lets several threads read through one handle.
unsafe impl Sync for Key {}

impl Drop for Key {
    fn drop(&mut self) {
        // The roots are no handles of ours.
        if self.0 != HKEY_LOCAL_MACHINE && self.0 != HKEY_CURRENT_USER {
            // SAFETY: the key is ours and still open.
            let _ = unsafe { RegCloseKey(self.0) };
        }
    }
}

fn keys(recorder: &mut Recorder, parent: &Key, name: &str, path: &str, depth: usize) -> io::Result<()> {
    let mut opened = HKEY::default();
    // SAFETY: the pointer belongs to a local variable.
    let result =
        unsafe { RegOpenKeyExW(parent.0, &HSTRING::from(name), None, KEY_READ | KEY_WOW64_64KEY, &mut opened) };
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
    if depth < SHARED_DEPTH {
        let key = Arc::new(key);
        recorder.queue.add(names.into_iter().map(|name| {
            let path = format!("{path}\\{name}");
            Task::Key { parent: key.clone(), name, path, depth: depth + 1 }
        }));
        return Ok(());
    }
    for name in names {
        keys(recorder, &key, &name, &format!("{path}\\{name}"), depth + 1)?;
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

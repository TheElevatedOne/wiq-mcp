//! Commands without a window. Their output goes into files, so it survives a lost
//! connection and may be of any size.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use qemu_mcp_proto::{Fault, GUEST_DIR, JobInfo, Shell, script_command, windows_script};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};

use crate::launch::run_limited;
use crate::session::{Answer, Call, fault, value};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

enum Process {
    Child(Child),
    Handle(HANDLE),
}

// SAFETY: a process handle may be used from every thread.
unsafe impl Send for Process {}

impl Drop for Process {
    fn drop(&mut self) {
        if let Process::Handle(handle) = self {
            // SAFETY: the handle is ours and still open.
            let _ = unsafe { CloseHandle(*handle) };
        }
    }
}

struct Job {
    process: Process,
    pid: u32,
    command: String,
    output: PathBuf,
    started: Instant,
    ended: Option<(i32, Duration)>,
}

static JOBS: Mutex<BTreeMap<u32, Job>> = Mutex::new(BTreeMap::new());

impl Job {
    fn info(&mut self, number: u32) -> JobInfo {
        if self.ended.is_none() {
            let code = match &mut self.process {
                Process::Child(child) => child.try_wait().ok().flatten().map(|s| s.code().unwrap_or(-1)),
                Process::Handle(handle) => {
                    let mut code = 0;
                    // SAFETY: the handle is open as long as the job exists.
                    let ended = unsafe {
                        WaitForSingleObject(*handle, 0) == WAIT_OBJECT_0
                            && GetExitCodeProcess(*handle, &mut code).is_ok()
                    };
                    ended.then_some(code as i32)
                }
            };
            self.ended = code.map(|c| (c, self.started.elapsed()));
        }
        JobInfo {
            job: number,
            pid: self.pid,
            command: self.command.chars().take(200).collect(),
            running: self.ended.is_none(),
            exit_code: self.ended.map(|(code, _)| code),
            seconds: self.ended.map_or_else(|| self.started.elapsed(), |(_, time)| time).as_secs(),
            output_bytes: std::fs::metadata(&self.output).map_or(0, |m| m.len()),
        }
    }
}

/// A folder that no earlier job has used, also not before the last restart.
fn new_folder() -> std::io::Result<PathBuf> {
    let parent = Path::new(GUEST_DIR).join("jobs");
    std::fs::create_dir_all(&parent)?;
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let folder = parent.join(format!("{stamp:x}"));
    std::fs::create_dir(&folder)?;
    Ok(folder)
}

pub fn start(
    command: String,
    args: Vec<String>,
    shell: Shell,
    limited: bool,
    cwd: Option<String>,
    env: BTreeMap<String, String>,
) -> Answer {
    let folder = new_folder().map_err(fault)?;
    let output = folder.join("output.txt");
    let (program, args) = if shell == Shell::None {
        (command.clone(), args)
    } else {
        let (extension, text) = windows_script(shell, &command, cwd.as_deref());
        let script = folder.join(format!("script.{extension}"));
        std::fs::write(&script, text).map_err(fault)?;
        let (program, args) = script_command(shell, &script.to_string_lossy());
        (program.to_owned(), args)
    };
    let (process, pid) = if limited {
        let mut line = String::new();
        for (name, value) in &env {
            line += &format!("set \"{name}={value}\" && ");
        }
        line += &std::iter::once(&program).chain(&args).map(|w| quote(w)).collect::<Vec<_>>().join(" ");
        line += &format!(" > {} 2>&1", quote(&output.to_string_lossy()));
        // cmd removes the outermost quotes and keeps the rest as it is.
        let (handle, pid) = run_limited(&format!("cmd.exe /d /s /c \"{line}\""), cwd.as_deref()).map_err(fault)?;
        (Process::Handle(handle), pid)
    } else {
        let file = File::create(&output).map_err(fault)?;
        let mut process = Command::new(&program);
        process
            .args(&args)
            .envs(&env)
            .stdin(Stdio::null())
            .stderr(file.try_clone().map_err(fault)?)
            .stdout(file)
            .creation_flags(CREATE_NO_WINDOW);
        if let Some(cwd) = &cwd {
            process.current_dir(cwd);
        }
        let child = process.spawn().map_err(|e| fault(format!("could not start {program}: {e}")))?;
        let pid = child.id();
        (Process::Child(child), pid)
    };
    let mut jobs = JOBS.lock().unwrap();
    let number = jobs.keys().next_back().map_or(1, |n| n + 1);
    let mut job = Job { process, pid, command, output, started: Instant::now(), ended: None };
    let info = job.info(number);
    jobs.insert(number, job);
    value(info)
}

pub fn quote(word: &str) -> String {
    if !word.is_empty() && !word.contains([' ', '\t', '"', '&', '|', '<', '>', '^', '(', ')']) {
        return word.to_owned();
    }
    // The rules of CommandLineToArgvW: backslashes only count in front of a quote.
    let mut quoted = String::from("\"");
    let mut slashes = 0;
    for c in word.chars() {
        match c {
            '\\' => slashes += 1,
            '"' => {
                quoted.push_str(&"\\".repeat(slashes + 1));
                slashes = 0;
            }
            _ => slashes = 0,
        }
        quoted.push(c);
    }
    quoted.push_str(&"\\".repeat(slashes));
    quoted.push('"');
    quoted
}

fn with<T>(number: u32, use_it: impl FnOnce(&mut Job) -> T) -> Result<T, Fault> {
    let mut jobs = JOBS.lock().unwrap();
    jobs.get_mut(&number)
        .map(use_it)
        .ok_or_else(|| fault(format!("the helper knows no job {number}; it may have been restarted")))
}

pub fn wait(call: &Call, number: u32, wait_ms: u64) -> Answer {
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    loop {
        let info = with(number, |job| job.info(number))?;
        if !info.running || Instant::now() >= deadline || call.is_cancelled() {
            return value(info);
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

pub fn output(call: &Call, number: u32, offset: u64) -> Answer {
    let path = with(number, |job| job.output.clone())?;
    // A limited job creates the file itself, a moment after its start.
    let Ok(mut file) = File::open(path) else { return value(offset) };
    file.seek(SeekFrom::Start(offset)).map_err(fault)?;
    let mut buffer = vec![0; 256 * 1024];
    let mut at = offset;
    loop {
        match file.read(&mut buffer).map_err(fault)? {
            0 => return value(at),
            n => {
                call.send(&buffer[..n])?;
                at += n as u64;
            }
        }
    }
}

pub fn kill(number: u32) -> Answer {
    let info = with(number, |job| job.info(number))?;
    if info.running {
        let done = Command::new("taskkill.exe")
            .args(["/T", "/F", "/PID", &info.pid.to_string()])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(fault)?;
        let still = wait_for_end(number, Duration::from_secs(5))?;
        if still {
            return Err(fault(format!("could not stop it: {}", String::from_utf8_lossy(&done.stderr).trim())));
        }
    }
    value(())
}

fn wait_for_end(number: u32, patience: Duration) -> Result<bool, Fault> {
    let deadline = Instant::now() + patience;
    while with(number, |job| job.info(number).running)? {
        if Instant::now() > deadline {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(false)
}

pub fn list() -> Answer {
    let mut jobs = JOBS.lock().unwrap();
    value(jobs.iter_mut().map(|(number, job)| job.info(*number)).collect::<Vec<_>>())
}

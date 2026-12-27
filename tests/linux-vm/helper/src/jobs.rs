//! Commands whose output goes into files, so that it survives a lost connection.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use qemu_mcp_proto::{Fault, JobInfo, Shell};

use crate::session::{Answer, Call, fault, value};

struct Job {
    child: Child,
    command: String,
    output: PathBuf,
    started: Instant,
    ended: Option<i32>,
}

static JOBS: Mutex<BTreeMap<u32, Job>> = Mutex::new(BTreeMap::new());

impl Job {
    fn info(&mut self, number: u32) -> JobInfo {
        if self.ended.is_none() {
            let status = self.child.try_wait().ok().flatten();
            self.ended = status.map(|s| s.code().unwrap_or(128 + s.signal().unwrap_or(0)));
        }
        JobInfo {
            job: number,
            pid: self.child.id(),
            command: self.command.chars().take(200).collect(),
            running: self.ended.is_none(),
            exit_code: self.ended,
            seconds: self.started.elapsed().as_secs(),
            output_bytes: std::fs::metadata(&self.output).map_or(0, |m| m.len()),
        }
    }
}

/// Both kinds of shell are `/bin/sh` here.
pub fn start(
    command: String,
    args: Vec<String>,
    shell: Shell,
    cwd: Option<String>,
    env: BTreeMap<String, String>,
) -> Answer {
    let mut jobs = JOBS.lock().unwrap();
    let number = jobs.keys().next_back().map_or(1, |n| n + 1);
    let folder = PathBuf::from("/var/tmp/qemu-mcp-jobs").join(std::process::id().to_string());
    std::fs::create_dir_all(&folder).map_err(fault)?;
    let output = folder.join(format!("{number}.txt"));
    let file = File::create(&output).map_err(fault)?;
    let mut process = if shell == Shell::None {
        let mut process = Command::new(&command);
        process.args(&args);
        process
    } else {
        let mut process = Command::new("/bin/sh");
        process.arg("-c").arg(&command);
        process
    };
    process.envs(&env).stdin(Stdio::null()).stderr(file.try_clone().map_err(fault)?).stdout(file).process_group(0);
    if let Some(cwd) = &cwd {
        process.current_dir(cwd);
    }
    let child = process.spawn().map_err(|e| fault(format!("could not start {command}: {e}")))?;
    let mut job = Job { child, command, output, started: Instant::now(), ended: None };
    let info = job.info(number);
    jobs.insert(number, job);
    value(info)
}

fn with<T>(number: u32, use_it: impl FnOnce(&mut Job) -> T) -> Result<T, Fault> {
    JOBS.lock().unwrap().get_mut(&number).map(use_it).ok_or_else(|| fault(format!("the helper knows no job {number}")))
}

pub fn wait(call: &Call, number: u32, wait_ms: u64) -> Answer {
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    loop {
        let info = with(number, |job| job.info(number))?;
        if !info.running || Instant::now() >= deadline || call.is_cancelled() {
            return value(info);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

pub fn output(call: &Call, number: u32, offset: u64) -> Answer {
    let mut file = File::open(with(number, |job| job.output.clone())?).map_err(fault)?;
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
        // SAFETY: plain system call. The job leads a process group of its own.
        unsafe { libc::kill(-(info.pid as i32), libc::SIGKILL) };
        with(number, |job| job.child.wait().map(drop))?.map_err(fault)?;
    }
    value(())
}

pub fn list() -> Answer {
    value(JOBS.lock().unwrap().iter_mut().map(|(number, job)| job.info(*number)).collect::<Vec<_>>())
}

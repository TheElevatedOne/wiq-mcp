//! Commands without a window. Their output goes into files, so it survives a lost
//! connection and may be of any size.

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard, Once};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use qemu_mcp_proto::{Fault, GUEST_DIR, JobInfo, Shell, script_command, windows_script};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

use crate::environment;
use crate::group::Group;
use crate::session::{Answer, Call, fault, value};
use crate::starter::{self, How, Request};
use crate::system::Handle;

pub const OUTPUT: &str = "output.txt";

/// Folders of ended jobs go after this time, or when there are too many of them.
const KEPT_FOR: Duration = Duration::from_secs(24 * 3600);
const KEPT: usize = 200;

/// A program that prints for ever would fill the disk of the guest, and with it the one of the
/// host.
const MAX_OUTPUT: u64 = 1 << 30;

struct Job {
    process: Handle,
    group: Group,
    pid: u32,
    command: String,
    folder: PathBuf,
    started: Instant,
    ended: Option<(i32, Duration)>,
}

static JOBS: Mutex<BTreeMap<u32, Job>> = Mutex::new(BTreeMap::new());

fn jobs() -> MutexGuard<'static, BTreeMap<u32, Job>> {
    JOBS.lock().unwrap_or_else(|e| e.into_inner())
}

impl Job {
    fn info(&mut self, number: u32) -> JobInfo {
        if self.ended.is_none() {
            self.ended = self.process.exit_code().map(|code| (code, self.started.elapsed()));
        }
        JobInfo {
            job: number,
            pid: self.pid,
            command: self.command.chars().take(200).collect(),
            running: self.ended.is_none(),
            exit_code: self.ended.map(|(code, _)| code),
            seconds: self.ended.map_or_else(|| self.started.elapsed(), |(_, time)| time).as_secs(),
            output_bytes: std::fs::metadata(self.folder.join(OUTPUT)).map_or(0, |m| m.len()),
        }
    }
}

fn all_folders() -> PathBuf {
    Path::new(GUEST_DIR).join("jobs")
}

/// A folder that no earlier job has used, also not before the last restart.
pub fn new_folder() -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(all_folders())?;
    loop {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let folder = all_folders().join(format!("{stamp:x}"));
        match std::fs::create_dir(&folder) {
            // Two jobs in the same moment: the clock has steps of 100 ns.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            result => return result.map(|()| folder),
        }
    }
}

/// Removes what earlier jobs have left behind.
pub fn tidy() {
    let running: HashSet<PathBuf> = {
        let mut jobs = jobs();
        jobs.iter_mut().filter_map(|(n, job)| job.info(*n).running.then(|| job.folder.clone())).collect()
    };
    let Ok(entries) = std::fs::read_dir(all_folders()) else { return };
    // The output of a program that still writes is newer than its folder.
    let changed = |path: &Path| std::fs::metadata(path).and_then(|m| m.modified()).unwrap_or(UNIX_EPOCH);
    let mut folders: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| !running.contains(path))
        .map(|path| (changed(&path).max(changed(&path.join(OUTPUT))), path))
        .collect();
    folders.sort_by(|a, b| b.cmp(a));
    for (index, (time, folder)) in folders.into_iter().enumerate() {
        if (index >= KEPT || time.elapsed().is_ok_and(|age| age > KEPT_FOR)) && std::fs::remove_dir_all(&folder).is_ok()
        {
            jobs().retain(|_, job| job.folder != folder);
        }
    }
}

/// Ends the jobs that have written too much.
fn watch_sizes() -> ! {
    loop {
        std::thread::sleep(Duration::from_secs(1));
        for (number, job) in jobs().iter_mut() {
            if job.ended.is_some() || !job.info(*number).running || job.info(*number).output_bytes < MAX_OUTPUT {
                continue;
            }
            job.group.end();
            let note = format!("\n[stopped: more than {} MB of output]\n", MAX_OUTPUT >> 20);
            let file = File::options().append(true).open(job.folder.join(OUTPUT));
            let _ = file.and_then(|mut file| file.write_all(note.as_bytes()));
        }
    }
}

pub fn start(
    command: String,
    args: Vec<String>,
    shell: Shell,
    limited: bool,
    cwd: Option<String>,
    env: BTreeMap<String, String>,
) -> Answer {
    static WATCH: Once = Once::new();
    WATCH.call_once(|| drop(std::thread::spawn(|| watch_sizes())));
    let folder = new_folder().map_err(fault)?;
    let started = start_in(&folder, &command, args, shell, limited, cwd, env);
    let (process, group, pid) = started.inspect_err(|_| drop(std::fs::remove_dir_all(&folder)))?;
    let mut jobs = jobs();
    let number = jobs.keys().next_back().map_or_else(first_number, |n| n + 1);
    let mut job = Job { process, group, pid, command, folder, started: Instant::now(), ended: None };
    let info = job.info(number);
    jobs.insert(number, job);
    if number % 50 == 0 {
        std::thread::spawn(tidy);
    }
    value(info)
}

/// Returns the process, everything that belongs to it, and the number that the user would see.
fn start_in(
    folder: &Path,
    command: &str,
    args: Vec<String>,
    shell: Shell,
    limited: bool,
    cwd: Option<String>,
    env: BTreeMap<String, String>,
) -> Result<(Handle, Group, u32), Fault> {
    let (program, args) = if shell == Shell::None {
        (command.to_owned(), args)
    } else {
        let (extension, text) = windows_script(shell, command, cwd.as_deref());
        let script = folder.join(format!("script.{extension}"));
        std::fs::write(&script, text).map_err(fault)?;
        let (program, args) = script_command(shell, &script.to_string_lossy());
        (program.to_owned(), args)
    };
    let group = Group::new(false).map_err(fault)?;
    if limited {
        let request = Request { program, args, cwd, env, how: How::Quiet };
        let process = starter::start(folder, &request, true, Some(&group))?;
        let begin = Instant::now();
        loop {
            if let Some(progress) = starter::progress(folder, &process)? {
                return Ok((process, group, progress.pid));
            }
            if begin.elapsed() > Duration::from_secs(30) {
                group.end();
                return Err(fault("Windows does not get round to starting the program"));
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }
    environment::check(&env)?;
    environment::refresh();
    let output = File::create(folder.join(OUTPUT)).map_err(fault)?;
    let mut process = quiet(&program, &args, cwd.as_deref())?;
    process.envs(&env).stdin(Stdio::null()).stderr(output.try_clone().map_err(fault)?).stdout(output);
    let child = process.spawn().map_err(|e| fault(format!("could not start {program}: {e}")))?;
    let (pid, process) = (child.id(), Handle::from(child));
    group.add(process.0);
    Ok((process, group, pid))
}

/// The host may still ask for jobs of the helper that ran before this one, so their numbers
/// must not come again.
fn first_number() -> u32 {
    let seconds = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    (seconds % 1_000_000_000) as u32
}

/// A program without a window. Its input and output are still to be set.
pub fn quiet(program: &str, args: &[String], cwd: Option<&str>) -> Result<Command, Fault> {
    if let Some(cwd) = cwd
        && !Path::new(cwd).is_dir()
    {
        return Err(fault(format!("there is no folder {cwd}")));
    }
    let folder = cwd.map_or_else(environment::home, PathBuf::from);
    let mut command = Command::new(find(program, &folder));
    command.args(args).creation_flags(CREATE_NO_WINDOW.0).current_dir(folder);
    Ok(command)
}

/// Windows only completes the ending .exe, but many tools are scripts, such as npx.cmd. And
/// it looks first into the folder of the helper, into which other programs may write.
fn find(program: &str, folder: &Path) -> OsString {
    const ENDS: [&str; 4] = [".exe", ".cmd", ".bat", ".com"];
    let is_complete = ENDS.iter().any(|end| program.to_lowercase().ends_with(end));
    let ends: &[&str] = if is_complete { &[""] } else { &ENDS };
    let look = |folder: &Path| {
        // Programs from the store are links that cannot be followed.
        let is_there = |path: &PathBuf| std::fs::symlink_metadata(path).is_ok_and(|m| !m.is_dir());
        ends.iter().map(|end| folder.join(format!("{program}{end}"))).find(is_there)
    };
    let path = std::env::var_os("PATH").unwrap_or_default();
    let in_path = || std::env::split_paths(&path).find_map(|folder| look(&folder));
    let found =
        if program.contains(['\\', '/']) { look(folder).or_else(in_path) } else { in_path().or_else(|| look(folder)) };
    found.map_or_else(|| program.into(), PathBuf::into_os_string)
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
    jobs()
        .get_mut(&number)
        .map(use_it)
        .ok_or_else(|| fault(format!("the helper knows no job {number}; it may have been restarted")))
}

pub fn wait(call: &Call, number: u32, wait_ms: u64) -> Answer {
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    let process = with(number, |job| job.process.try_clone())?.map_err(fault)?;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        // In short steps, because the host may cancel.
        let has_ended = process.wait(Some(left.min(Duration::from_millis(100)))).is_some();
        if has_ended || left.is_zero() || call.is_cancelled() {
            return value(with(number, |job| job.info(number))?);
        }
    }
}

pub fn output(call: &Call, number: u32, offset: u64) -> Answer {
    let path = with(number, |job| job.folder.join(OUTPUT))?;
    let mut file = File::open(path).map_err(|e| fault(format!("the output of job {number} is gone: {e}")))?;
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

/// Ends the program and everything it has started.
pub fn kill(number: u32) -> Answer {
    let process = with(number, |job| {
        job.group.end();
        job.process.try_clone()
    })?;
    if process.map_err(fault)?.wait(Some(Duration::from_secs(5))).is_none() {
        return Err(fault(format!("job {number} does not end")));
    }
    value(())
}

pub fn list() -> Answer {
    value(jobs().iter_mut().map(|(number, job)| job.info(*number)).collect::<Vec<_>>())
}

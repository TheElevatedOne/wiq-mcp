//! Programs that the user of the desktop can see.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use qemu_mcp_proto::{Fault, Launched, Window};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx};
use windows::Win32::UI::Shell::{
    SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, PCWSTR};

use crate::environment;
use crate::jobs::{new_folder, quote};
use crate::session::{Answer, Call, fault, fault_with, value};
use crate::starter::{self, How, Progress, Request};
use crate::system::Handle;
use crate::window;

pub struct What {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub env: BTreeMap<String, String>,
}

pub fn launch(call: &Call, what: What, limited: bool, window_wait_ms: u64) -> Answer {
    let watch = Watch::new(&what);
    let folder = new_folder().map_err(fault)?;
    let What { program, args, cwd, env } = what;
    let request = Request { program, args, cwd, env, how: How::Visible { watch_ms: window_wait_ms + 5000 } };
    let result = follow(call, &folder, &request, limited, Duration::from_millis(window_wait_ms), watch);
    let _ = std::fs::remove_dir_all(&folder);
    let mut launched = result?;
    // A program that a background process has started may stay behind the other windows.
    launched.window = launched.window.map(|w| window::bring_to_front(w.hwnd).unwrap_or(w));
    value(launched)
}

/// Starts the program and waits for its window.
fn follow(
    call: &Call,
    folder: &Path,
    request: &Request,
    limited: bool,
    patience: Duration,
    mut watch: Watch,
) -> Result<Launched, Fault> {
    let process = starter::start(folder, request, limited, None)?;
    let begin = Instant::now();
    let mut now = Progress::default();
    let mut started: Option<Instant> = None;
    let mut handed_over: Option<Instant> = None;
    let mut window: Option<Window> = None;
    while window.is_none() && !call.is_cancelled() {
        if handed_over.is_none()
            && let Some(progress) = starter::progress(folder, &process)?
        {
            started.get_or_insert_with(Instant::now);
            now = progress;
            // Without a process of its own the work has gone to a program that was already running.
            let is_old = now.pid == 0 || watch.before.values().any(|w| w.pid == now.pid);
            handed_over = (now.exit_code.is_some() || is_old).then(Instant::now);
        }
        if started.is_none() && window::covered_by() == Some(window::PROMPT_IS_OPEN) {
            return Err(fault_with(
                format!("{} waits, because {}", request.program, window::PROMPT_IS_OPEN),
                "answer it with screenshot, and keyboard with via=host",
            ));
        }
        // Many programs show their window from a second process. And before a program starts,
        // Windows may show a window with a question.
        let any = begin.elapsed() > Duration::from_millis(1500);
        window = watch.new_window(now.pid, any);
        if window.is_none() && started.is_some() {
            window = watch.old_window(&now.program, handed_over.is_some());
        }
        // One that has failed starts no second one. One that has not may have done so, and
        // apps from the store are slow.
        let grace = Duration::from_secs(if now.exit_code.unwrap_or(0) == 0 { 8 } else { 2 });
        let has_time = match started {
            Some(_) => begin.elapsed() < patience && handed_over.is_none_or(|at| at.elapsed() < grace),
            None => begin.elapsed() < patience.max(Duration::from_secs(20)),
        };
        if !has_time {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if window.is_none() && started.is_none() {
        return Err(fault_with(
            format!("Windows has not started {} for {} seconds", request.program, begin.elapsed().as_secs()),
            "it may ask the user something first: take a screenshot",
        ));
    }
    Ok(Launched { pid: now.pid, window, exit_code: now.exit_code })
}

/// Which windows have changed since the start of a program.
struct Watch {
    before: HashMap<i64, Window>,
    front: Option<i64>,
    /// What may be the name of a document, which programs show in their title.
    names: Vec<String>,
    /// An older window that has changed, and since when it looks like that.
    changed: Option<(i64, String, Instant)>,
}

impl Watch {
    fn new(what: &What) -> Self {
        let before = window::list().into_iter().map(|w| (w.hwnd, w)).collect();
        let file_name = |path: &String| path.rsplit(['\\', '/']).next().unwrap_or_default().to_lowercase();
        let names = [&what.program].into_iter().chain(&what.args).map(file_name);
        // Short ones are in the titles of other windows as well.
        let names = names.filter(|name| name.len() > 4).collect();
        Self { before, front: window::front(), names, changed: None }
    }

    fn new_window(&self, pid: u32, any: bool) -> Option<Window> {
        let mut new: Vec<Window> = window::list().into_iter().filter(|w| !self.before.contains_key(&w.hwnd)).collect();
        new.sort_by_key(|w| w.pid != pid);
        new.into_iter().next().filter(|w| any || w.pid == pid)
    }

    /// A program that was already running shows a document in the window that it has: that
    /// comes to the front or gets another title. Waits until it has settled.
    fn old_window(&mut self, program: &str, handed_over: bool) -> Option<Window> {
        let sign = |w: &Window| {
            let before = self.before.get(&w.hwnd)?;
            let is_its_own = w.process.eq_ignore_ascii_case(program);
            let has_new_title = handed_over && w.title != before.title;
            let title = w.title.to_lowercase();
            let has_name = handed_over && self.names.iter().any(|name| title.contains(name));
            let has_come = w.focused && Some(w.hwnd) != self.front && (handed_over || is_its_own);
            // The surest one first. Other programs change their titles by themselves.
            let signs = [has_new_title && (has_name || w.focused), has_come, has_name, has_new_title && is_its_own];
            signs.iter().position(|is| *is)
        };
        let found = window::list().into_iter().filter_map(|w| Some((sign(&w)?, w)));
        let (_, window) = found.min_by_key(|(sign, _)| *sign)?;
        match &self.changed {
            Some((hwnd, title, since)) if *hwnd == window.hwnd && *title == window.title => {
                (since.elapsed() > Duration::from_millis(1500)).then_some(window)
            }
            _ => {
                self.changed = Some((window.hwnd, window.title, Instant::now()));
                None
            }
        }
    }
}

/// Through the shell, so that documents, shortcuts and URLs work. Runs in a process of its
/// own, see `starter`.
pub fn open(what: &Request) -> Result<Option<Handle>, Fault> {
    let file = HSTRING::from(&what.program);
    let parameters = HSTRING::from(what.args.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" "));
    // Like a double click, which starts a program in its own folder.
    let own = Path::new(&what.program).parent().filter(|p| p.is_absolute()).map(Path::to_owned);
    let folder = what.cwd.as_ref().map(PathBuf::from).or(own).unwrap_or_else(environment::home);
    let folder = HSTRING::from(folder.as_path());
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        // Without a message loop the shell has to finish everything before it returns.
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC,
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(parameters.as_ptr()),
        lpDirectory: PCWSTR(folder.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // SAFETY: the strings outlive the call. Parts of the shell need this kind of apartment.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        ShellExecuteExW(&mut info).map_err(|e| fault(format!("could not start {}: {}", what.program, e.message())))?;
    }
    Ok((!info.hProcess.is_invalid()).then_some(Handle(info.hProcess)))
}

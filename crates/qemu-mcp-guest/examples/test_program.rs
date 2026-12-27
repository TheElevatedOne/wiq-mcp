//! What the tests under Wine start through the helper. The first argument says what it does.

#[cfg(windows)]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["args", rest @ ..] => print_args(rest),
        ["exit", code] => std::process::exit(code.parse().unwrap()),
        ["echo"] => echo(),
        ["flood", count] => flood(count.parse().unwrap()),
        ["parent", file] => parent(file),
        ["beat", file] => beat(file),
        ["lock", file, ms] => lock(file, ms.parse().unwrap()),
        ["serve", port] => serve(port.parse().unwrap()),
        ["deaf", port] => deaf(port.parse().unwrap()),
        ["window", title, file] => window::show(title, file),
        ["hang", title] => window::hang(title),
        ["hand", title, new_title] => window::hand_over(title, new_title),
        ["/run", "/tn", qemu_mcp_proto::TASK_NAME] => run_the_task(),
        other => panic!("unknown: {other:?}"),
    }
}

#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
fn print_args(args: &[&str]) {
    println!("cwd={}", std::env::current_dir().unwrap().display());
    println!("variable={}", std::env::var("QEMU_MCP_TEST").unwrap_or_default());
    for arg in args {
        println!("[{arg}]");
    }
}

/// Repeats its input and says at the end how long it was.
#[cfg(windows)]
fn echo() {
    use std::io::{Read, Write};
    let (mut input, mut output) = (std::io::stdin().lock(), std::io::stdout().lock());
    let mut buffer = vec![0; 65536];
    let mut count = 0;
    while let Ok(n @ 1..) = input.read(&mut buffer) {
        output.write_all(&buffer[..n]).unwrap();
        output.flush().unwrap();
        count += n;
    }
    write!(output, "end after {count}").unwrap();
    output.flush().unwrap();
    std::process::exit(7);
}

#[cfg(windows)]
fn flood(count: usize) {
    use std::io::Write;
    let line: Vec<u8> = (0..count).map(|i| b'a' + (i % 26) as u8).collect();
    std::io::stdout().write_all(&line).unwrap();
}

/// Starts another process and waits for it.
#[cfg(windows)]
fn parent(file: &str) {
    let mut child = std::process::Command::new(std::env::current_exe().unwrap()).args(["beat", file]).spawn().unwrap();
    println!("started");
    child.wait().unwrap();
}

/// Shows that it is alive by a file that grows.
#[cfg(windows)]
fn beat(file: &str) {
    use std::io::Write;
    let mut file = std::fs::File::options().create(true).append(true).open(file).unwrap();
    for _ in 0..1200 {
        file.write_all(b".").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[cfg(windows)]
fn lock(file: &str, ms: u64) {
    use std::os::windows::fs::OpenOptionsExt;
    let _file = std::fs::File::options().read(true).write(true).share_mode(0).open(file).unwrap();
    println!("locked");
    std::thread::sleep(std::time::Duration::from_millis(ms));
}

/// What the Task Scheduler does with the task of the helper.
#[cfg(windows)]
fn run_the_task() {
    let helper = format!(r"{}\qemu-mcp-guest.exe", qemu_mcp_proto::GUEST_DIR);
    let started = std::process::Command::new(helper).env("QEMU_MCP_STARTED_BY", "task").spawn();
    println!("{started:?}");
}

/// Every connection gets back what it sends, and a word at the end.
#[cfg(windows)]
fn serve(port: u16) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    for stream in listener.incoming() {
        let mut stream = stream.unwrap();
        std::thread::spawn(move || {
            let mut buffer = vec![0; 65536];
            while let Ok(n @ 1..) = stream.read(&mut buffer) {
                if stream.write_all(&buffer[..n]).is_err() {
                    return;
                }
            }
            let _ = stream.write_all(b"bye");
        });
    }
}

/// Accepts connections and never reads from them.
#[cfg(windows)]
fn deaf(port: u16) {
    let listener = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    let all: Vec<_> = listener.incoming().collect();
    drop(all);
}

#[cfg(windows)]
mod window {
    use std::cell::RefCell;

    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        BS_AUTOCHECKBOX, CreateWindowExW, DefWindowProcW, DispatchMessageW, EN_CHANGE, ES_AUTOHSCROLL, ES_MULTILINE,
        FindWindowW, GetMessageW, GetWindowTextLengthW, GetWindowTextW, HMENU, MSG, PostQuitMessage, RegisterClassW,
        SendMessageW, SetForegroundWindow, SetWindowTextW, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_COMMAND,
        WM_DESTROY, WM_SETFOCUS, WM_SETTEXT, WNDCLASSW, WS_BORDER, WS_CHILD, WS_OVERLAPPEDWINDOW, WS_TABSTOP,
        WS_VISIBLE,
    };
    use windows::core::{HSTRING, PCWSTR, w};

    const EDIT: usize = 100;
    const BUTTON: usize = 101;

    struct State {
        title: String,
        file: String,
        edit: HWND,
        pressed: u32,
    }

    thread_local! {
        static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    }

    unsafe extern "system" fn answer(window: HWND, message: u32, wide: WPARAM, long: LPARAM) -> LRESULT {
        let edit = STATE.with_borrow(|s| s.as_ref().map(|s| s.edit)).unwrap_or_default();
        unsafe {
            match message {
                WM_COMMAND if wide.0 & 0xffff == BUTTON => {
                    let title = STATE.with_borrow_mut(|s| {
                        let state = s.as_mut().unwrap();
                        state.pressed += 1;
                        format!("{} pressed {}", state.title, state.pressed)
                    });
                    let _ = SetWindowTextW(window, &HSTRING::from(title));
                }
                WM_COMMAND if wide.0 == EDIT | (EN_CHANGE as usize) << 16 => {
                    let mut text = vec![0; GetWindowTextLengthW(edit) as usize + 1];
                    let length = GetWindowTextW(edit, &mut text) as usize;
                    let file = STATE.with_borrow(|s| s.as_ref().unwrap().file.clone());
                    std::fs::write(file, String::from_utf16_lossy(&text[..length])).unwrap();
                }
                WM_SETFOCUS => _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(Some(edit)),
                WM_DESTROY => PostQuitMessage(0),
                _ => return DefWindowProcW(window, message, wide, long),
            }
        }
        LRESULT(0)
    }

    fn create(title: &str) -> HWND {
        unsafe {
            let class = WNDCLASSW {
                lpfnWndProc: Some(answer),
                hInstance: GetModuleHandleW(None).unwrap().into(),
                lpszClassName: w!("qemu-mcp test"),
                hbrBackground: windows::Win32::Graphics::Gdi::HBRUSH(16 as _),
                ..Default::default()
            };
            RegisterClassW(&class);
            let (style, title) = (WS_OVERLAPPEDWINDOW | WS_VISIBLE, HSTRING::from(title));
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("qemu-mcp test"),
                &title,
                style,
                100,
                80,
                500,
                400,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        }
    }

    fn child(parent: HWND, class: PCWSTR, text: PCWSTR, style: u32, y: i32, h: i32, id: usize) -> HWND {
        let style = WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(style);
        let id = Some(HMENU(id as _));
        unsafe { CreateWindowExW(WINDOW_EX_STYLE(0), class, text, style, 10, y, 460, h, Some(parent), id, None, None) }
            .unwrap()
    }

    pub fn show(title: &str, file: &str) {
        let window = create(title);
        let lines = WS_BORDER.0 | (ES_MULTILINE | ES_AUTOHSCROLL) as u32;
        let edit = child(window, w!("EDIT"), PCWSTR::null(), lines, 10, 200, EDIT);
        child(window, w!("BUTTON"), w!("Press me"), 0, 220, 40, BUTTON);
        child(window, w!("BUTTON"), w!("Check me"), BS_AUTOCHECKBOX as u32, 270, 40, 102);
        STATE.set(Some(State { title: title.into(), file: file.into(), edit, pressed: 0 }));
        unsafe {
            let _ = SetForegroundWindow(window);
            let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(Some(edit));
            let mut message = MSG::default();
            while GetMessageW(&mut message, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }

    /// What a program does that only runs once: the first one shows the document.
    pub fn hand_over(title: &str, new_title: &str) {
        let text = HSTRING::from(new_title);
        unsafe {
            let first = FindWindowW(w!("qemu-mcp test"), &HSTRING::from(title)).unwrap();
            SendMessageW(first, WM_SETTEXT, None, Some(LPARAM(text.as_ptr() as isize)));
        }
    }

    /// Shows a window and never answers it.
    pub fn hang(title: &str) {
        create(title);
        std::thread::sleep(std::time::Duration::from_secs(120));
    }
}

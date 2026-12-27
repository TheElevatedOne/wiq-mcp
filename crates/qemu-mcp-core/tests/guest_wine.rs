//! The Windows helper under Wine on an invisible display, driven by the real client.
//!
//!     make guest-test
//!
//! Wine gets a prefix and a home folder of its own below target/wine. What belongs to
//! Windows alone cannot be tested here: PowerShell, text recognition, most of UI Automation,
//! other rights for a program, and how the virtio-serial driver answers.
#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail, ensure};
use qemu_mcp_core::backend::ChannelIo;
use qemu_mcp_core::guest::helper::{Event, Helper};
use qemu_mcp_proto::{
    Acted, FileDone, FileEntry, Frame, GUEST_DIR, Info, JobInfo, Launched, OcrLine, Op, Rect, Shell, StateLine, Tree,
    Typed, UiAct, Window, WindowAct, encode,
};
use serde_json::Value;
use sha2::{Digest, Sha256};

const PIPE: &str = r"\\.\pipe\qemu-mcp-test";
const PROGRAM: &str = r"C:\test\program.exe";
/// The same without a console window.
const SILENT: &str = r"C:\test\silent.exe";

// -------------------------------------------------------------------- surroundings

/// Wine with an invisible display, the bridge that stands for QEMU, and the helper.
struct Desk {
    root: PathBuf,
    runtime: PathBuf,
    display: String,
    gamescope: Child,
    port: u16,
}

fn built(name: &str) -> PathBuf {
    let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/x86_64-pc-windows-gnu/release");
    let path = target.join(name);
    assert!(path.is_file(), "{} is missing, run `make guest-test`", path.display());
    path
}

impl Desk {
    fn start() -> Result<Self> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/wine");
        std::fs::create_dir_all(root.join("home"))?;
        let root = root.canonicalize()?;
        // Not below target, because names of sockets have to be short.
        let runtime = std::env::temp_dir().join(format!("qemu-mcp-wine-{}", std::process::id()));
        std::fs::create_dir_all(&runtime)?;
        std::fs::set_permissions(&runtime, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
        let port = TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port();
        let mut desk = Self { root, runtime, display: String::new(), gamescope: Command::new("true").spawn()?, port };
        // `cat` ends with this process, whatever happens to it, and gamescope with `cat`.
        desk.gamescope = desk
            .clean("gamescope")
            .args(["--backend", "headless", "-W", "1280", "-H", "720", "--", "sh", "-c"])
            .arg("echo $DISPLAY > \"$XDG_RUNTIME_DIR/display\"; exec cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("gamescope")?;
        let file = desk.runtime.join("display");
        desk.display = until("the display", 30, || {
            Ok(std::fs::read_to_string(&file).ok().map(|d| d.trim().to_owned()).filter(|d| !d.is_empty()))
        })?;
        if !desk.root.join("prefix/drive_c/windows/explorer.exe").exists() {
            println!("creating the prefix");
            ensure!(desk.wine("wineboot").arg("-i").status()?.success(), "wineboot failed");
        }
        // Only the desktop of this name has a shell, whose rights the helper looks for.
        for (key, name, value) in [
            (r"HKCU\Software\Wine\Explorer", "/v Desktop", "Default"),
            (r"HKCU\Software\Wine\Explorer\Desktops", "/v Default", "1280x720"),
            (r"HKCR\.txt", "/ve", "txtfile"),
        ] {
            let mut reg = desk.wine("reg");
            reg.args(["add", key]).args(name.split(' ')).args(["/d", value, "/f"]);
            ensure!(reg.status()?.success(), "reg add {key}");
        }
        // The first settings of Wine only count for a new desktop.
        desk.clean("wineserver").arg("-k").status()?;
        std::fs::create_dir_all(desk.disk(r"C:\test"))?;
        std::fs::copy(built("examples/test_program.exe"), desk.disk(PROGRAM))?;
        let mut silent = std::fs::read(built("examples/test_program.exe"))?;
        let header = u32::from_le_bytes(silent[0x3c..0x40].try_into()?) as usize;
        // Subsystem in the optional header: 2 means windows instead of a console.
        silent[header + 24 + 68] = 2;
        std::fs::write(desk.disk(SILENT), silent)?;
        std::fs::copy(built("examples/port_bridge.exe"), desk.disk(r"C:\test\bridge.exe"))?;
        std::fs::create_dir_all(desk.disk(GUEST_DIR))?;
        std::fs::copy(built("qemu-mcp-guest.exe"), desk.disk(&helper_path()))?;
        Ok(desk)
    }

    /// Nothing of the user's session: no display, no home folder, no sound.
    fn clean(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("PATH", "/usr/bin")
            .env("LANG", "C.UTF-8")
            .env("HOME", self.root.join("home"))
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("WINEPREFIX", self.root.join("prefix"))
            .env("WINEDEBUG", std::env::var("QEMU_MCP_WINEDEBUG").unwrap_or("-all".into()))
            // The last one lets a test put another program into its place.
            .env("WINEDLLOVERRIDES", "mscoree=d;mshtml=d;winemenubuilder.exe=d;schtasks.exe=n,b");
        command
    }

    fn wine(&self, program: &str) -> Command {
        assert!(!self.display.is_empty());
        let mut command = self.clean("wine");
        command.arg(program).env("DISPLAY", &self.display).env("QEMU_MCP_PORT", PIPE);
        command.stdin(Stdio::null()).stdout(Stdio::null());
        command
    }

    /// Where a path of the guest lies on this computer.
    fn disk(&self, path: &str) -> PathBuf {
        self.root.join("prefix/drive_c").join(path.trim_start_matches(r"C:\").replace('\\', "/"))
    }

    fn start_bridge(&self) -> Result<Child> {
        let bridge = self.wine(r"C:\test\bridge.exe").args([PIPE, &self.port.to_string()]).spawn()?;
        until("the bridge", 30, || Ok(TcpStream::connect(("127.0.0.1", self.port)).ok()))?;
        Ok(bridge)
    }

    fn start_helper(&self) -> Result<Child> {
        Ok(self.wine(&helper_path()).spawn()?)
    }

    /// On this side of Wine.
    fn helper_pids(&self) -> Result<Vec<u32>> {
        let prefix = format!("WINEPREFIX={}", self.root.join("prefix").display());
        let mut pids = Vec::new();
        for entry in std::fs::read_dir("/proc")?.flatten() {
            let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else { continue };
            let read = |name: &str| std::fs::read(entry.path().join(name)).unwrap_or_default();
            let is_helper = read("cmdline").split(|b| *b == 0).next().is_some_and(|p| p.ends_with(b"guest.exe"));
            if is_helper && read("environ").split(|b| *b == 0).any(|v| v == prefix.as_bytes()) {
                pids.push(pid);
            }
        }
        Ok(pids)
    }

    /// What `open_channel` of a backend gives.
    fn channel(&self) -> Result<TcpStream> {
        let stream = TcpStream::connect(("127.0.0.1", self.port))?;
        stream.set_nodelay(true)?;
        Ok(stream)
    }

    async fn connect(&self) -> Result<Arc<Helper>> {
        connect(self.channel()?).await
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        let _ = self.clean("wineserver").arg("-k").status();
        drop(self.gamescope.stdin.take());
        let _ = self.gamescope.wait();
        let _ = std::fs::remove_dir_all(&self.runtime);
    }
}

fn helper_path() -> String {
    format!(r"{GUEST_DIR}\qemu-mcp-guest.exe")
}

async fn connect(stream: TcpStream) -> Result<Arc<Helper>> {
    let (writer, closing) = (stream.try_clone()?, stream.try_clone()?);
    let close = Box::new(move || drop(closing.shutdown(Shutdown::Both)));
    Helper::connect(ChannelIo { reader: Box::new(stream), writer: Box::new(writer), close }, Duration::from_secs(15))
        .await
}

fn until<T>(what: &str, seconds: u64, mut look: impl FnMut() -> Result<Option<T>>) -> Result<T> {
    let begin = Instant::now();
    loop {
        if let Some(found) = look()? {
            return Ok(found);
        }
        ensure!(begin.elapsed() < Duration::from_secs(seconds), "{what} does not come within {seconds} s");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// The error of something that has to fail.
fn error<T>(result: Result<T>) -> Result<String> {
    match result {
        Ok(_) => bail!("this should have failed"),
        Err(e) => Ok(format!("{e:#}")),
    }
}

// -------------------------------------------------------------------- requests

struct Command2 {
    command: String,
    args: Vec<String>,
    shell: Shell,
    limited: bool,
    cwd: Option<String>,
    env: BTreeMap<String, String>,
}

fn program(args: &[&str]) -> Command2 {
    Command2 {
        command: PROGRAM.into(),
        args: args.iter().map(|a| (*a).to_owned()).collect(),
        shell: Shell::None,
        limited: false,
        cwd: None,
        env: BTreeMap::new(),
    }
}

fn cmd(text: &str) -> Command2 {
    Command2 { command: text.into(), args: Vec::new(), shell: Shell::Cmd, ..program(&[]) }
}

async fn start(helper: &Arc<Helper>, c: Command2) -> Result<JobInfo> {
    let Command2 { command, args, shell, limited, cwd, env } = c;
    helper.ask(Op::JobStart { command, args, shell, limited, cwd, env }).await
}

async fn output(helper: &Arc<Helper>, job: u32) -> Result<Vec<u8>> {
    let (bytes, end) = bytes_of(helper, Op::JobOutput { job, offset: 0 }).await?;
    ensure!(end.as_u64() == Some(bytes.len() as u64), "{end} is not the end of {} bytes", bytes.len());
    Ok(bytes)
}

/// Exit code and output.
async fn run(helper: &Arc<Helper>, c: Command2) -> Result<(i32, String)> {
    let job = start(helper, c).await?.job;
    let info: JobInfo = helper.ask(Op::JobWait { job, wait_ms: 30_000 }).await?;
    let text = String::from_utf8(output(helper, job).await?).context("this is not UTF-8")?;
    Ok((info.exit_code.context("it still runs")?, text.replace("\r\n", "\n")))
}

async fn bytes_of(helper: &Arc<Helper>, op: Op) -> Result<(Vec<u8>, Value)> {
    let mut exchange = helper.open(op).await?;
    let mut all = Vec::new();
    loop {
        match exchange.next().await? {
            Event::Bytes(bytes) => all.extend(bytes),
            Event::End => {}
            Event::Done(value) => return Ok((all, value)),
        }
    }
}

async fn read(helper: &Arc<Helper>, path: &str) -> Result<Vec<u8>> {
    let (bytes, done) = bytes_of(helper, Op::FileRead { path: path.into(), offset: 0, max: None }).await?;
    let done: FileDone = serde_json::from_value(done)?;
    ensure!(done.size == bytes.len() as u64 && done.sha256 == sha256(&bytes), "wrong size or hash");
    Ok(bytes)
}

async fn write(helper: &Arc<Helper>, path: &str, bytes: &[u8]) -> Result<()> {
    let mut exchange = helper.open(Op::FileWrite { path: path.into() }).await?;
    exchange.send(bytes).await?;
    exchange.finish_sending().await?;
    loop {
        if let Event::Done(value) = exchange.next().await? {
            let done: FileDone = serde_json::from_value(value)?;
            ensure!(done.size == bytes.len() as u64 && done.sha256 == sha256(bytes), "wrong size or hash");
            return Ok(());
        }
    }
}

async fn list(helper: &Arc<Helper>, path: &str, pattern: Option<&str>, recursive: bool) -> Result<Vec<String>> {
    let op = Op::FileList { path: path.into(), pattern: pattern.map(Into::into), recursive, max: 1000 };
    let entries: Vec<FileEntry> = helper.ask(op).await?;
    Ok(entries.into_iter().map(|e| e.path.trim_start_matches(path).trim_start_matches('\\').to_owned()).collect())
}

async fn launch(helper: &Arc<Helper>, program: &str, args: &[&str], limited: bool, wait: u64) -> Result<Launched> {
    let args = args.iter().map(|a| (*a).to_owned()).collect();
    let env = BTreeMap::from([("QEMU_MCP_TEST".to_owned(), "from launch".to_owned())]);
    let op = Op::Launch { program: program.into(), args, cwd: None, env, limited, window_wait_ms: wait };
    helper.ask(op).await
}

async fn windows(helper: &Arc<Helper>) -> Result<Vec<Window>> {
    helper.ask(Op::Windows).await
}

async fn window(helper: &Arc<Helper>, title: &str) -> Result<Option<Window>> {
    Ok(windows(helper).await?.into_iter().find(|w| w.title.starts_with(title)))
}

/// Waits until a window looks as it should.
async fn window_until(helper: &Arc<Helper>, title: &str, is_right: impl Fn(Option<&Window>) -> bool) -> Result<()> {
    let begin = Instant::now();
    loop {
        let now = window(helper, title).await?;
        if is_right(now.as_ref()) {
            return Ok(());
        }
        ensure!(begin.elapsed() < Duration::from_secs(5), "the window is {now:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn act(helper: &Arc<Helper>, hwnd: i64, act: WindowAct) -> Result<()> {
    let begin = Instant::now();
    helper.ask::<()>(Op::WindowAct { hwnd, act: act.clone() }).await?;
    ensure!(begin.elapsed() < Duration::from_secs(3), "{act:?} took {:?}", begin.elapsed());
    Ok(())
}

// -------------------------------------------------------------------- the tests

async fn info(desk: &Desk) -> Result<()> {
    let helper = desk.connect().await?;
    let info: Info = helper.ask(Op::Info).await?;
    println!("  {info:?}");
    ensure!(info.version == qemu_mcp_proto::VERSION && info.screen == (1280, 720));
    ensure!(info.sha256 == sha256(&std::fs::read(desk.disk(&helper_path()))?), "the hash is not the one of the file");
    let (wall, begin) = (SystemTime::now(), Instant::now());
    let wrong = info.unix_ms + 3_600_000;
    println!("  clock: {}", error(helper.ask::<()>(Op::SetClock { unix_ms: wrong }).await)?);
    let drift = wall.elapsed()?.abs_diff(begin.elapsed());
    ensure!(drift < Duration::from_secs(1), "the clock of this computer has changed");
    error(helper.ask::<()>(Op::SetClock { unix_ms: i64::MAX }).await)?;
    Ok(())
}

async fn jobs(desk: &Desk) -> Result<()> {
    let helper = desk.connect().await?;
    ensure!(run(&helper, cmd("echo hello")).await? == (0, "hello\n".into()));
    // cmd of Wine only knows the old code page, so nothing but ASCII here.
    let (code, text) = run(&helper, cmd("echo first\necho second\nexit /b 3")).await?;
    ensure!(code == 3 && text == "first\nsecond\n", "{code} {text}");
    let odd = [
        "",
        "a b",
        "quo\"te",
        "a \"b & c\" d",
        "a&b|c<d>e",
        "%PATH%",
        "100%",
        r"C:\dir with space\",
        r"back\\slash\",
        "\\\"",
        "ümläut",
        "日本語 🎉",
        "a^b",
        "(x)",
        "it's",
        "tab\there",
        "--x=\"y z\"",
        "a,b;c=d",
        "!x!",
    ];
    let expected: String = odd.iter().map(|a| format!("[{a}]\n")).collect();
    for limited in [false, true] {
        let mut args = vec!["args"];
        args.extend(odd);
        let mut command = program(&args);
        command.limited = limited;
        command.cwd = Some(r"C:\windows".into());
        command.env = BTreeMap::from([("QEMU_MCP_TEST".into(), "ä & \"b\" %c%".into())]);
        let (code, text) = run(&helper, command).await?;
        ensure!(code == 0 && text.ends_with(&expected), "limited {limited}: {text}");
        ensure!(text.starts_with("cwd=C:\\windows\nvariable=ä & \"b\" %c%\n"), "limited {limited}: {text}");
        let mut command = program(&["exit", "-5"]);
        command.limited = limited;
        ensure!(run(&helper, command).await?.0 == -5, "limited {limited}");
        let mut command = program(&[]);
        (command.limited, command.env) = (limited, BTreeMap::from([("A=B".into(), "c".into())]));
        println!("  limited {limited}: {}", error(start(&helper, command).await)?);
        let mut command = cmd("cd\necho %0");
        (command.limited, command.cwd) = (limited, Some(r"C:\test".into()));
        let (code, text) = run(&helper, command).await?;
        ensure!(code == 0 && text.to_lowercase().starts_with("c:\\test\n"), "limited {limited}: {text}");
        for (name, folder) in [("no-such-program", None), (PROGRAM, Some(r"C:\no\such"))] {
            let mut command = program(&[]);
            (command.command, command.limited, command.cwd) = (name.into(), limited, folder.map(Into::into));
            println!("  limited {limited}: {}", error(start(&helper, command).await)?);
        }
    }
    // A name without its ending: npx is a script for other systems, and npx.cmd that for Windows.
    std::fs::write(desk.disk(r"C:\windows\tool"), "#!/bin/sh\n")?;
    std::fs::write(desk.disk(r"C:\windows\tool.cmd"), "@echo tool %1\r\n")?;
    std::fs::create_dir_all(desk.disk(r"C:\test\here\bin"))?;
    std::fs::copy(desk.disk(PROGRAM), desk.disk(r"C:\test\here\bin\local.exe"))?;
    for limited in [false, true] {
        let mut command = program(&["a b"]);
        (command.command, command.limited) = ("tool".into(), limited);
        let tool = run(&helper, command).await?;
        ensure!(tool.0 == 0 && tool.1.starts_with("tool"), "{tool:?}");
        // From the folder of the command, like a shell does it.
        for (folder, name) in [(r"C:\test\here", r".\bin\local"), (r"C:\test\here\bin", "local.exe")] {
            let mut command = program(&["exit", "3"]);
            (command.command, command.limited, command.cwd) = (name.into(), limited, Some(folder.into()));
            ensure!(run(&helper, command).await?.0 == 3, "{name}");
        }
        let (_, text) = run(&helper, Command2 { limited, ..program(&["args"]) }).await?;
        ensure!(text.starts_with(r"cwd=C:\users\"), "without a folder: {text}");
    }

    let count = 30_000_000;
    let job = start(&helper, program(&["flood", &count.to_string()])).await?.job;
    let info: JobInfo = helper.ask(Op::JobWait { job, wait_ms: 60_000 }).await?;
    ensure!(!info.running && info.output_bytes == count, "{info:?}");
    let flood = output(&helper, job).await?;
    ensure!(flood.len() == count as usize && flood.iter().enumerate().all(|(i, b)| *b == b'a' + (i % 26) as u8));
    let (rest, _) = bytes_of(&helper, Op::JobOutput { job, offset: count - 5 }).await?;
    ensure!(rest == flood[flood.len() - 5..]);
    println!("  {}", error(helper.ask::<JobInfo>(Op::JobWait { job: 4, wait_ms: 0 }).await)?);
    let all: Vec<JobInfo> = helper.ask(Op::JobList).await?;
    ensure!(all.iter().any(|j| j.job == job) && all.iter().all(|j| !j.running), "{all:?}");
    Ok(())
}

async fn kill(desk: &Desk) -> Result<()> {
    let helper = desk.connect().await?;
    for limited in [false, true] {
        let file = format!(r"C:\test\beat-{limited}");
        let _ = std::fs::remove_file(desk.disk(&file));
        let mut command = program(&["parent", &file]);
        command.limited = limited;
        let job = start(&helper, command).await?.job;
        let size = || std::fs::metadata(desk.disk(&file)).map_or(0, |m| m.len());
        until("the child", 10, || Ok((size() > 3).then_some(())))?;
        let begin = Instant::now();
        let info: JobInfo = helper.ask(Op::JobWait { job, wait_ms: 700 }).await?;
        ensure!(info.running && (650..1500).contains(&(begin.elapsed().as_millis() as u64)), "{:?}", begin.elapsed());
        helper.ask::<()>(Op::JobKill { job }).await?;
        let info: JobInfo = helper.ask(Op::JobWait { job, wait_ms: 0 }).await?;
        ensure!(info.exit_code == Some(1), "{info:?}");
        ensure!(output(&helper, job).await?.starts_with(b"started"));
        let before = size();
        tokio::time::sleep(Duration::from_millis(500)).await;
        ensure!(size() == before, "limited {limited}: the child lives on");
        // Ending it twice is no mistake.
        helper.ask::<()>(Op::JobKill { job }).await?;
    }
    Ok(())
}

async fn launching(desk: &Desk) -> Result<()> {
    let helper = desk.connect().await?;
    for limited in [false, true] {
        let title = format!("Launched {limited} ä");
        let started = launch(&helper, PROGRAM, &["window", &title, r"C:\test\typed"], limited, 15_000).await?;
        println!("  {started:?}");
        let window = started.window.context("no window")?;
        ensure!(window.title == title && window.pid == started.pid && started.exit_code.is_none());
        ensure!(window.focused, "the new window is not in front");
        act(&helper, window.hwnd, WindowAct::Close).await?;
        window_until(&helper, &title, |w| w.is_none()).await?;

        let started = launch(&helper, PROGRAM, &["exit", "5"], limited, 15_000).await?;
        ensure!(started.window.is_none() && started.exit_code == Some(5), "{started:?}");
        println!("  {}", error(launch(&helper, r"C:\no\such.exe", &[], limited, 1000).await)?);
        let _ = std::fs::remove_file(desk.disk(r"C:\test\env"));
        launch(&helper, "cmd.exe", &["/c", r"echo %QEMU_MCP_TEST%>C:\test\env"], limited, 2000).await?;
        let text = std::fs::read_to_string(desk.disk(r"C:\test\env"))?;
        ensure!(text.trim() == "from launch", "{text}");

        std::fs::write(desk.disk(r"C:\test\a document.txt"), "hello")?;
        let started = launch(&helper, r"C:\test\a document.txt", &[], limited, 15_000).await?;
        let window = started.window.context("no window for the document")?;
        ensure!(window.title.contains("a document"), "{window:?}");
        act(&helper, window.hwnd, WindowAct::Close).await?;
        window_until(&helper, "a document", |w| w.is_none()).await?;
    }
    // A program that only runs once shows a document in the window that it has.
    let show = async |title: &str| {
        let started = launch(&helper, SILENT, &["window", title, r"C:\test\typed"], false, 15_000).await?;
        started.window.context("no window")
    };
    let (first, other) = (show("The first").await?, show("Another").await?);
    let mut title = "The first".to_owned();
    for (limited, new_title) in [(false, "letter.txt - The first"), (true, "list.txt - The first")] {
        let begin = Instant::now();
        let started = launch(&helper, SILENT, &["hand", &title, new_title], limited, 15_000).await?;
        println!("  handed over after {:?}: {started:?}", begin.elapsed());
        let window = started.window.context("no window")?;
        ensure!(window.hwnd == first.hwnd && window.title == new_title && window.focused, "{window:?}");
        ensure!(begin.elapsed() < Duration::from_secs(5), "it took {:?}", begin.elapsed());
        title = new_title.to_owned();
    }
    for window in [first, other] {
        act(&helper, window.hwnd, WindowAct::Close).await?;
    }
    window_until(&helper, &title, |w| w.is_none()).await?;

    // While a program hangs in front of all others.
    let hanging = launch(&helper, PROGRAM, &["hang", "Hanging"], false, 15_000).await?;
    let title = "Odd \"quo te\" & %PATH% ^(x) \\\"日本\" \\";
    for limited in [false, true] {
        let begin = Instant::now();
        let started = launch(&helper, PROGRAM, &["window", title, r"C:\test\typed"], limited, 15_000).await?;
        println!("  beside a hanging one after {:?}: {started:?}", begin.elapsed());
        let window = started.window.context("no window")?;
        ensure!(window.title == title && window.focused, "{window:?}");
        ensure!(begin.elapsed() < Duration::from_secs(8), "it took {:?}", begin.elapsed());
        act(&helper, window.hwnd, WindowAct::Close).await?;
        window_until(&helper, "Odd", |w| w.is_none()).await?;
    }
    let end = cmd(&format!("taskkill /f /pid {}", hanging.pid));
    ensure!(run(&helper, end).await?.0 == 0, "taskkill");
    let begin = Instant::now();
    let started = launch(&helper, PROGRAM, &["window", "Not waited for", r"C:\test\typed"], false, 0).await?;
    ensure!(started.pid != 0 && begin.elapsed() < Duration::from_secs(3), "{started:?} {:?}", begin.elapsed());
    window_until(&helper, "Not waited for", |w| w.is_some()).await?;
    act(&helper, window(&helper, "Not waited for").await?.context("gone")?.hwnd, WindowAct::Close).await?;
    window_until(&helper, "Not waited for", |w| w.is_none()).await
}

async fn window_actions(desk: &Desk) -> Result<()> {
    let helper = desk.connect().await?;
    let first = launch(&helper, PROGRAM, &["window", "First", r"C:\test\typed"], false, 15_000).await?;
    let second = launch(&helper, PROGRAM, &["window", "Second", r"C:\test\typed"], false, 15_000).await?;
    let (first, second) = (first.window.context("first")?.hwnd, second.window.context("second")?.hwnd);
    for hwnd in [first, second, first] {
        act(&helper, hwnd, WindowAct::Focus).await?;
        let all = windows(&helper).await?;
        ensure!(all[0].hwnd == hwnd && all[0].focused, "{all:?}");
    }
    let to = Rect { x: 40, y: 60, w: 400, h: 300 };
    for before in [WindowAct::Maximize, WindowAct::Minimize] {
        act(&helper, first, before).await?;
        window_until(&helper, "First", |w| w.is_some_and(|w| w.minimized || w.rect.w >= 1280)).await?;
        act(&helper, first, WindowAct::Move(to)).await?;
        window_until(&helper, "First", |w| w.is_some_and(|w| w.rect == to && !w.minimized)).await?;
    }
    act(&helper, first, WindowAct::Minimize).await?;
    window_until(&helper, "First", |w| w.is_some_and(|w| w.minimized)).await?;
    act(&helper, first, WindowAct::Focus).await?;
    window_until(&helper, "First", |w| w.is_some_and(|w| w.focused && !w.minimized && w.rect == to)).await?;
    for (hwnd, title) in [(first, "First"), (second, "Second")] {
        act(&helper, hwnd, WindowAct::Close).await?;
        window_until(&helper, title, |w| w.is_none()).await?;
    }
    println!("  {}", error(helper.ask::<()>(Op::WindowAct { hwnd: first, act: WindowAct::Focus }).await)?);

    // A program that hangs must not hold up the helper.
    let job = start(&helper, program(&["hang", "Hanging"])).await?.job;
    window_until(&helper, "Hanging", |w| w.is_some()).await?;
    let hwnd = window(&helper, "Hanging").await?.context("gone")?.hwnd;
    for what in [WindowAct::Maximize, WindowAct::Move(to), WindowAct::Minimize, WindowAct::Restore, WindowAct::Close] {
        act(&helper, hwnd, what).await?;
    }
    let begin = Instant::now();
    let tree = helper.ask::<Tree>(Op::UiTree { hwnd, depth: 3, filter: None, max: 10 }).await;
    println!("  tree of a hanging window after {:?}: {tree:?}", begin.elapsed());
    helper.ask::<()>(Op::JobKill { job }).await
}

async fn ui(desk: &Desk) -> Result<()> {
    let helper = desk.connect().await?;
    let started = launch(&helper, PROGRAM, &["window", "Controls", r"C:\test\typed"], false, 15_000).await?;
    let hwnd = started.window.context("no window")?.hwnd;
    let tree: Tree = helper.ask(Op::UiTree { hwnd: 0, depth: 12, filter: None, max: 150 }).await?;
    println!("  {} controls: {:?}", tree.nodes.len(), tree.nodes);
    ensure!(tree.nodes.first().is_some_and(|n| n.name == "Controls"), "{tree:?}");
    let reference = tree.nodes[0].reference.clone();
    let press = |reference: &str, act| Op::UiAct { reference: reference.into(), act, value: Some("x".into()) };
    for act in [UiAct::Invoke, UiAct::SetValue, UiAct::Toggle, UiAct::Select, UiAct::Expand, UiAct::ScrollIntoView] {
        let answer = helper.ask::<Acted>(press(&reference, act)).await;
        println!("  {act:?}: {}", answer.map_or_else(|e| format!("{e:#}"), |a| format!("{a:?}")));
    }
    println!("  {}", error(helper.ask::<Acted>(press("@e99999", UiAct::Invoke)).await)?);
    let none: Tree = helper.ask(Op::UiTree { hwnd, depth: 12, filter: Some("no such".into()), max: 150 }).await?;
    ensure!(none.nodes.is_empty());
    let button: Tree = helper.ask(Op::UiTree { hwnd, depth: 12, filter: Some("press ME".into()), max: 150 }).await?;
    if let Some(node) = button.nodes.first() {
        let answer = helper.ask::<Acted>(press(&node.reference, UiAct::Invoke)).await?;
        println!("  {answer:?}");
        window_until(&helper, "Controls pressed 1", |w| w.is_some()).await?;
    }
    act(&helper, hwnd, WindowAct::Close).await?;
    window_until(&helper, "Controls", |w| w.is_none()).await?;
    println!("  {}", error(helper.ask::<Tree>(Op::UiTree { hwnd, depth: 1, filter: None, max: 5 }).await)?);
    println!("  {}", error(helper.ask::<Vec<OcrLine>>(Op::Ocr { area: None }).await)?);
    let nothing = Rect { x: 5000, y: 0, w: 10, h: 10 };
    println!("  {}", error(helper.ask::<Vec<OcrLine>>(Op::Ocr { area: Some(nothing) }).await)?);
    Ok(())
}

async fn typing(desk: &Desk) -> Result<()> {
    let helper = desk.connect().await?;
    helper.ask::<()>(Op::ClipboardSet { text: "from before ä\n2".into() }).await?;
    let text = "Grüße, \"žluťoučký\" kůň!\n@ € ß {[]} 日本 🎉 end";
    for paste in [false, true] {
        let started = launch(&helper, PROGRAM, &["window", "Typing", r"C:\test\typed"], false, 15_000).await?;
        let hwnd = started.window.context("no window")?.hwnd;
        let begin = Instant::now();
        // Wine does not tell what a control holds, so there is nothing to compare.
        let typed: Typed = helper.ask(Op::TypeText { text: text.into(), paste }).await?;
        println!("  paste {paste} after {:?}: {typed:?}", begin.elapsed());
        ensure!(begin.elapsed() < Duration::from_millis(if paste { 1200 } else { 2500 }), "it took too long");
        let typed = || std::fs::read_to_string(desk.disk(r"C:\test\typed")).map(|t| t.replace("\r\n", "\n"));
        let result = until("the typed text", 5, || Ok(typed().ok().filter(|t| t == text)));
        ensure!(result.is_ok(), "typed: {:?}", typed());
        act(&helper, hwnd, WindowAct::Close).await?;
        window_until(&helper, "Typing", |w| w.is_none()).await?;
        std::fs::remove_file(desk.disk(r"C:\test\typed"))?;
        let back: Option<String> = helper.ask(Op::ClipboardGet).await?;
        ensure!(back.as_deref() == Some("from before ä\n2"), "the clipboard holds {back:?}");
    }
    let long = "ž€🎉".repeat(300_000);
    for text in ["one line", "", "Zeilen\nmit 日本 🎉\n", &long] {
        helper.ask::<()>(Op::ClipboardSet { text: text.into() }).await?;
        let back: Option<String> = helper.ask(Op::ClipboardGet).await?;
        ensure!(back.as_deref() == Some(text), "{} characters came back", back.unwrap_or_default().chars().count());
    }
    Ok(())
}

async fn files(desk: &Desk) -> Result<()> {
    let helper = desk.connect().await?;
    let _ = std::fs::remove_dir_all(desk.disk(r"C:\test\files"));
    let big: Vec<u8> = (0..50_000_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
    for (name, bytes) in
        [("new ü\\deep\\empty", &[][..]), ("big.bin", &big), ("big.bin", b"now small"), ("A.LOG", b"1")]
    {
        let path = format!(r"C:\test\files\{name}");
        let begin = Instant::now();
        write(&helper, &path, bytes).await.context(name)?;
        let written = begin.elapsed();
        ensure!(std::fs::read(desk.disk(&path))? == bytes, "{name} differs on the disk");
        let begin = Instant::now();
        ensure!(read(&helper, &path).await? == bytes, "{name} differs");
        println!("  {name}: {} bytes in after {written:?}, out after {:?}", bytes.len(), begin.elapsed());
    }
    let part = Op::FileRead { path: r"C:\test\files\big.bin".into(), offset: 4, max: Some(3) };
    ensure!(bytes_of(&helper, part).await?.0 == b"sma");
    let all = list(&helper, r"C:\test\files", None, true).await?;
    ensure!(all == ["A.LOG", "big.bin", "new ü", r"new ü\deep", r"new ü\deep\empty"], "{all:?}");
    for (pattern, wanted) in [("*.log", 1), ("*.*", 3), ("*", 3), ("b?g.b*", 1), ("*g.bin", 1), ("x*", 0)] {
        let found = list(&helper, r"C:\test\files", Some(pattern), false).await?;
        ensure!(found.len() == wanted, "{pattern}: {found:?}");
    }
    ensure!(list(&helper, "C:", None, false).await?.iter().any(|n| n == "windows"));
    for path in [r"C:\no\such", r"C:\test\files\A.LOG"] {
        println!("  {}", error(list(&helper, path, None, false).await)?);
    }
    println!("  {}", error(read(&helper, r"C:\no\such").await)?);
    println!("  {}", error(read(&helper, r"C:\test").await)?);
    println!("  {}", error(write(&helper, r"C:\test\files", b"x").await)?);
    println!("  {}", error(write(&helper, r"C:\test\files\a?b", b"x").await)?);
    let locked = r"C:\test\files\big.bin";
    let job = start(&helper, program(&["lock", locked, "60000"])).await?.job;
    while output(&helper, job).await?.is_empty() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    println!("  {}", error(read(&helper, locked).await)?);
    println!("  {}", error(write(&helper, locked, b"other").await)?);
    helper.ask::<()>(Op::JobKill { job }).await?;
    ensure!(read(&helper, locked).await? == b"now small");
    let left = list(&helper, r"C:\test", Some("*.part"), true).await?;
    ensure!(left.is_empty(), "{left:?}");
    Ok(())
}

async fn state(desk: &Desk) -> Result<()> {
    let helper = desk.connect().await?;
    write(&helper, r"C:\test\state\file ü.txt", b"12345").await?;
    let long = "x".repeat(1000);
    for (name, value) in [("short", "text"), ("long", long.as_str())] {
        run(&helper, cmd(&format!(r"reg add HKCU\Software\qemu-mcp-test /v {name} /d {value} /f"))).await?;
    }
    let op = Op::State {
        folders: vec![r"C:\test\state".into(), r"C:\no\such".into(), r"C:\windows".into()],
        registry: vec![r"HKCU\Software".into(), r"HKLM\SOFTWARE".into(), r"HKLM\No\Such".into()],
    };
    let begin = Instant::now();
    let (bytes, count) = bytes_of(&helper, op).await?;
    let mut text = String::new();
    flate2::read::MultiGzDecoder::new(bytes.as_slice()).read_to_string(&mut text)?;
    let lines: Vec<StateLine> = text.lines().map(serde_json::from_str).collect::<Result<_, _>>()?;
    println!("  {} lines, {} bytes after {:?}", lines.len(), bytes.len(), begin.elapsed());
    ensure!(count.as_u64() == Some(lines.len() as u64));
    let has_file = |l: &StateLine| matches!(l, StateLine::File(p, 5, _) if p == r"C:\test\state\file ü.txt");
    ensure!(lines.iter().any(has_file));
    let value_of = |name: &str| {
        lines.iter().find_map(|l| match l {
            StateLine::Value(key, n, text) if key.ends_with("qemu-mcp-test") && n == name => Some(text.clone()),
            _ => None,
        })
    };
    ensure!(value_of("short").as_deref() == Some("text"));
    ensure!(value_of("long").is_some_and(|v| v.contains("2002 bytes")), "{:?}", value_of("long"));
    let wrong = Op::State { folders: Vec::new(), registry: vec!["HKXX\\a".into()] };
    println!("  {}", error(bytes_of(&helper, wrong).await)?);
    Ok(())
}

async fn tunnels(desk: &Desk) -> Result<()> {
    let helper = desk.connect().await?;
    let port = TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port();
    let serving = start(&helper, program(&["serve", &port.to_string()])).await?.job;
    until("the server", 10, || Ok(TcpStream::connect(("127.0.0.1", port)).ok()))?;
    let data: Vec<u8> = (0..20_000_000u32).map(|i| (i.wrapping_mul(40_503) >> 13) as u8).collect();
    for size in [0, 1, 100_000, data.len()] {
        let begin = Instant::now();
        let mut exchange = helper.open(Op::TcpOpen { port }).await?;
        // The answers arrive while this still sends.
        exchange.send(&data[..size]).await?;
        exchange.finish_sending().await?;
        let mut back = Vec::new();
        while let Event::Bytes(bytes) = exchange.next().await? {
            back.extend(bytes);
        }
        ensure!(back.len() == size + 3 && back[..size] == data[..size] && back.ends_with(b"bye"), "{size} bytes");
        println!("  {size} bytes there and back after {:?}", begin.elapsed());
    }
    helper.ask::<()>(Op::JobKill { job: serving }).await?;
    println!("  {}", error(bytes_of(&helper, Op::TcpOpen { port: 9 }).await)?);

    // A program that never reads: the host gives up, and everything else goes on.
    let deaf = start(&helper, program(&["deaf", &port.to_string()])).await?.job;
    until("the deaf server", 10, || Ok(TcpStream::connect(("127.0.0.1", port)).ok()))?;
    let exchange = helper.open(Op::TcpOpen { port }).await?;
    exchange.send(&data).await?;
    ensure!(run(&helper, cmd("echo still here")).await?.1 == "still here\n");
    drop(exchange);
    helper.ask::<()>(Op::JobKill { job: deaf }).await?;

    let echo = Op::PipeOpen { program: PROGRAM.into(), args: vec!["echo".into()], cwd: None };
    let mut exchange = helper.open(echo.clone()).await?;
    exchange.send(&data).await?;
    exchange.finish_sending().await?;
    let mut back = Vec::new();
    let code = loop {
        match exchange.next().await? {
            Event::Bytes(bytes) => back.extend(bytes),
            Event::End => {}
            Event::Done(code) => break code,
        }
    };
    let end = format!("end after {}", data.len());
    ensure!(back.starts_with(&data) && back.ends_with(end.as_bytes()), "{} bytes came back", back.len());
    ensure!(code == 7, "{code}");
    let missing = Op::PipeOpen { program: "no-such-program".into(), args: Vec::new(), cwd: None };
    println!("  {}", error(bytes_of(&helper, missing).await)?);

    // Cancelling ends the program and what it has started.
    let file = r"C:\test\beat-pipe";
    let _ = std::fs::remove_file(desk.disk(file));
    let args = vec!["parent".into(), file.into()];
    let exchange = helper.open(Op::PipeOpen { program: PROGRAM.into(), args, cwd: None }).await?;
    let size = || std::fs::metadata(desk.disk(file)).map_or(0, |m| m.len());
    until("the child", 10, || Ok((size() > 3).then_some(())))?;
    drop(exchange);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let before = size();
    tokio::time::sleep(Duration::from_millis(500)).await;
    ensure!(size() == before, "the child lives on");
    Ok(())
}

async fn many_at_once(desk: &Desk) -> Result<()> {
    let helper = desk.connect().await?;
    let begin = Instant::now();
    let mut tasks = tokio::task::JoinSet::new();
    for i in 0..40u32 {
        let helper = helper.clone();
        tasks.spawn(async move {
            let bytes: Vec<u8> = (0..1_000_000 + i).map(|n| (n * (i + 3)) as u8).collect();
            let path = format!(r"C:\test\many\{i}");
            write(&helper, &path, &bytes).await?;
            ensure!(read(&helper, &path).await? == bytes, "{path} differs");
            let mut command = program(&["args", &format!("number {i}")]);
            command.limited = i % 4 == 0;
            let (code, text) = run(&helper, command).await?;
            ensure!(code == 0 && text.contains(&format!("[number {i}]")), "{i}: {text}");
            Ok(())
        });
    }
    while let Some(result) = tasks.join_next().await {
        result??;
    }
    println!("  40 files and jobs after {:?}", begin.elapsed());
    let begin = Instant::now();
    for _ in 0..500 {
        let _: Info = helper.ask(Op::Info).await?;
    }
    println!("  500 questions after {:?}", begin.elapsed());
    Ok(())
}

/// Big transfers must not hold up small questions.
async fn mixed(desk: &Desk) -> Result<()> {
    let helper = desk.connect().await?;
    let big = r"C:\test\mixed";
    let bytes = vec![7; 100_000_000];
    write(&helper, big, &bytes).await?;
    let port = TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port();
    let serving = start(&helper, program(&["serve", &port.to_string()])).await?.job;
    until("the server", 10, || Ok(TcpStream::connect(("127.0.0.1", port)).ok()))?;
    let mut transfers = tokio::task::JoinSet::new();
    for i in 0..4 {
        let helper = helper.clone();
        transfers.spawn(async move {
            match i {
                0 | 1 => read(&helper, big).await.map(|b| b.len()),
                2 => write(&helper, r"C:\test\mixed.copy", &vec![8; 100_000_000]).await.map(|()| 0),
                _ => {
                    let mut exchange = helper.open(Op::TcpOpen { port }).await?;
                    exchange.send(&vec![9; 100_000_000]).await?;
                    exchange.finish_sending().await?;
                    let mut size = 0;
                    while let Event::Bytes(bytes) = exchange.next().await? {
                        size += bytes.len();
                    }
                    Ok(size)
                }
            }
        });
    }
    let (mut slowest, mut count) = (Duration::ZERO, 0u32);
    let begin = Instant::now();
    while !transfers.is_empty() {
        let asked = Instant::now();
        let _: Info = helper.ask(Op::Info).await?;
        slowest = slowest.max(asked.elapsed());
        count += 1;
        while let Some(done) = transfers.try_join_next() {
            println!("  a transfer of {} bytes is done after {:?}", done??, begin.elapsed());
        }
    }
    println!("  {count} questions meanwhile, {:?} on average, {slowest:?} at most", begin.elapsed() / count);
    ensure!(slowest < Duration::from_secs(3), "a question had to wait too long");
    helper.ask::<()>(Op::JobKill { job: serving }).await
}

/// A host that takes its time must still get everything.
async fn slow_host(desk: &Desk) -> Result<()> {
    struct Slow(TcpStream, u32);
    impl Read for Slow {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            self.1 += 1;
            // Longer than the helper would wait for a host that is not there.
            std::thread::sleep(Duration::from_millis(if self.1 == 10 { 4000 } else { 3 }));
            let most = buffer.len().min(20_000);
            self.0.read(&mut buffer[..most])
        }
    }
    let stream = desk.channel()?;
    let (writer, closing) = (stream.try_clone()?, stream.try_clone()?);
    let close = Box::new(move || drop(closing.shutdown(Shutdown::Both)));
    let io = ChannelIo { reader: Box::new(Slow(stream, 0)), writer: Box::new(writer), close };
    let helper = Helper::connect(io, Duration::from_secs(15)).await?;
    let bytes: Vec<u8> = (0..20_000_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
    write(&helper, r"C:\test\slow", &bytes).await?;
    ensure!(read(&helper, r"C:\test\slow").await? == bytes, "it differs");
    Ok(())
}

/// Memory and threads of the helper after many requests.
async fn soak(desk: &Desk) -> Result<()> {
    let size = || -> Result<(u64, u64)> {
        let pid = *desk.helper_pids()?.first().context("the helper does not run")?;
        let status = std::fs::read_to_string(format!("/proc/{pid}/status"))?;
        let number = |name: &str| {
            let line = status.lines().find_map(|l| l.strip_prefix(name));
            line.and_then(|l| l.split_whitespace().next()?.parse().ok()).unwrap_or(0)
        };
        Ok((number("RssAnon:"), number("Threads:")))
    };
    let rounds: u32 = std::env::var("QEMU_MCP_ROUNDS").ok().and_then(|r| r.parse().ok()).unwrap_or(3);
    let mut first = None;
    for round in 0..rounds {
        for _ in 0..20 {
            let helper = desk.connect().await?;
            let mut tasks = tokio::task::JoinSet::new();
            for i in 0..12u32 {
                let helper = helper.clone();
                tasks.spawn(async move {
                    let path = format!(r"C:\test\soak\{i}");
                    match i % 6 {
                        0 => write(&helper, &path, &vec![i as u8; 300_000]).await,
                        1 => helper.ask::<()>(Op::ClipboardSet { text: "text ä".into() }).await,
                        2 => windows(&helper).await.map(drop),
                        3 => list(&helper, r"C:\windows\system32", Some("*.exe"), false).await.map(drop),
                        4 => run(&helper, program(&["exit", "0"])).await.map(drop),
                        // Is still at work when the host leaves.
                        _ => {
                            let op = Op::State { folders: vec![r"C:\windows".into()], registry: Vec::new() };
                            helper.open(op).await?.next().await.map(drop)
                        }
                    }
                });
            }
            while let Some(result) = tasks.join_next().await {
                result??;
            }
        }
        let (memory, threads) = size()?;
        println!("  round {round}: {memory} KB of memory, {threads} threads");
        let (before, _) = *first.get_or_insert((memory, threads));
        ensure!(memory < before + 40_000 && threads < 60, "the helper grows");
    }
    Ok(())
}

async fn cancelling(desk: &Desk) -> Result<()> {
    let helper = desk.connect().await?;
    write(&helper, r"C:\test\cancel\big", &vec![1; 40_000_000]).await?;
    let mut exchange = helper.open(Op::FileRead { path: r"C:\test\cancel\big".into(), offset: 0, max: None }).await?;
    ensure!(matches!(exchange.next().await?, Event::Bytes(_)));
    drop(exchange);
    let writing = helper.open(Op::FileWrite { path: r"C:\test\cancel\half".into() }).await?;
    writing.send(&[2; 3_000_000]).await?;
    until("the half file", 5, || Ok(desk.disk(r"C:\test\cancel\half.part").exists().then_some(())))?;
    drop(writing);
    let job = start(&helper, program(&["beat", r"C:\test\beat"])).await?.job;
    let waiting = helper.open(Op::JobWait { job, wait_ms: 60_000 }).await?;
    drop(waiting);
    helper.ask::<()>(Op::JobKill { job }).await?;
    until("the end of the half file", 5, || Ok((!desk.disk(r"C:\test\cancel\half.part").exists()).then_some(())))?;
    ensure!(list(&helper, r"C:\test\cancel", None, false).await? == ["big"]);
    Ok(())
}

async fn reconnecting(desk: &Desk) -> Result<()> {
    for round in 0..5 {
        let helper = desk.connect().await?;
        // Leaves with an unfinished file, a tunnel and a big answer on its way.
        let writing = helper.open(Op::FileWrite { path: r"C:\test\left".into() }).await?;
        writing.send(&vec![3; 2_000_000]).await?;
        let state = helper.open(Op::State { folders: vec![r"C:\windows".into()], registry: Vec::new() }).await?;
        let echo = Op::PipeOpen { program: PROGRAM.into(), args: vec!["echo".into()], cwd: None };
        let pipe = helper.open(echo).await?;
        drop((writing, state, pipe, helper));
        let begin = Instant::now();
        let helper = desk.connect().await.with_context(|| format!("round {round}"))?;
        let _: Info = helper.ask(Op::Info).await?;
        println!("  back after {:?}", begin.elapsed());
    }
    // Hosts that die in the middle of a message.
    let half = encode(&Frame::Data { id: 5, end: false, bytes: vec![0; 1_000_000] });
    let mut strange: Vec<Vec<u8>> = [5, 11, 12, 30, 5000, 900_000].map(|n| half[..n].to_vec()).into();
    strange.push((0..100_000u32).map(|i| (i.wrapping_mul(i) >> 3) as u8).collect());
    strange.push(b"QMf1".repeat(5000));
    strange.push([&b"QMf1"[..], &9u32.to_le_bytes(), &0u32.to_le_bytes(), b"{\"t\":1}  "].concat());
    for (index, bytes) in strange.iter().enumerate() {
        let mut stream = desk.channel()?;
        stream.write_all(bytes)?;
        if index % 2 == 0 {
            // It really leaves; otherwise the same host goes on.
            stream.shutdown(Shutdown::Both)?;
            stream = desk.channel()?;
        }
        let helper = connect(stream).await.with_context(|| format!("after strange bytes {index}"))?;
        let _: Info = helper.ask(Op::Info).await?;
    }
    Ok(())
}

async fn update(desk: &Desk) -> Result<()> {
    let program = std::fs::read(desk.disk(&helper_path()))?;
    let send = async |bytes: &[u8], sha256: String| -> Result<()> {
        let helper = desk.connect().await?;
        let mut exchange = helper.open(Op::Update { sha256 }).await?;
        exchange.send(bytes).await?;
        exchange.finish_sending().await?;
        while !matches!(exchange.next().await?, Event::Done(_)) {}
        Ok(())
    };
    println!("  {}", error(send(&program, "0".repeat(64)).await)?);
    // One that Windows cannot start, and one that ends at once: the old helper has to stay.
    for broken in [b"this is no program".to_vec(), std::fs::read(desk.disk(PROGRAM))?] {
        send(&broken, sha256(&broken)).await?;
        let begin = Instant::now();
        while std::fs::read(desk.disk(&helper_path())).is_ok_and(|now| now == broken) {
            ensure!(begin.elapsed() < Duration::from_secs(10), "the broken helper is still there");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let info: Info = desk.connect().await?.ask(Op::Info).await?;
        ensure!(info.sha256 == sha256(&program), "the broken helper runs?");
        ensure!(std::fs::read(desk.disk(&helper_path()))? == program, "the old helper is not back");
    }
    // The Task Scheduler of Wine starts nothing, so the new helper has to go on by itself.
    // One that does its work is played by the test program.
    let (scheduler, original) = (desk.disk(r"C:\windows\system32\schtasks.exe"), desk.disk(r"C:\test\schtasks.exe"));
    if !original.exists() {
        std::fs::copy(&scheduler, &original)?;
    }
    for (round, runs_tasks) in [(1, false), (2, true)] {
        std::fs::remove_file(&scheduler)?;
        std::fs::copy(if runs_tasks { desk.disk(SILENT) } else { original.clone() }, &scheduler)?;
        let newer = [program.as_slice(), &[round; 10]].concat();
        send(&newer, sha256(&newer)).await?;
        let begin = Instant::now();
        let helper = loop {
            let helper = desk.connect().await;
            if let Ok(helper) = helper
                && helper.ask::<Info>(Op::Info).await.is_ok_and(|info| info.sha256 == sha256(&newer))
            {
                break helper;
            }
            ensure!(begin.elapsed() < Duration::from_secs(15), "the new helper does not answer");
            tokio::time::sleep(Duration::from_millis(200)).await;
        };
        let (_, started_by) = run(&helper, cmd("@echo [%QEMU_MCP_STARTED_BY%]")).await?;
        println!("  the new one answers after {:?}, started by {started_by:?}", begin.elapsed());
        ensure!(started_by.trim() == if runs_tasks { "[task]" } else { "[]" }, "the wrong one answers");
        until("the end of the others", 5, || Ok((desk.helper_pids()?.len() == 1).then_some(())))?;
    }
    std::fs::copy(&original, &scheduler)?;
    let helper = desk.connect().await?;
    let begin = Instant::now();
    while list(&helper, GUEST_DIR, Some("*.exe"), false).await? != ["qemu-mcp-guest.exe"] {
        ensure!(begin.elapsed() < Duration::from_secs(10), "old programs are left");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Wine, gamescope and `make guest-test`"]
async fn the_helper_under_wine() {
    let desk = Desk::start().unwrap();
    let mut bridge = desk.start_bridge().unwrap();
    let mut helper = desk.start_helper().unwrap();
    // For work on one of them: QEMU_MCP_ONLY=jobs,kill
    let only = std::env::var("QEMU_MCP_ONLY").unwrap_or_default();
    let mut failed = Vec::new();
    macro_rules! check {
        ($name:ident) => {
            // Wine only starts its desktop when a program asks for the screen, as `info` does.
            if only.is_empty() || stringify!($name) == "info" || only.split(',').any(|n| n == stringify!($name)) {
                println!("{}", stringify!($name));
                let begin = Instant::now();
                let result = match tokio::time::timeout(Duration::from_secs(120), $name(&desk)).await {
                    Ok(result) => result,
                    Err(_) => Err(anyhow::anyhow!("it hangs")),
                };
                match result {
                    Ok(()) => println!("  ok after {:?}", begin.elapsed()),
                    Err(e) => {
                        println!("  FAILED: {e:#}");
                        failed.push(stringify!($name));
                    }
                }
            }
        };
    }
    check!(info);
    check!(jobs);
    check!(kill);
    check!(launching);
    check!(window_actions);
    check!(ui);
    check!(typing);
    check!(files);
    check!(state);
    check!(tunnels);
    check!(many_at_once);
    check!(mixed);
    check!(slow_host);
    check!(soak);
    check!(cancelling);
    check!(reconnecting);
    if only.is_empty() || only.split(',').any(|n| n == "port") {
        // The port goes and comes back, as when Windows sleeps.
        let _ = bridge.kill();
        let _ = bridge.wait();
        bridge = desk.start_bridge().unwrap();
        check!(info);
    }
    check!(update);
    drop(desk);
    let _ = (bridge.wait(), helper.kill(), helper.wait());
    assert!(failed.is_empty(), "failed: {failed:?}");
}

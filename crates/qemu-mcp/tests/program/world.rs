use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout};

/// The domain `test` lives in the daemon and runs already when the daemon meets it, as if
/// the user had started it.
pub const CONFIG: &str = "
[defaults]
min_free_ram_gb = 0

[vm.test]
uri = \"test:///default\"
os = \"other\"
";

const LIMIT: Duration = Duration::from_secs(40);

/// Folders, a config and a daemon that no other test meets, nor the user's own daemon.
pub struct World {
    pub dir: PathBuf,
}

pub struct Output {
    pub code: i32,
    pub out: String,
    pub err: String,
}

impl World {
    pub fn new(config: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        // A short name, because the path of a socket has room for 107 bytes.
        let name = format!("qm{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let world = Self { dir: std::env::temp_dir().join(name) };
        for folder in ["bin", "run", "home"] {
            fs::create_dir_all(world.dir.join(folder)).unwrap();
        }
        fs::set_permissions(world.dir.join("run"), fs::Permissions::from_mode(0o700)).unwrap();
        world.configure(config);
        // The daemon must not become a unit of the user who runs the tests.
        world.script("systemd-run", "exit 1");
        world.script("systemctl", "echo running");
        world
    }

    /// `WORLD` in the config stands for the folder of this world.
    pub fn configure(&self, config: &str) {
        let config = config.replace("WORLD", self.dir.to_str().unwrap());
        fs::write(self.dir.join("config.toml"), config).unwrap();
    }

    /// Puts a program first in the search path.
    pub fn script(&self, name: &str, body: &str) {
        let path = self.dir.join("bin").join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    pub fn environment(&self) -> Vec<(&'static str, OsString)> {
        let mut path = self.dir.join("bin").into_os_string();
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());
        let home = self.dir.join("home");
        vec![
            ("PATH", path),
            ("HOME", home.clone().into()),
            ("XDG_RUNTIME_DIR", self.dir.join("run").into()),
            ("XDG_CONFIG_HOME", home.join("config").into()),
            ("XDG_STATE_HOME", home.join("state").into()),
            ("XDG_DATA_HOME", home.join("data").into()),
            ("QEMU_MCP_CONFIG", self.dir.join("config.toml").into()),
            // Also ends a daemon that a killed test has left.
            ("QEMU_MCP_LINGER", "30".into()),
        ]
    }

    pub fn command(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_qemu-mcp"));
        command.args(arguments).env_clear().envs(self.environment()).current_dir(&self.dir).stdin(Stdio::null());
        command
    }

    pub fn run(&self, arguments: &[&str]) -> Output {
        Self::finish(&mut self.command(arguments))
    }

    pub fn finish(command: &mut Command) -> Output {
        let output = command.output().unwrap();
        Output {
            code: output.status.code().unwrap_or(-1),
            out: String::from_utf8(output.stdout).unwrap(),
            err: String::from_utf8(output.stderr).unwrap(),
        }
    }

    /// Runs a command as a person does who sits at a terminal and types something.
    pub fn at_terminal(&self, arguments: &[&str], typed: &str, more: &[(&str, &str)]) -> Output {
        let (mut screen, mut keyboard) = (0, 0);
        // SAFETY: both numbers are written by the call, and the other arguments are optional.
        let made = unsafe {
            libc::openpty(
                &mut screen,
                &mut keyboard,
                std::ptr::null_mut(),
                std::ptr::null_mut::<libc::termios>(),
                std::ptr::null_mut::<libc::winsize>(),
            )
        };
        assert_eq!(made, 0);
        // SAFETY: nobody else owns the two new descriptors.
        let (screen, keyboard) = unsafe { (OwnedFd::from_raw_fd(screen), OwnedFd::from_raw_fd(keyboard)) };
        let mut command = self.command(arguments);
        command.envs(more.iter().copied()).stdin(keyboard.try_clone().unwrap()).stderr(keyboard).stdout(Stdio::piped());
        let child = command.spawn().unwrap();
        drop(command);
        let mut screen = fs::File::from(screen);
        screen.write_all(typed.as_bytes()).unwrap();
        let reader = std::thread::spawn(move || {
            let mut err = Vec::new();
            // Ends with an error when the other side closes.
            let _ = screen.read_to_end(&mut err);
            String::from_utf8_lossy(&err).into_owned()
        });
        let output = child.wait_with_output().unwrap();
        Output {
            code: output.status.code().unwrap_or(-1),
            out: String::from_utf8(output.stdout).unwrap(),
            err: reader.join().unwrap(),
        }
    }

    /// An MCP server that a client has greeted.
    pub async fn server(&self, session: &str) -> Server {
        let mut server = self.silent_server(session);
        server.initialize("2025-11-25", json!({ "elicitation": {} })).await;
        server
    }

    pub fn silent_server(&self, session: &str) -> Server {
        self.serve(self.command(&["serve"]), session)
    }

    pub fn serve(&self, mut command: Command, session: &str) -> Server {
        command.env("CLAUDE_CODE_SESSION_ID", session).stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = tokio::process::Command::from(command).kill_on_drop(true).spawn().unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        Server {
            stdin: child.stdin.take(),
            child,
            lines,
            next: 1,
            meta: Value::Null,
            notes: Vec::new(),
            answers: VecDeque::new(),
            questions: Vec::new(),
        }
    }

    pub fn runtime(&self) -> PathBuf {
        self.dir.join("run/qemu-mcp")
    }

    pub fn daemon(&self) -> Option<i32> {
        let pid: i32 = fs::read_to_string(self.runtime().join("daemon.lock")).ok()?.trim().parse().ok()?;
        let name = fs::read_to_string(format!("/proc/{pid}/cmdline")).ok()?;
        (name.contains("qemu-mcp") && name.contains("daemon")).then_some(pid)
    }

    pub fn signal(&self, signal: i32) {
        let pid = self.daemon().expect("a daemon");
        // SAFETY: only sends a signal, to a process that this test has started.
        unsafe { libc::kill(pid, signal) };
    }

    /// Lines that hooks have written.
    pub fn trace(&self) -> Vec<String> {
        let text = fs::read_to_string(self.dir.join("trace")).unwrap_or_default();
        text.lines().map(str::to_owned).collect()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        if self.daemon().is_some() {
            self.signal(libc::SIGKILL);
        }
        if std::thread::panicking() {
            let log = fs::read_to_string(self.dir.join("home/state/qemu-mcp/daemon.log")).unwrap_or_default();
            eprintln!("--- log of the daemon\n{log}---");
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

pub fn until(what: &str, is: impl Fn() -> bool) {
    let begin = Instant::now();
    while !is() {
        assert!(begin.elapsed() < LIMIT, "in vain: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// A client of `qemu-mcp serve`.
pub struct Server {
    pub child: Child,
    pub stdin: Option<ChildStdin>,
    lines: Lines<BufReader<ChildStdout>>,
    next: u64,
    /// Goes with every request, for protocols without a greeting.
    pub meta: Value,
    /// Notifications of the server.
    pub notes: Vec<Value>,
    /// What the user answers next, and what they were asked.
    pub answers: VecDeque<Value>,
    pub questions: Vec<String>,
}

pub struct Answer {
    pub text: String,
    pub failed: bool,
    pub images: Vec<String>,
}

impl Server {
    pub async fn initialize(&mut self, version: &str, capabilities: Value) -> Value {
        let client = json!({ "name": "test", "version": "1" });
        let hello = json!({ "protocolVersion": version, "capabilities": capabilities, "clientInfo": client });
        let answer = self.request("initialize", hello).await;
        self.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).await;
        answer
    }

    pub async fn send(&mut self, message: Value) {
        let stdin = self.stdin.as_mut().expect("still open");
        stdin.write_all(format!("{message}\n").as_bytes()).await.unwrap();
        stdin.flush().await.unwrap();
    }

    pub async fn receive(&mut self) -> Option<Value> {
        let line = tokio::time::timeout(LIMIT, self.lines.next_line()).await.expect("an answer in time").unwrap()?;
        Some(serde_json::from_str(&line).unwrap_or_else(|e| panic!("not JSON ({e}): {line}")))
    }

    /// Sends a request without waiting for the answer.
    pub async fn ask(&mut self, method: &str, mut params: Value) -> u64 {
        let id = self.next;
        self.next += 1;
        if !self.meta.is_null() {
            params["_meta"] = self.meta.clone();
        }
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })).await;
        id
    }

    /// Waits for the answer to a request. Plays the user meanwhile.
    pub async fn answer(&mut self, id: u64) -> Value {
        loop {
            let message = self.receive().await.expect("the server is still there");
            if message.get("method").is_none() {
                assert_eq!(message["id"], id, "{message}");
                return message;
            }
            if message["method"] == "elicitation/create" {
                self.questions.push(message["params"]["message"].as_str().unwrap().to_owned());
                let result = self.answers.pop_front().expect("no question to the user");
                self.send(json!({ "jsonrpc": "2.0", "id": message["id"], "result": result })).await;
            } else {
                self.notes.push(message);
            }
        }
    }

    pub async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.ask(method, params).await;
        self.answer(id).await
    }

    pub async fn call(&mut self, tool: &str, arguments: Value) -> Answer {
        let answer = self.request("tools/call", json!({ "name": tool, "arguments": arguments })).await;
        Self::read(&answer)
    }

    pub fn read(answer: &Value) -> Answer {
        let blocks = answer["result"]["content"].as_array().unwrap_or_else(|| panic!("no content: {answer}"));
        let of = |kind: &str, field: &str| -> Vec<String> {
            let blocks = blocks.iter().filter(|b| b["type"] == kind);
            blocks.map(|b| b[field].as_str().unwrap().to_owned()).collect()
        };
        Answer {
            text: of("text", "text").join("\n"),
            failed: answer["result"]["isError"] == true,
            images: of("image", "data"),
        }
    }

    /// Closes standard input, as a client does at the end, and waits for the end of the server.
    pub async fn close(mut self) -> i32 {
        self.stdin = None;
        let status = tokio::time::timeout(LIMIT, self.child.wait()).await.expect("the server ends").unwrap();
        status.code().unwrap_or(-1)
    }
}

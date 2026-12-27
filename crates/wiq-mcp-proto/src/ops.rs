use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Why a request failed, and what to do about it if the helper knows.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Fault {
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Shell {
    #[default]
    Powershell,
    Cmd,
    /// No shell: the first line is the program, `args` are its arguments.
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn center(&self) -> (i32, i32) {
        (self.x + self.w / 2, self.y + self.h / 2)
    }
}

/// What the helper can do. The reply type is named beside each request.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    /// [`Info`]
    Info,
    SetClock {
        unix_ms: i64,
    },
    /// [`JobInfo`]. Output goes into files, so it survives a lost connection.
    JobStart {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        shell: Shell,
        /// With the rights of a normal program instead of an administrator.
        #[serde(default)]
        limited: bool,
        cwd: Option<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
    /// [`JobInfo`]. Returns when the job ends or the time is over.
    JobWait {
        job: u32,
        wait_ms: u64,
    },
    /// `Data` frames from `offset`, then the new offset as a number.
    JobOutput {
        job: u32,
        offset: u64,
    },
    JobKill {
        job: u32,
    },
    /// `Vec<JobInfo>`
    JobList,
    /// [`Launched`]
    Launch {
        program: String,
        #[serde(default)]
        args: Vec<String>,
        cwd: Option<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        limited: bool,
        window_wait_ms: u64,
    },
    /// `Vec<Window>`, front to back.
    Windows,
    WindowAct {
        hwnd: i64,
        act: WindowAct,
    },
    /// [`Tree`]
    UiTree {
        hwnd: i64,
        depth: u32,
        filter: Option<String>,
        max: usize,
    },
    /// [`Acted`]
    UiAct {
        reference: String,
        act: UiAct,
        value: Option<String>,
    },
    /// `Vec<OcrLine>`, in screen pixels.
    Ocr {
        area: Option<Rect>,
    },
    /// [`Typed`]
    TypeText {
        text: String,
        /// Through the clipboard, which gets back what it held.
        #[serde(default)]
        paste: bool,
    },
    ClipboardGet,
    ClipboardSet {
        text: String,
    },
    /// `Data` frames, then [`FileDone`]
    FileRead {
        path: String,
        offset: u64,
        max: Option<u64>,
    },
    /// Followed by `Data` frames until `end`, then [`FileDone`]
    FileWrite {
        path: String,
    },
    /// `Vec<FileEntry>`
    FileList {
        path: String,
        pattern: Option<String>,
        recursive: bool,
        max: usize,
    },
    /// Gzipped lines as `Data` frames, each a [`StateLine`]. Replies with their number.
    State {
        folders: Vec<String>,
        registry: Vec<String>,
    },
    /// A TCP connection to `127.0.0.1:port` in the guest, as `Data` frames both ways.
    TcpOpen {
        port: u16,
    },
    /// A program whose standard input and output are `Data` frames both ways.
    PipeOpen {
        program: String,
        args: Vec<String>,
        cwd: Option<String>,
    },
    /// The new helper as `Data` frames. The helper replaces itself and restarts.
    Update {
        sha256: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Info {
    pub version: String,
    /// Of the running helper, so that the host knows when it has a newer one.
    pub sha256: String,
    pub os: String,
    pub user: String,
    pub elevated: bool,
    pub screen: (i32, i32),
    /// Clock of the guest, to line up its captures with labels made on the host.
    pub unix_ms: i64,
    pub uptime_s: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobInfo {
    pub job: u32,
    pub pid: u32,
    pub command: String,
    pub running: bool,
    pub exit_code: Option<i32>,
    pub seconds: u64,
    pub output_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Launched {
    pub pid: u32,
    pub window: Option<Window>,
    /// Set when the program ended while the helper waited for its window.
    pub exit_code: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Window {
    pub hwnd: i64,
    pub title: String,
    pub class: String,
    pub pid: u32,
    pub process: String,
    pub rect: Rect,
    pub minimized: bool,
    pub focused: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowAct {
    Focus,
    Close,
    Minimize,
    Maximize,
    Restore,
    Move(Rect),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tree {
    pub nodes: Vec<Node>,
    /// The tree had more nodes than asked for.
    pub cut: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Node {
    pub reference: String,
    pub level: u32,
    pub kind: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// `on`, `selected`, `expanded`, `disabled`, `focused`, `offscreen` and so on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub state: Vec<String>,
    /// What `ui_act` can do with it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub can: Vec<String>,
    pub rect: Rect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiAct {
    Invoke,
    SetValue,
    Toggle,
    Select,
    Expand,
    Collapse,
    Focus,
    ScrollIntoView,
    /// Brings its window to the front and the control into view, for a click with the mouse.
    Show,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Acted {
    pub node: Node,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Typed {
    /// The end of what the control holds now, if it can be read and lacks what was typed.
    /// Some programs lose characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub differs: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OcrLine {
    pub text: String,
    pub words: Vec<OcrWord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OcrWord {
    pub text: String,
    pub rect: Rect,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileDone {
    pub size: u64,
    /// Of the bytes that were transferred.
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEntry {
    pub path: String,
    pub dir: bool,
    pub size: u64,
    pub modified_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StateLine {
    /// Path, size, time of the last change in ms.
    File(String, u64, i64),
    /// Key, name of the value, its text (shortened).
    Value(String, String, String),
    /// A key without values.
    Key(String),
}

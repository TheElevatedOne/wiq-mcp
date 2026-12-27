use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{Result, bail};
use qemu_mcp_proto::{Acted, Launched, Node, Op, Rect, Tree, UiAct, Window, WindowAct};
use schemars::JsonSchema;
use serde::Deserialize;

use super::screen::MouseAction;
use super::{Context, count, screen};
use crate::reply::{Reply, from_guest, hinted};
use crate::vm::Vm;

pub async fn windows_of(vm: &Vm) -> Result<Vec<Window>> {
    vm.guest.helper().await?.ask(Op::Windows).await
}

pub fn has_title(window: &Window, title: &str) -> bool {
    window.title.to_lowercase().contains(&title.to_lowercase())
}

/// The front window whose title contains `title`, or that belongs to a program of this name.
pub async fn find_window(vm: &Vm, title: &str) -> Result<Window> {
    let mut windows = windows_of(vm).await?;
    let program = title.to_lowercase();
    let position = windows
        .iter()
        .position(|w| has_title(w, title))
        .or_else(|| {
            windows
                .iter()
                .position(|w| w.process.to_lowercase().trim_end_matches(".exe") == program.trim_end_matches(".exe"))
        })
        .or_else(|| title.parse().ok().and_then(|id: i64| windows.iter().position(|w| w.hwnd == id)));
    match position {
        Some(at) => Ok(windows.swap_remove(at)),
        None => {
            let titles: Vec<&str> = windows.iter().map(|w| w.title.as_str()).collect();
            Err(hinted(format!("no window called \"{title}\""), format!("open windows: {}", titles.join(" | "))))
        }
    }
}

fn line(window: &Window) -> String {
    let r = window.rect;
    let state = match (window.minimized, window.focused) {
        (true, _) => " minimized",
        (_, true) => " focused",
        _ => "",
    };
    format!(
        "{}  \"{}\"  {} (pid {})  {},{} {}x{}{state}",
        window.hwnd, window.title, window.process, window.pid, r.x, r.y, r.w, r.h
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum WindowsAction {
    #[default]
    List,
    Focus,
    Close,
    Minimize,
    Maximize,
    Restore,
    Move,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WindowsArgs {
    vm: Option<String>,
    #[serde(default)]
    action: WindowsAction,
    /// Part of the title, name of the program, or the number from the list.
    window: Option<String>,
    /// For move: [x, y, width, height] in screen pixels.
    rect: Option<[i32; 4]>,
}

pub async fn windows(cx: &Context, args: WindowsArgs) -> Result<Reply> {
    let vm = cx.vm(&args.vm)?;
    let act = match args.action {
        WindowsAction::List => {
            let lines: Vec<String> = windows_of(&vm).await?.iter().map(line).collect();
            let head = format!("{}, front to back:", count(lines.len(), "window"));
            return Ok(Reply::text(head).and_text(from_guest("windows", &lines.join("\n"))));
        }
        WindowsAction::Focus => WindowAct::Focus,
        WindowsAction::Close => WindowAct::Close,
        WindowsAction::Minimize => WindowAct::Minimize,
        WindowsAction::Maximize => WindowAct::Maximize,
        WindowsAction::Restore => WindowAct::Restore,
        WindowsAction::Move => match args.rect {
            Some([x, y, w, h]) => WindowAct::Move(Rect { x, y, w, h }),
            None => bail!("move needs rect"),
        },
    };
    let Some(title) = &args.window else { bail!("name the window") };
    let window = find_window(&vm, title).await?;
    vm.guest.helper().await?.ask::<()>(Op::WindowAct { hwnd: window.hwnd, act }).await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    match windows_of(&vm).await?.iter().find(|w| w.hwnd == window.hwnd) {
        Some(now) => Ok(Reply::text(format!("Done: {}", line(now)))),
        None => Ok(Reply::text(format!("The window \"{}\" is closed.", window.title))),
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TreeArgs {
    vm: Option<String>,
    /// Part of the title, name of the program or number. The front window without it.
    window: Option<String>,
    /// Levels below the window, 12 by default.
    depth: Option<u32>,
    /// Only controls whose name, ID or kind contains this, wherever they are.
    filter: Option<String>,
    /// At most this many controls, 150 by default.
    max: Option<usize>,
}

pub async fn tree(cx: &Context, args: TreeArgs) -> Result<Reply> {
    let vm = cx.vm(&args.vm)?;
    let hwnd = match &args.window {
        Some(title) => find_window(&vm, title).await?.hwnd,
        None => 0,
    };
    let depth = args.depth.unwrap_or(if args.filter.is_some() { 40 } else { 12 });
    let max = args.max.unwrap_or(150).clamp(1, 1000);
    let op = Op::UiTree { hwnd, depth, filter: args.filter.clone(), max };
    let tree: Tree = vm.guest.helper().await?.ask(op).await?;
    if tree.nodes.is_empty() {
        let what =
            args.filter.map_or("The window shows no controls.".into(), |f| format!("No control matches \"{f}\"."));
        return Ok(Reply::text(format!("{what} The program may draw them itself: use screenshot or find_text.")));
    }
    let lines: Vec<String> = tree.nodes.iter().map(node_line).collect();
    let mut head = count(tree.nodes.len(), "control");
    if tree.cut {
        head += ". There are more: use filter, window or a larger max";
    }
    Ok(Reply::text(head).and_text(from_guest("controls", &lines.join("\n"))))
}

fn node_line(node: &Node) -> String {
    let mut line = format!("{}{} {} \"{}\"", "  ".repeat(node.level as usize), node.reference, node.kind, node.name);
    if !node.id.is_empty() {
        line += &format!(" #{}", node.id);
    }
    if let Some(value) = &node.value {
        line += &format!(" = \"{value}\"");
    }
    if !node.state.is_empty() {
        line += &format!(" [{}]", node.state.join(", "));
    }
    if !node.can.is_empty() {
        line += &format!(" ({})", node.can.join(", "));
    }
    line
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum ActAction {
    /// Press it.
    Invoke,
    SetValue,
    Toggle,
    Select,
    Expand,
    Collapse,
    Focus,
    ScrollIntoView,
    /// With the mouse, in its middle. For controls that do not react to invoke or toggle.
    Click,
    DoubleClick,
    RightClick,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ActArgs {
    vm: Option<String>,
    /// Reference from ui_tree, such as "@e12".
    r#ref: String,
    action: ActAction,
    /// For set_value. Numbers work for sliders.
    value: Option<String>,
    /// Return a screenshot once the screen has settled.
    #[serde(default)]
    look: bool,
}

pub async fn act(cx: &Context, args: ActArgs) -> Result<Reply> {
    let vm = cx.vm(&args.vm)?;
    let click = match args.action {
        ActAction::Click => Some(MouseAction::Click),
        ActAction::DoubleClick => Some(MouseAction::Double),
        ActAction::RightClick => Some(MouseAction::Right),
        _ => None,
    };
    let act = match args.action {
        ActAction::Invoke => UiAct::Invoke,
        ActAction::SetValue => UiAct::SetValue,
        ActAction::Toggle => UiAct::Toggle,
        ActAction::Select => UiAct::Select,
        ActAction::Expand => UiAct::Expand,
        ActAction::Collapse => UiAct::Collapse,
        ActAction::Focus => UiAct::Focus,
        ActAction::ScrollIntoView => UiAct::ScrollIntoView,
        ActAction::Click | ActAction::DoubleClick | ActAction::RightClick => UiAct::Show,
    };
    let op = Op::UiAct { reference: args.r#ref, act, value: args.value };
    let acted: Acted = vm.guest.helper().await?.ask(op).await?;
    let mut node = acted.node;
    node.level = 0;
    let done = match click {
        None => "Done. The control now:".to_owned(),
        Some(action) => {
            if node.rect.w <= 0 || node.rect.h <= 0 {
                bail!("the control is not on the screen, so it cannot be clicked");
            }
            let (x, y) = node.rect.center();
            screen::click(&vm, action, x, y).await?;
            format!("{action:?} at {x},{y} (screen pixels) on:")
        }
    };
    let reply = Reply::text(done).and_text(from_guest("control", &node_line(&node)));
    if args.look { screen::look(cx, &vm, reply).await } else { Ok(reply) }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LaunchArgs {
    vm: Option<String>,
    /// Path or name of the program, a document, a shortcut (.lnk) or a URL.
    program: String,
    #[serde(default)]
    args: Vec<String>,
    cwd: Option<String>,
    /// As administrator, so that no admin prompt appears. false starts it like a normal
    /// user would, which some programs need.
    #[serde(default = "yes")]
    elevated: bool,
    /// Open a DevTools port in WebView2 and Electron apps, for the devtools tool.
    devtools_port: Option<u16>,
    /// Seconds to wait for a window, 15 by default.
    wait_s: Option<u64>,
}

fn yes() -> bool {
    true
}

pub async fn launch(cx: &Context, args: LaunchArgs) -> Result<Reply> {
    let vm = cx.vm(&args.vm)?;
    let mut arguments = args.args;
    let mut env = BTreeMap::new();
    if let Some(port) = args.devtools_port {
        let option = format!("--remote-debugging-port={port}");
        env.insert("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS".to_owned(), option.clone());
        arguments.push(option);
    }
    let op = Op::Launch {
        program: args.program.clone(),
        args: arguments,
        cwd: args.cwd,
        env,
        limited: !args.elevated,
        window_wait_ms: args.wait_s.unwrap_or(15).min(120) * 1000,
    };
    let launched: Launched = vm.guest.helper().await?.ask(op).await?;
    let text = match (&launched.window, launched.exit_code) {
        (Some(window), _) => format!("Started. Its window: {}", line(window)),
        (None, Some(code)) => format!(
            "{} ended at once with exit code {code}. It may have passed the work to a program that was already running.",
            args.program
        ),
        (None, None) if launched.pid == 0 => {
            "Started. Windows has passed it to a program that was already running, and no window has changed.".into()
        }
        (None, None) => format!("Started as process {}, but no window has appeared yet.", launched.pid),
    };
    screen::look(cx, &vm, Reply::text(text)).await
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ClipboardArgs {
    vm: Option<String>,
    /// Text to put on the clipboard. Reads the clipboard without it.
    set: Option<String>,
}

pub async fn clipboard(cx: &Context, args: ClipboardArgs) -> Result<Reply> {
    let vm = cx.vm(&args.vm)?;
    let helper = vm.guest.helper().await?;
    match args.set {
        Some(text) => {
            helper.ask::<()>(Op::ClipboardSet { text }).await?;
            Ok(Reply::text("The text is on the guest's clipboard."))
        }
        None => match helper.ask::<Option<String>>(Op::ClipboardGet).await? {
            Some(text) => Ok(Reply::text(from_guest("clipboard", &text))),
            None => Ok(Reply::text("There is no text on the guest's clipboard.")),
        },
    }
}

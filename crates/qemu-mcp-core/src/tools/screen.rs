use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use image::RgbImage;
use qemu_mcp_proto::{FileEntry, OcrLine, Op, Rect, Tree, Typed, Window};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use super::{Context, count, ui};
use crate::backend::{Button, Pointer};
use crate::config::Screen;
use crate::input;
use crate::reply::{Reply, from_guest, hinted};
use crate::screen::{View, changed_area, difference, is_blank, render};
use crate::vm::Vm;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScreenshotArgs {
    /// VM from the config. Only needed if there are several.
    vm: Option<String>,
    /// Part of the screen in screen pixels: [x, y, width, height].
    region: Option<[i32; 4]>,
    /// Only the window whose title contains this.
    window: Option<String>,
    /// Also save the picture on the host, relative to the project.
    save_to: Option<String>,
    /// Answer "unchanged" without a picture if nothing has changed since the last one.
    #[serde(default)]
    if_changed: bool,
}

pub async fn screenshot(cx: &Context, args: ScreenshotArgs) -> Result<Reply> {
    let vm = cx.vm(&args.vm)?;
    let area = match (&args.window, args.region) {
        (Some(title), _) => Some(ui::find_window(&vm, title).await?.rect),
        (None, Some([x, y, w, h])) => Some(Rect { x, y, w, h }),
        (None, None) => None,
    };
    let picture = grab(&vm).await?;
    if args.if_changed {
        let state = vm.state();
        if let Some((view, last)) = state.views.get(&cx.session.id)
            && area.is_none_or(|a| a == view.area)
            && difference(last, &picture) < 0.0005
        {
            // A letter or a tick in a box is as small as a cursor that blinks.
            return Ok(Reply::text(match changed_area(last, &picture) {
                None => "The screen is unchanged.".to_owned(),
                Some(Rect { x, y, w, h }) => format!(
                    "The screen is unchanged, except for a few pixels in the region [{x}, {y}, {w}, {h}]. \
                     Take a screenshot of that region to see them."
                ),
            }));
        }
    }
    let reply = show(cx, &vm, picture.clone(), area)?;
    let Some(path) = args.save_to else { return Ok(reply) };
    let path = cx.writable(&vm, &cx.host_path(&path))?;
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let full = Screen { max_edge: 3000, ..vm.config.screen.clone() };
    std::fs::write(&path, render(&picture, area, &full)?.bytes)?;
    Ok(reply.and_text(format!("Saved as {}", path.display())))
}

pub async fn grab(vm: &Vm) -> Result<RgbImage> {
    vm.ask(|b| b.screenshot()).await
}

/// Puts a picture into the answer and remembers how its pixels lie on the screen.
pub fn show(cx: &Context, vm: &Vm, picture: RgbImage, area: Option<Rect>) -> Result<Reply> {
    let shot = render(&picture, area, &vm.config.screen)?;
    let (w, h) = shot.size;
    let mut text = match area {
        Some(a) => format!("Region {},{} {}x{} of the screen, as a picture of {w}x{h}.", a.x, a.y, a.w, a.h),
        None => format!("Screen {}x{}, as a picture of {w}x{h}.", picture.width(), picture.height()),
    };
    if is_blank(&picture) {
        text += " It is blank: the display may be asleep. Press shift (keyboard keys=shift via=host) and look again.";
    }
    if let Some(log) = vm.log() {
        let extension = if shot.mime == "image/png" { "png" } else { "jpg" };
        let _ = log.keep(&format!("screen.{extension}"), &shot.bytes);
    }
    vm.state().views.insert(cx.session.id.clone(), (shot.view, picture));
    Ok(Reply::text(text).and_image(&shot.bytes, shot.mime))
}

/// Waits until the screen has stopped changing, but not for long: some things always move.
pub async fn settle(vm: &Vm, limit: Duration) -> Result<(RgbImage, bool)> {
    let begin = Instant::now();
    let mut last = grab(vm).await?;
    let mut still_since = Instant::now();
    loop {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let now = grab(vm).await?;
        if difference(&last, &now) > 0.0005 {
            still_since = Instant::now();
        }
        last = now;
        if still_since.elapsed() >= Duration::from_millis(500) {
            return Ok((last, true));
        }
        if begin.elapsed() > limit {
            return Ok((last, false));
        }
    }
}

pub async fn look(cx: &Context, vm: &Vm, reply: Reply) -> Result<Reply> {
    let (picture, _) = settle(vm, Duration::from_secs(4)).await?;
    let mut shown = show(cx, vm, picture, None)?;
    let mut blocks = reply.blocks;
    blocks.append(&mut shown.blocks);
    Ok(Reply { blocks, failed: reply.failed })
}

// -------------------------------------------------------------------- mouse

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum MouseAction {
    Click,
    Double,
    Right,
    Middle,
    Move,
    /// From x, y to to_x, to_y.
    Drag,
    /// At x, y; `amount` notches, positive is down.
    Scroll,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MouseArgs {
    vm: Option<String>,
    action: MouseAction,
    /// Pixels of the last picture.
    x: f64,
    y: f64,
    to_x: Option<f64>,
    to_y: Option<f64>,
    /// Notches for scroll, 3 by default. Negative scrolls up.
    amount: Option<i32>,
    /// Keys held meanwhile, such as "ctrl" or "ctrl+shift".
    hold: Option<String>,
    /// x and y are screen pixels, not pixels of the last picture.
    #[serde(default)]
    screen_pixels: bool,
    /// Return a screenshot once the screen has settled.
    #[serde(default)]
    look: bool,
}

pub async fn mouse(cx: &Context, args: MouseArgs) -> Result<Reply> {
    let vm = cx.vm(&args.vm)?;
    let known = vm.state().views.get(&cx.session.id).map(|(view, _)| *view);
    let view = match known {
        Some(view) if args.screen_pixels => {
            let (w, h) = view.screen;
            View { area: Rect { x: 0, y: 0, w: w as i32, h: h as i32 }, scale: 1.0, screen: view.screen }
        }
        Some(view) => view,
        None => return Err(hinted("there is no picture yet that x and y could refer to", "call screenshot first")),
    };
    let to = |x: f64, y: f64| -> Result<(i32, i32)> {
        let (sx, sy) = view.to_screen(x, y);
        let (w, h) = view.screen;
        if sx < 0 || sy < 0 || sx >= w as i32 || sy >= h as i32 {
            bail!("{x},{y} is outside the last picture");
        }
        Ok((sx, sy))
    };
    let from = to(args.x, args.y)?;
    let end = match (args.to_x, args.to_y) {
        (Some(x), Some(y)) => Some(to(x, y)?),
        _ => None,
    };
    let held = args.hold.as_deref().map(input::parse_chord).transpose()?;
    if let Some(keys) = &held {
        hold_keys(&vm, keys, true).await?;
    }
    let result = move_mouse(&vm, &args, from, end, view.screen).await;
    if let Some(keys) = &held {
        // Give the program time to look at the keys before they go up again.
        tokio::time::sleep(Duration::from_millis(60)).await;
        hold_keys(&vm, keys, false).await?;
    }
    result?;
    let place = end.map_or(String::new(), |(x, y)| format!(" to {x},{y}"));
    let done = format!("{:?} at {},{}{place} (screen pixels).", args.action, from.0, from.1);
    if args.look { look(cx, &vm, Reply::text(done)).await } else { Ok(Reply::text(done)) }
}

/// A click at a place of the screen.
pub async fn click(vm: &Arc<Vm>, action: MouseAction, x: i32, y: i32) -> Result<()> {
    let screen = grab(vm).await?.dimensions();
    if x < 0 || y < 0 || x >= screen.0 as i32 || y >= screen.1 as i32 {
        bail!("{x},{y} is outside of the screen");
    }
    let args = MouseArgs {
        vm: None,
        action,
        x: x.into(),
        y: y.into(),
        to_x: None,
        to_y: None,
        amount: None,
        hold: None,
        screen_pixels: true,
        look: false,
    };
    move_mouse(vm, &args, (x, y), None, screen).await
}

async fn move_mouse(
    vm: &Arc<Vm>,
    args: &MouseArgs,
    from: (i32, i32),
    end: Option<(i32, i32)>,
    screen: (u32, u32),
) -> Result<()> {
    let at =
        move |(x, y): (i32, i32)| Pointer::Move { x: input::absolute(x, screen.0), y: input::absolute(y, screen.1) };
    let send = |events: Vec<Pointer>| vm.ask(move |b| b.pointer(&events));
    let pause = |ms| tokio::time::sleep(Duration::from_millis(ms));
    let press = |button| [Pointer::Button { button, down: true }, Pointer::Button { button, down: false }];
    send(vec![at(from)]).await?;
    pause(40).await;
    let (button, times) = match args.action {
        MouseAction::Click => (Button::Left, 1),
        MouseAction::Double => (Button::Left, 2),
        MouseAction::Right => (Button::Right, 1),
        MouseAction::Middle => (Button::Middle, 1),
        MouseAction::Move => return Ok(()),
        MouseAction::Scroll => {
            let amount = args.amount.unwrap_or(3).clamp(-50, 50);
            let button = if amount < 0 { Button::WheelUp } else { Button::WheelDown };
            for _ in 0..amount.abs() {
                send(press(button).to_vec()).await?;
                pause(25).await;
            }
            return Ok(());
        }
        MouseAction::Drag => {
            let Some(end) = end else { bail!("drag needs to_x and to_y") };
            send(vec![Pointer::Button { button: Button::Left, down: true }]).await?;
            // Programs only see a drag if the pointer passes through places in between.
            for step in 1..=12 {
                let part = |a: i32, b: i32| a + (b - a) * step / 12;
                pause(25).await;
                send(vec![at((part(from.0, end.0), part(from.1, end.1)))]).await?;
            }
            pause(80).await;
            return send(vec![Pointer::Button { button: Button::Left, down: false }]).await;
        }
    };
    for _ in 0..times {
        let [down, up] = press(button);
        send(vec![down]).await?;
        pause(40).await;
        send(vec![up]).await?;
        pause(60).await;
    }
    Ok(())
}

/// Presses or releases keys one by one through QEMU, which libvirt's own call cannot do.
async fn hold_keys(vm: &Arc<Vm>, codes: &[u16], down: bool) -> Result<()> {
    let events: Vec<Value> = codes
        .iter()
        .map(|code| {
            let name = match code {
                29 => "ctrl",
                42 => "shift",
                56 => "alt",
                125 => "meta_l",
                _ => bail!("only ctrl, shift, alt and win can be held"),
            };
            Ok(serde_json::json!({"type": "key", "data": {"down": down, "key": {"type": "qcode", "data": name}}}))
        })
        .collect::<Result<_>>()?;
    vm.ask(move |b| b.monitor("input-send-event", serde_json::json!({ "events": events }))).await?;
    Ok(())
}

// -------------------------------------------------------------------- keyboard

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum Via {
    /// Text through the helper if it is there, keys through the virtual keyboard.
    #[default]
    Auto,
    /// The virtual keyboard. Reaches admin prompts and the lock screen.
    Host,
    /// The helper in the guest. Can type every character.
    Guest,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct KeyboardArgs {
    vm: Option<String>,
    /// Text to type into the focused control.
    text: Option<String>,
    /// Keys to press, after the text if both are given. Several presses are separated by
    /// spaces: "ctrl+a delete", "win+r", "tab tab enter".
    keys: Option<String>,
    /// Paste the text instead of typing it: exact and quick, also for long text. The guest's
    /// clipboard gets its old content back.
    #[serde(default)]
    paste: bool,
    #[serde(default)]
    via: Via,
    /// Return a screenshot once the screen has settled.
    #[serde(default)]
    look: bool,
}

pub async fn keyboard(cx: &Context, args: KeyboardArgs) -> Result<Reply> {
    let vm = cx.vm(&args.vm)?;
    if args.text.is_none() && args.keys.is_none() {
        bail!("give text or keys");
    }
    if args.paste && (args.via == Via::Host || args.text.is_none()) {
        bail!("paste needs a text, and goes through the helper: leave out via=host");
    }
    let mut done = Vec::new();
    let mut differs = None;
    if let Some(text) = &args.text {
        let helper = match args.via {
            Via::Host => None,
            Via::Auto if !args.paste => vm.guest.helper().await.ok(),
            Via::Auto | Via::Guest => Some(vm.guest.helper().await?),
        };
        match helper {
            Some(helper) => {
                let op = Op::TypeText { text: text.clone(), paste: args.paste };
                differs = helper.ask::<Typed>(op).await?.differs;
            }
            None => type_on_host(&vm, text).await?,
        }
        let how = if args.paste { "Pasted" } else { "Typed" };
        done.push(format!("{how} {}", count(text.chars().count(), "character")));
    }
    if let Some(keys) = &args.keys {
        let chords = keys.split_whitespace().map(input::parse_chord).collect::<Result<Vec<_>>>()?;
        for codes in chords {
            vm.ask(move |b| b.keys(&codes, 60)).await?;
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        done.push(format!("Pressed {keys}"));
    }
    let mut reply = Reply::text(format!("{}.", done.join(". ")));
    if let Some(end) = differs {
        let next = if args.paste { "look at it with screenshot" } else { "clear the control and use paste = true" };
        reply = reply
            .and_text(format!("But the control holds something else, some programs lose characters. Next: {next}."))
            .and_text(from_guest("end of what the control holds", &end));
    }
    if args.look { look(cx, &vm, reply).await } else { Ok(reply) }
}

pub async fn type_on_host(vm: &Vm, text: &str) -> Result<()> {
    if let Some(c) = text.chars().find(|c| *c != '\r' && input::for_char(*c).is_none()) {
        bail!("the virtual keyboard has no \"{c}\". Use via=guest or the clipboard");
    }
    for (key, shift) in text.chars().filter_map(input::for_char) {
        let codes = if shift { vec![input::SHIFT, key] } else { vec![key] };
        vm.ask(move |b| b.keys(&codes, 15)).await?;
    }
    Ok(())
}

// -------------------------------------------------------------------- OCR

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FindTextArgs {
    vm: Option<String>,
    /// Text to look for, ignoring case. Everything readable is returned without it.
    text: Option<String>,
    /// Only in the window whose title contains this.
    window: Option<String>,
}

pub struct Found {
    pub text: String,
    pub rect: Rect,
}

/// Lines on the screen that contain `wanted`, with the place of the match.
pub async fn read_screen(vm: &Vm, wanted: Option<&str>, area: Option<Rect>) -> Result<Vec<Found>> {
    let lines: Vec<OcrLine> = vm.guest.helper().await?.ask(Op::Ocr { area }).await?;
    let around = |rects: &mut dyn Iterator<Item = Rect>| {
        rects.reduce(|a, b| {
            let (x, y) = (a.x.min(b.x), a.y.min(b.y));
            Rect { x, y, w: (a.x + a.w).max(b.x + b.w) - x, h: (a.y + a.h).max(b.y + b.h) - y }
        })
    };
    let wanted: Option<Vec<String>> = wanted.map(|w| w.to_lowercase().split_whitespace().map(str::to_owned).collect());
    let mut found = Vec::new();
    for line in lines {
        let rect = match &wanted {
            None => around(&mut line.words.iter().map(|w| w.rect)),
            Some(wanted) if wanted.is_empty() => None,
            Some(wanted) => line
                .words
                .windows(wanted.len())
                .find(|words| {
                    let last = wanted.len() - 1;
                    words.iter().zip(wanted).enumerate().all(|(i, (word, wanted))| {
                        let word = word.text.to_lowercase();
                        match i {
                            0 if last == 0 => word.contains(wanted),
                            0 => word.ends_with(wanted.as_str()),
                            i if i == last => word.starts_with(wanted.as_str()),
                            _ => word == *wanted,
                        }
                    })
                })
                .and_then(|words| around(&mut words.iter().map(|w| w.rect))),
        };
        if let Some(rect) = rect {
            found.push(Found { text: line.text, rect });
        }
    }
    Ok(found)
}

pub async fn find_text(cx: &Context, args: FindTextArgs) -> Result<Reply> {
    let vm = cx.vm(&args.vm)?;
    let area = match &args.window {
        Some(title) => Some(ui::find_window(&vm, title).await?.rect),
        None => None,
    };
    let found = read_screen(&vm, args.text.as_deref(), area).await?;
    if found.is_empty() {
        let what = args.text.map_or("no text".into(), |t| format!("\"{t}\" not"));
        return Ok(Reply::text(format!("OCR found {what} on the screen.")));
    }
    let view = vm.state().views.get(&cx.session.id).map(|(view, _)| *view);
    let lines: Vec<String> = found
        .iter()
        .map(|f| {
            let (x, y) = f.rect.center();
            match view.and_then(|v| v.from_screen(x, y)) {
                Some((x, y)) => format!("{x},{y}  {}", f.text),
                None => format!("screen {x},{y}  {}", f.text),
            }
        })
        .collect();
    let what = "center of each match in pixels of the last picture; \"screen\" means outside of it";
    Ok(Reply::text(format!("{} ({what})", count(found.len(), "line")))
        .and_text(from_guest("text on the screen", &lines.join("\n"))))
}

// -------------------------------------------------------------------- waiting

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WaitArgs {
    vm: Option<String>,
    /// Text that OCR can read on the screen.
    text: Option<String>,
    /// Part of the title of a window.
    window: Option<String>,
    /// Name of a control, in the window given by `window` or in the front one.
    element: Option<String>,
    /// The screen has not changed for this many milliseconds.
    screen_still: Option<u64>,
    /// Name or ID of a process that has to end.
    process_end: Option<String>,
    /// Number of a job that has to end.
    job_end: Option<u32>,
    /// Path in the guest that has to exist.
    file: Option<String>,
    /// Wait until the text, window, control or file is gone.
    #[serde(default)]
    gone: bool,
    /// Give up after this many seconds, 60 by default, 1500 at most.
    timeout_s: Option<u64>,
    /// Return a screenshot at the end.
    #[serde(default)]
    look: bool,
}

pub async fn wait_for(cx: &Context, args: WaitArgs) -> Result<Reply> {
    let vm = cx.vm(&args.vm)?;
    if args.text.is_none()
        && args.window.is_none()
        && args.element.is_none()
        && args.screen_still.is_none()
        && args.process_end.is_none()
        && args.job_end.is_none()
        && args.file.is_none()
    {
        bail!("name what to wait for: text, window, element, screen_still, process_end, job_end or file");
    }
    let begin = Instant::now();
    let limit = Duration::from_secs(args.timeout_s.unwrap_or(60).min(1500));
    let mut told = Instant::now();
    let mut last: Option<(RgbImage, Instant)> = None;
    let mut failing: Option<Instant> = None;
    let outcome = loop {
        match check(&vm, &args, &mut last).await {
            Ok(Some(outcome)) => break Some(outcome),
            Ok(None) => failing = None,
            // A program that starts or a guest that is busy may not answer for a moment.
            Err(e) => {
                if failing.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(15).min(limit) {
                    return Err(e);
                }
            }
        }
        if begin.elapsed() > limit {
            break None;
        }
        if told.elapsed() > Duration::from_secs(15) {
            told = Instant::now();
            vm.state().last_used = Instant::now();
            cx.progress(format!("Still waiting after {} s", begin.elapsed().as_secs()));
        }
        // Text recognition and a new PowerShell per look cost more than the others.
        let pause = if args.text.is_some() || args.process_end.is_some() { 800 } else { 300 };
        tokio::time::sleep(Duration::from_millis(pause)).await;
    };
    let seconds = begin.elapsed().as_secs_f32();
    let reply = match outcome {
        Some(text) => Reply::text(format!("After {seconds:.1} s: {text}")),
        None => {
            let error = hinted(format!("it did not happen within {seconds:.0} s"), "look at the screenshot below");
            return look(cx, &vm, Reply::failure(&error)).await;
        }
    };
    if args.look { look(cx, &vm, reply).await } else { Ok(reply) }
}

/// Text about what happened, or nothing yet.
async fn check(vm: &Arc<Vm>, args: &WaitArgs, last: &mut Option<(RgbImage, Instant)>) -> Result<Option<String>> {
    let seen = |is: bool, what: String| {
        (is != args.gone).then(|| format!("{what} {}", if is { "is there" } else { "is gone" }))
    };
    if let Some(name) = &args.element {
        let hwnd = match &args.window {
            Some(title) => match ui::windows_of(vm).await?.into_iter().find(|w| ui::has_title(w, title)) {
                Some(window) => window.hwnd,
                None => return Ok(seen(false, format!("The window \"{title}\""))),
            },
            None => 0,
        };
        let op = Op::UiTree { hwnd, depth: 40, filter: Some(name.clone()), max: 5 };
        let tree: Tree = vm.guest.helper().await?.ask(op).await?;
        let node = tree.nodes.first().map(|n| format!(" {} at {},{}", n.reference, n.rect.x, n.rect.y));
        return Ok(seen(node.is_some(), format!("The control \"{name}\"{}", node.unwrap_or_default())));
    }
    if let Some(title) = &args.window {
        let window: Option<Window> = ui::windows_of(vm).await?.into_iter().find(|w| ui::has_title(w, title));
        let name = window.as_ref().map_or(title.clone(), |w| w.title.clone());
        return Ok(seen(window.is_some(), format!("The window \"{name}\"")));
    }
    if let Some(text) = &args.text {
        let found = read_screen(vm, Some(text), None).await?;
        return Ok(seen(!found.is_empty(), format!("The text \"{text}\"")));
    }
    if let Some(path) = &args.file {
        let (folder, name) = path.rsplit_once(['\\', '/']).unwrap_or((".", path));
        let files: Vec<FileEntry> = vm.guest.list(folder, Some(name), false, 1).await.unwrap_or_default();
        return Ok(seen(!files.is_empty(), format!("The file {path}")));
    }
    if let Some(process) = &args.process_end {
        let running = super::run::process_exists(vm, process).await?;
        return Ok((!running).then(|| format!("The process {process} has ended")));
    }
    if let Some(number) = args.job_end {
        let remote = super::run::remote_job(vm, number)?;
        let state = vm.guest.job_state(&remote, Duration::from_secs(5)).await?;
        return Ok((!state.running).then(|| format!("Job {number} ended with exit code {}", state.code.unwrap_or(-1))));
    }
    let Some(still) = args.screen_still else { return Ok(None) };
    let now = grab(vm).await?;
    let since = match last {
        Some((picture, since)) if difference(picture, &now) < 0.0005 => *since,
        _ => Instant::now(),
    };
    *last = Some((now, since));
    Ok((since.elapsed() >= Duration::from_millis(still)).then(|| "The screen has stopped changing".into()))
}

// -------------------------------------------------------------------- batch

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BatchArgs {
    vm: Option<String>,
    /// Up to 30 calls, run in order.
    actions: Vec<Action>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Action {
    /// Name of the tool, or "sleep" with args {"ms": 500}.
    tool: String,
    /// Its arguments.
    #[serde(default)]
    args: serde_json::Map<String, Value>,
}

pub async fn batch(cx: &Context, args: BatchArgs) -> Result<Reply> {
    cx.vm(&args.vm)?;
    if cx.depth > 0 {
        bail!("a batch cannot contain a batch");
    }
    if args.actions.len() > 30 {
        bail!("at most 30 actions fit into one batch");
    }
    let inner = Context { depth: cx.depth + 1, ..cx.clone() };
    let total = args.actions.len();
    let mut answer = Reply::default();
    for (index, action) in args.actions.into_iter().enumerate() {
        let number = index + 1;
        if action.tool == "sleep" {
            let ms = action.args.get("ms").and_then(Value::as_u64).unwrap_or(500).min(30_000);
            tokio::time::sleep(Duration::from_millis(ms)).await;
            continue;
        }
        if matches!(action.tool.as_str(), "vm_start" | "vm_save" | "vm_power" | "vm_checkpoint" | "setup") {
            bail!("{} cannot be part of a batch", action.tool);
        }
        let mut tool_args = action.args;
        if let Some(vm) = &args.vm {
            tool_args.entry("vm").or_insert_with(|| vm.clone().into());
        }
        let tool_args = Value::Object(tool_args);
        let reply = if super::survives_its_caller(&action.tool) {
            super::detached(&inner, &action.tool, tool_args).await
        } else {
            Box::pin(super::call(&inner, &action.tool, tool_args)).await
        };
        answer = answer.and_text(format!("[{number}/{total}] {}", action.tool));
        answer.blocks.extend(reply.blocks);
        if reply.failed {
            answer.failed = true;
            if number < total {
                answer = answer.and_text(format!("Stopped. {} not run.", count(total - number, "action")));
            }
            break;
        }
    }
    Ok(answer)
}

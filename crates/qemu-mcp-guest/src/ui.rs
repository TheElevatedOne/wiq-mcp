//! Controls of windows through UI Automation.
//!
//! All of it happens on one thread that also keeps the elements behind the references. A
//! program that hangs can block that thread; then a new one takes over.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use qemu_mcp_proto::{Acted, Fault, Node, Rect, Tree, UiAct};
use uiautomation::patterns::{
    UIExpandCollapsePattern, UIInvokePattern, UILegacyIAccessiblePattern, UIRangeValuePattern, UIScrollItemPattern,
    UISelectionItemPattern, UITextPattern, UITogglePattern, UIValuePattern,
};
use uiautomation::types::{ControlType, Handle, TextAttribute, UIProperty};
use uiautomation::variants::Variant;
use uiautomation::{UIAutomation, UIElement, UITreeWalker, core::UICacheRequest};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::UI::Accessibility::{
    CUIAutomation8, IUIAutomation, IUIAutomation2, IUIAutomationElement, UIA_E_ELEMENTNOTAVAILABLE,
    UIA_E_ELEMENTNOTENABLED, UIA_E_TIMEOUT,
};
use windows::core::Interface;

use crate::session::{Answer, fault, fault_with, value};
use crate::window;

const PATIENCE: Duration = Duration::from_secs(25);

/// How long UI Automation waits for a program to answer one question, in milliseconds.
const ONE_ANSWER: u32 = 5000;

/// More levels than any program has, and few enough for the stack.
const DEEPEST: u32 = 200;

/// So many controls keep their references. A click by name looks for controls as well, and
/// must not end the references of the last tree.
const KNOWN: usize = 5000;

/// All that `describe` needs. It comes with one call per control instead of one for each.
const PROPERTIES: [UIProperty; 23] = [
    UIProperty::BoundingRectangle,
    UIProperty::ControlType,
    UIProperty::Name,
    UIProperty::AutomationId,
    UIProperty::IsEnabled,
    UIProperty::HasKeyboardFocus,
    UIProperty::IsOffscreen,
    UIProperty::IsPassword,
    UIProperty::IsValuePatternAvailable,
    UIProperty::ValueValue,
    UIProperty::ValueIsReadOnly,
    UIProperty::IsRangeValuePatternAvailable,
    UIProperty::RangeValueValue,
    UIProperty::RangeValueMinimum,
    UIProperty::RangeValueMaximum,
    UIProperty::RangeValueIsReadOnly,
    UIProperty::IsInvokePatternAvailable,
    UIProperty::IsTogglePatternAvailable,
    UIProperty::ToggleToggleState,
    UIProperty::IsSelectionItemPatternAvailable,
    UIProperty::SelectionItemIsSelected,
    UIProperty::IsExpandCollapsePatternAvailable,
    UIProperty::ExpandCollapseExpandCollapseState,
];

type Work = Box<dyn FnOnce(Result<&mut Worker, Fault>) + Send>;

struct Worker {
    automation: UIAutomation,
    walker: UITreeWalker,
    request: UICacheRequest,
    /// The controls behind the references, with the windows to which they belong.
    known: BTreeMap<u32, (UIElement, i64)>,
    /// The control into which something is typed.
    field: Option<UIElement>,
}

impl Worker {
    fn new() -> uiautomation::Result<Self> {
        // SAFETY: called on a new thread. No pointers are passed.
        let (automation, walker) = unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            let automation: IUIAutomation = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
            if let Ok(automation) = automation.cast::<IUIAutomation2>() {
                let _ = automation.SetTransactionTimeout(ONE_ANSWER);
            }
            let walker = automation.CreateTreeWalker(&automation.ControlViewCondition()?)?;
            (UIAutomation::from(automation), UITreeWalker::from(walker))
        };
        let request = automation.create_cache_request()?;
        for property in PROPERTIES {
            request.add_property(property)?;
        }
        Ok(Self { automation, walker, request, known: BTreeMap::new(), field: None })
    }

    fn remember(&mut self, element: UIElement, window: i64) -> String {
        // A reference must not come again for another control, also not from the next worker.
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        self.known.insert(number, (element, window));
        if self.known.len() > KNOWN {
            self.known.pop_first();
        }
        format!("@e{number}")
    }
}

static WORKER: Mutex<Option<Sender<Work>>> = Mutex::new(None);

/// Hands work over to the thread that has the elements. The answer comes through the channel.
fn hand_over<T: Send + 'static>(
    work: impl FnOnce(&mut Worker) -> Result<T, Fault> + Send + 'static,
) -> Receiver<Result<T, Fault>> {
    let (reply, answer) = channel();
    let work: Work = Box::new(move |worker| drop(reply.send(worker.and_then(work))));
    let mut slot = WORKER.lock().unwrap_or_else(|e| e.into_inner());
    let sender = slot.get_or_insert_with(start_worker).clone();
    if let Err(lost) = sender.send(work) {
        let _ = slot.insert(start_worker()).send(lost.0);
    }
    answer
}

fn on_worker(work: impl FnOnce(&mut Worker) -> Answer + Send + 'static) -> Answer {
    match hand_over(work).recv_timeout(PATIENCE) {
        Ok(answer) => answer,
        Err(RecvTimeoutError::Timeout) => {
            *WORKER.lock().unwrap_or_else(|e| e.into_inner()) = None;
            Err(does_not_answer())
        }
        Err(RecvTimeoutError::Disconnected) => Err(fault("UI Automation has crashed")),
    }
}

fn start_worker() -> Sender<Work> {
    let (sender, queue) = channel::<Work>();
    std::thread::spawn(move || {
        let mut worker = Worker::new();
        while let Ok(work) = queue.recv() {
            if worker.is_err() {
                worker = Worker::new();
            }
            let why = |e: &mut uiautomation::Error| fault(format!("UI Automation is not available: {e}"));
            work(worker.as_mut().map_err(why));
        }
    });
    sender
}

/// The texts of Windows for these codes belong to something else.
fn explain(e: uiautomation::Error) -> Fault {
    match e.code() as u32 {
        UIA_E_ELEMENTNOTENABLED => fault("this control is disabled"),
        UIA_E_ELEMENTNOTAVAILABLE => fault_with("this control is gone", "call ui_tree again"),
        UIA_E_TIMEOUT => does_not_answer(),
        _ => fault(e),
    }
}

fn does_not_answer() -> Fault {
    fault_with("the program does not answer UI Automation", "it may be busy: look at a screenshot")
}

/// `hwnd` 0 means the window in front.
pub fn tree(hwnd: i64, depth: u32, filter: Option<String>, max: usize) -> Answer {
    let hwnd = Some(hwnd).filter(|h| *h != 0).or_else(window::front).ok_or_else(|| fault("no window is open"))?;
    if !window::exists(hwnd) {
        return Err(fault("this window is gone"));
    }
    on_worker(move |worker| {
        // Leave time to answer with what was found.
        let deadline = Instant::now() + PATIENCE - 2 * Duration::from_millis(ONE_ANSWER.into());
        let root = worker.automation.element_from_handle(Handle::from(hwnd as isize)).map_err(explain)?;
        let root = root.build_updated_cache(&worker.request).map_err(explain)?;
        let mut search = Search {
            worker,
            window: hwnd,
            depth: depth.min(DEEPEST),
            max,
            filter: filter.map(|f| f.to_lowercase()),
            tree: Tree { nodes: Vec::new(), cut: false },
            deadline,
        };
        search.visit(&root, 0, 0);
        value(search.tree)
    })
}

struct Search<'a> {
    worker: &'a mut Worker,
    window: i64,
    depth: u32,
    max: usize,
    filter: Option<String>,
    tree: Tree,
    deadline: Instant,
}

impl Search<'_> {
    fn visit(&mut self, element: &UIElement, steps: u32, level: u32) {
        if self.tree.nodes.len() >= self.max || Instant::now() > self.deadline {
            self.tree.cut = true;
            return;
        }
        let mut below = level;
        if let Some(mut node) = describe(element) {
            let shown = match &self.filter {
                Some(wanted) => {
                    let has = |text: &str| text.to_lowercase().contains(wanted);
                    has(&node.name) || has(&node.id) || has(&node.kind)
                }
                // Frames that only arrange others say nothing.
                None => {
                    let frame = matches!(node.kind.as_str(), "Pane" | "Group" | "Custom" | "Separator" | "Thumb");
                    steps == 0 || !(frame && node.name.is_empty() && node.can.is_empty() && node.value.is_none())
                }
            };
            if shown {
                node.level = if self.filter.is_some() { 0 } else { level };
                node.reference = self.worker.remember(element.clone(), self.window);
                self.tree.nodes.push(node);
                below = level + 1;
            }
        }
        if steps >= self.depth {
            return;
        }
        let mut child = self.worker.walker.get_first_child_build_cache(element, &self.worker.request);
        while let Some(element) = self.found(child) {
            self.visit(&element, steps + 1, below);
            if self.tree.cut {
                return;
            }
            child = self.worker.walker.get_next_sibling_build_cache(&element, &self.worker.request);
        }
    }

    fn found(&mut self, element: uiautomation::Result<UIElement>) -> Option<UIElement> {
        // At the end of a row there is no element, which is an error without a code.
        self.tree.cut |= element.as_ref().is_err_and(|e| e.code() as u32 == UIA_E_TIMEOUT);
        element.ok()
    }
}

fn short(text: String) -> String {
    let text = text.replace(['\r', '\n'], " ");
    if text.chars().count() <= 120 { text } else { text.chars().take(120).chain(['…']).collect() }
}

/// What came along with an element.
struct Cached<'a>(&'a UIElement);

impl Cached<'_> {
    fn property(&self, which: UIProperty) -> Option<Variant> {
        let raw: &IUIAutomationElement = self.0.as_ref();
        // SAFETY: no pointers are passed.
        unsafe { raw.GetCachedPropertyValueEx(which.into(), false) }.ok().map(Variant::from)
    }

    fn flag(&self, which: UIProperty) -> Option<bool> {
        self.property(which)?.try_into().ok()
    }

    fn is(&self, which: UIProperty) -> bool {
        self.flag(which) == Some(true)
    }

    fn is_not(&self, which: UIProperty) -> bool {
        self.flag(which) == Some(false)
    }

    fn number(&self, which: UIProperty) -> i32 {
        self.property(which).and_then(|v| v.try_into().ok()).unwrap_or(-1)
    }

    fn real(&self, which: UIProperty) -> f64 {
        self.property(which).and_then(|v| v.try_into().ok()).unwrap_or(0.0)
    }

    fn text(&self, which: UIProperty) -> String {
        self.property(which).and_then(|v| v.get_string().ok()).unwrap_or_default()
    }
}

/// Nothing if the element is already gone.
fn describe(element: &UIElement) -> Option<Node> {
    let rect = element.get_cached_bounding_rectangle().ok()?;
    let now = Cached(element);
    let kind = ControlType::try_from(now.number(UIProperty::ControlType));
    let kind = kind.map_or_else(|_| "Control".into(), |k| format!("{k:?}"));
    let mut state = Vec::new();
    let mut can = Vec::new();
    let mut shown = None;
    if now.is(UIProperty::IsValuePatternAvailable) {
        shown = if now.is(UIProperty::IsPassword) {
            Some("•••".into())
        } else {
            Some(now.text(UIProperty::ValueValue)).filter(|v| !v.is_empty()).map(short)
        };
        if now.is_not(UIProperty::ValueIsReadOnly) {
            can.push("set_value".to_owned());
        }
    } else if now.is(UIProperty::IsRangeValuePatternAvailable) {
        let [value, min, max] =
            [UIProperty::RangeValueValue, UIProperty::RangeValueMinimum, UIProperty::RangeValueMaximum]
                .map(|which| now.real(which));
        shown = Some(format!("{value} ({min} to {max})"));
        if now.is_not(UIProperty::RangeValueIsReadOnly) {
            can.push("set_value".into());
        }
    }
    if now.is(UIProperty::IsInvokePatternAvailable) {
        can.push("invoke".into());
    }
    if now.is(UIProperty::IsTogglePatternAvailable) {
        can.push("toggle".into());
        let how = match now.number(UIProperty::ToggleToggleState) {
            0 => "off",
            1 => "on",
            _ => "partly on",
        };
        state.push(how.to_owned());
    }
    if now.is(UIProperty::IsSelectionItemPatternAvailable) {
        can.push("select".into());
        if now.is(UIProperty::SelectionItemIsSelected) {
            state.push("selected".into());
        }
    }
    if now.is(UIProperty::IsExpandCollapsePatternAvailable) {
        // 3 is a leaf, which can do neither.
        match now.number(UIProperty::ExpandCollapseExpandCollapseState) {
            0 => {
                can.push("expand".into());
                state.push("collapsed".into());
            }
            1 | 2 => {
                can.push("collapse".into());
                state.push("expanded".into());
            }
            _ => {}
        }
    }
    if now.is_not(UIProperty::IsEnabled) {
        state.push("disabled".into());
    }
    if now.is(UIProperty::HasKeyboardFocus) {
        state.push("focused".into());
    }
    if now.is(UIProperty::IsOffscreen) {
        state.push("offscreen".into());
    }
    Some(Node {
        reference: String::new(),
        level: 0,
        kind,
        name: short(now.text(UIProperty::Name)),
        id: now.text(UIProperty::AutomationId),
        value: shown,
        state,
        can,
        rect: Rect { x: rect.get_left(), y: rect.get_top(), w: rect.get_width(), h: rect.get_height() },
    })
}

pub fn act(reference: String, act: UiAct, text: Option<String>) -> Answer {
    on_worker(move |worker| {
        let reference = format!("@{}", reference.trim_start_matches('@'));
        let number = reference.trim_start_matches("@e").parse().unwrap_or(0);
        let Some((element, window)) = worker.known.get(&number) else {
            return Err(fault_with(format!("{reference} is unknown or outdated"), "call ui_tree again"));
        };
        let now = || element.build_updated_cache(&worker.request);
        now().map_err(explain)?;
        if matches!(act, UiAct::Focus | UiAct::Show) {
            // A control in a window behind others would not get what is typed.
            window::bring_to_front(*window);
        }
        perform(element, act, text.as_deref())?;
        std::thread::sleep(Duration::from_millis(150));
        // Pressing "Close" removes the button as well.
        let mut node = now().ok().as_ref().and_then(describe).unwrap_or(Node {
            reference: String::new(),
            level: 0,
            kind: "Control".into(),
            name: "(gone after the action)".into(),
            id: String::new(),
            value: None,
            state: Vec::new(),
            can: Vec::new(),
            rect: Rect { x: 0, y: 0, w: 0, h: 0 },
        });
        node.reference = reference;
        value(Acted { node })
    })
}

fn perform(element: &UIElement, act: UiAct, text: Option<&str>) -> Result<(), Fault> {
    let cannot =
        |what: &str| fault_with(format!("this control cannot {what}"), "ui_tree shows what each control can do");
    let done = match act {
        UiAct::Invoke => {
            if let Ok(pattern) = element.get_pattern::<UIInvokePattern>() {
                pattern.invoke()
            } else {
                let old = element.get_pattern::<UILegacyIAccessiblePattern>().map_err(|_| cannot("be pressed"))?;
                old.do_default_action()
            }
        }
        UiAct::SetValue => {
            let text = text.ok_or_else(|| fault("set_value needs a value"))?;
            if let Ok(pattern) = element.get_pattern::<UIValuePattern>() {
                pattern.set_value(text)
            } else {
                let range = element.get_pattern::<UIRangeValuePattern>().map_err(|_| cannot("take a value"))?;
                range.set_value(text.parse().map_err(|_| fault("this control takes a number"))?)
            }
        }
        UiAct::Toggle => element.get_pattern::<UITogglePattern>().map_err(|_| cannot("be toggled"))?.toggle(),
        UiAct::Select => element.get_pattern::<UISelectionItemPattern>().map_err(|_| cannot("be selected"))?.select(),
        UiAct::Expand => element.get_pattern::<UIExpandCollapsePattern>().map_err(|_| cannot("expand"))?.expand(),
        UiAct::Collapse => element.get_pattern::<UIExpandCollapsePattern>().map_err(|_| cannot("collapse"))?.collapse(),
        UiAct::Focus => element.set_focus(),
        UiAct::Show => {
            if let Ok(pattern) = element.get_pattern::<UIScrollItemPattern>() {
                // Some controls promise it and cannot. The click will tell.
                let _ = pattern.scroll_into_view();
            }
            Ok(())
        }
        UiAct::ScrollIntoView => {
            element.get_pattern::<UIScrollItemPattern>().map_err(|_| cannot("be scrolled to"))?.scroll_into_view()
        }
    };
    match done {
        // Some buttons only answer when the dialog that they have opened is closed again.
        Err(e) if act != UiAct::SetValue && e.code() as u32 == UIA_E_TIMEOUT => Ok(()),
        done => done.map_err(explain),
    }
}

/// Notes which control has the focus before something is typed. Gives up soon.
pub fn before_typing() {
    let noted = hand_over(|worker| {
        worker.field = worker.automation.get_focused_element().ok();
        Ok(())
    });
    let _ = noted.recv_timeout(Duration::from_millis(250));
}

/// What the control holds instead of what was typed into it: some programs lose characters.
/// Nothing if all is well or cannot be told. Gives up soon.
pub fn after_typing(typed: &str) -> Option<String> {
    let has_moved_on = typed.contains('\t');
    let has_sent = typed.ends_with('\n');
    // Tab goes to the next control, so only the last part is in this one.
    let wanted = letters(typed.rsplit('\t').next().unwrap_or_default());
    if wanted.is_empty() {
        return None;
    }
    let deadline = Instant::now() + Duration::from_millis(600);
    let found = hand_over(move |worker| {
        loop {
            let field = worker.automation.get_focused_element_build_cache(&worker.request).map_err(explain)?;
            let is_the_same = worker
                .field
                .as_ref()
                .is_some_and(|before| worker.automation.compare_elements(before, &field).unwrap_or(false));
            let Some(text) = editable_text(&field).filter(|_| is_the_same || has_moved_on) else { return Ok(None) };
            if letters(&text).contains(&wanted) || has_sent && text.trim().is_empty() {
                return Ok(None);
            }
            // The program may not have got round to all of it.
            if Instant::now() > deadline {
                let start = text.char_indices().rev().nth(299).map_or(0, |(at, _)| at);
                return Ok(Some(text[start..].replace("\r\n", "\n").replace('\r', "\n")));
            }
            std::thread::sleep(Duration::from_millis(60));
        }
    });
    found.recv_timeout(Duration::from_millis(750)).ok()?.ok()?
}

/// Without line ends and spaces, which programs change.
fn letters(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace() && !c.is_control()).collect()
}

/// The text of a control that can be written into, if it tells.
fn editable_text(element: &UIElement) -> Option<String> {
    let now = Cached(element);
    let kind = ControlType::try_from(now.number(UIProperty::ControlType)).ok()?;
    // Only what says that it is no password may be told.
    if !matches!(kind, ControlType::Edit | ControlType::Document) || !now.is_not(UIProperty::IsPassword) {
        return None;
    }
    if now.is(UIProperty::IsValuePatternAvailable) {
        // A web page is a document as well, with its address as the value.
        return now.is_not(UIProperty::ValueIsReadOnly).then(|| now.text(UIProperty::ValueValue));
    }
    let all = element.get_pattern::<UITextPattern>().ok()?.get_document_range().ok()?;
    let is_read_only = all.get_attribute_value(TextAttribute::IsReadOnly).ok()?;
    if TryInto::<bool>::try_into(is_read_only).ok()? {
        return None;
    }
    all.get_text(1_000_000).ok()
}

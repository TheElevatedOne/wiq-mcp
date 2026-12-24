//! Controls of windows through UI Automation.
//!
//! All of it happens on one thread that also keeps the elements behind the references. A
//! program that hangs can block that thread; then a new one takes over.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use qemu_mcp_proto::{Acted, Fault, Node, Rect, Tree, UiAct};
use uiautomation::patterns::{
    UIExpandCollapsePattern, UIInvokePattern, UILegacyIAccessiblePattern, UIRangeValuePattern, UIScrollItemPattern,
    UISelectionItemPattern, UITogglePattern, UIValuePattern,
};
use uiautomation::types::{ExpandCollapseState, Handle, ToggleState};
use uiautomation::{UIAutomation, UIElement, UITreeWalker};

use crate::session::{Answer, fault, fault_with, value};
use crate::window;

const PATIENCE: Duration = Duration::from_secs(25);

type Work = Box<dyn FnOnce(&mut Worker) -> Answer + Send>;
type Queue = Sender<(Work, Sender<Answer>)>;

struct Worker {
    automation: UIAutomation,
    known: HashMap<String, UIElement>,
    next: u32,
}

static WORKER: Mutex<Option<Queue>> = Mutex::new(None);

fn on_worker(work: impl FnOnce(&mut Worker) -> Answer + Send + 'static) -> Answer {
    let (reply, answer) = channel();
    let mut slot = WORKER.lock().unwrap_or_else(|e| e.into_inner());
    let sender = slot.get_or_insert_with(start_worker).clone();
    if let Err(lost) = sender.send((Box::new(work), reply)) {
        let sender = slot.insert(start_worker());
        let _ = sender.send(lost.0);
    }
    drop(slot);
    match answer.recv_timeout(PATIENCE) {
        Ok(answer) => answer,
        Err(RecvTimeoutError::Timeout) => {
            *WORKER.lock().unwrap_or_else(|e| e.into_inner()) = None;
            Err(fault_with("the program does not answer UI Automation", "it may be busy: look at a screenshot"))
        }
        Err(RecvTimeoutError::Disconnected) => Err(fault("UI Automation is not available")),
    }
}

fn start_worker() -> Queue {
    let (sender, queue) = channel::<(Work, Sender<Answer>)>();
    std::thread::spawn(move || {
        let Ok(automation) = UIAutomation::new() else { return };
        let mut worker = Worker { automation, known: HashMap::new(), next: 1 };
        while let Ok((work, reply)) = queue.recv() {
            let _ = reply.send(work(&mut worker));
        }
    });
    sender
}

/// `hwnd` 0 means the window in front.
pub fn tree(hwnd: i64, depth: u32, filter: Option<String>, max: usize) -> Answer {
    on_worker(move |worker| {
        let hwnd = if hwnd == 0 { window::foreground() } else { hwnd };
        if hwnd == 0 {
            return Err(fault("no window is in front"));
        }
        let root = worker.automation.element_from_handle(Handle::from(hwnd as isize)).map_err(fault)?;
        let walker = worker.automation.get_control_view_walker().map_err(fault)?;
        // Old references end here: they belong to a picture of the window that is outdated.
        worker.known.clear();
        let mut search = Search {
            walker,
            depth,
            max,
            filter: filter.map(|f| f.to_lowercase()),
            tree: Tree { nodes: Vec::new(), cut: false },
            // Leave time to answer with what was found.
            deadline: Instant::now() + PATIENCE - Duration::from_secs(5),
        };
        search.visit(worker, &root, 0, 0);
        value(search.tree)
    })
}

struct Search {
    walker: UITreeWalker,
    depth: u32,
    max: usize,
    filter: Option<String>,
    tree: Tree,
    deadline: Instant,
}

impl Search {
    fn visit(&mut self, worker: &mut Worker, element: &UIElement, steps: u32, level: u32) {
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
                node.reference = worker.remember(element);
                self.tree.nodes.push(node);
                below = level + 1;
            }
        }
        if steps >= self.depth {
            return;
        }
        let mut child = self.walker.get_first_child(element).ok();
        while let Some(element) = child {
            self.visit(worker, &element, steps + 1, below);
            if self.tree.cut {
                return;
            }
            child = self.walker.get_next_sibling(&element).ok();
        }
    }
}

impl Worker {
    fn remember(&mut self, element: &UIElement) -> String {
        let reference = format!("@e{}", self.next);
        self.next += 1;
        self.known.insert(reference.clone(), element.clone());
        reference
    }
}

fn short(text: String) -> String {
    let text = text.replace(['\r', '\n'], " ");
    if text.chars().count() <= 120 { text } else { text.chars().take(120).chain(['…']).collect() }
}

/// Nothing if the element is already gone.
fn describe(element: &UIElement) -> Option<Node> {
    let rect = element.get_bounding_rectangle().ok()?;
    let kind = element.get_control_type().map(|k| format!("{k:?}")).unwrap_or_else(|_| "Control".into());
    let mut state = Vec::new();
    let mut can = Vec::new();
    let mut shown = None;
    if let Ok(pattern) = element.get_pattern::<UIValuePattern>() {
        let hidden = element.is_password().unwrap_or(false);
        shown = if hidden {
            Some("•••".into())
        } else {
            pattern.get_value().ok().filter(|v| !v.is_empty()).map(short)
        };
        if !pattern.is_readonly().unwrap_or(true) {
            can.push("set_value".to_owned());
        }
    } else if let Ok(pattern) = element.get_pattern::<UIRangeValuePattern>() {
        let range = (pattern.get_value(), pattern.get_minimum(), pattern.get_maximum());
        if let (Ok(now), Ok(min), Ok(max)) = range {
            shown = Some(format!("{now} ({min} to {max})"));
        }
        if !pattern.is_readonly().unwrap_or(true) {
            can.push("set_value".into());
        }
    }
    if element.get_pattern::<UIInvokePattern>().is_ok() {
        can.push("invoke".into());
    }
    if let Ok(pattern) = element.get_pattern::<UITogglePattern>() {
        can.push("toggle".into());
        state.push(
            match pattern.get_toggle_state() {
                Ok(ToggleState::On) => "on",
                Ok(ToggleState::Off) => "off",
                _ => "partly on",
            }
            .to_owned(),
        );
    }
    if let Ok(pattern) = element.get_pattern::<UISelectionItemPattern>() {
        can.push("select".into());
        if pattern.is_selected().unwrap_or(false) {
            state.push("selected".into());
        }
    }
    if let Ok(pattern) = element.get_pattern::<UIExpandCollapsePattern>() {
        match pattern.get_state() {
            Ok(ExpandCollapseState::Collapsed) => {
                can.push("expand".into());
                state.push("collapsed".into());
            }
            Ok(ExpandCollapseState::Expanded | ExpandCollapseState::PartiallyExpanded) => {
                can.push("collapse".into());
                state.push("expanded".into());
            }
            _ => {}
        }
    }
    if !element.is_enabled().unwrap_or(true) {
        state.push("disabled".into());
    }
    if element.has_keyboard_focus().unwrap_or(false) {
        state.push("focused".into());
    }
    if element.is_offscreen().unwrap_or(false) {
        state.push("offscreen".into());
    }
    Some(Node {
        reference: String::new(),
        level: 0,
        kind,
        name: short(element.get_name().unwrap_or_default()),
        id: element.get_automation_id().unwrap_or_default(),
        value: shown,
        state,
        can,
        rect: Rect { x: rect.get_left(), y: rect.get_top(), w: rect.get_width(), h: rect.get_height() },
    })
}

pub fn act(reference: String, act: UiAct, text: Option<String>) -> Answer {
    on_worker(move |worker| {
        let reference = format!("@{}", reference.trim_start_matches('@'));
        let Some(element) = worker.known.get(&reference).cloned() else {
            return Err(fault_with(format!("{reference} is unknown or outdated"), "call ui_tree again"));
        };
        if describe(&element).is_none() {
            return Err(fault_with(format!("the control {reference} is gone"), "call ui_tree again"));
        }
        perform(&element, act, text.as_deref())?;
        std::thread::sleep(Duration::from_millis(150));
        // Pressing "Close" removes the button as well.
        let mut node = describe(&element).unwrap_or(Node {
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
    match act {
        UiAct::Invoke => {
            if let Ok(pattern) = element.get_pattern::<UIInvokePattern>() {
                return pattern.invoke().map_err(fault);
            }
            let old = element.get_pattern::<UILegacyIAccessiblePattern>().map_err(|_| cannot("be pressed"))?;
            old.do_default_action().map_err(fault)
        }
        UiAct::SetValue => {
            let text = text.ok_or_else(|| fault("set_value needs a value"))?;
            if let Ok(pattern) = element.get_pattern::<UIValuePattern>() {
                return pattern.set_value(text).map_err(fault);
            }
            let range = element.get_pattern::<UIRangeValuePattern>().map_err(|_| cannot("take a value"))?;
            range.set_value(text.parse().map_err(|_| fault("this control takes a number"))?).map_err(fault)
        }
        UiAct::Toggle => {
            element.get_pattern::<UITogglePattern>().map_err(|_| cannot("be toggled"))?.toggle().map_err(fault)
        }
        UiAct::Select => {
            element.get_pattern::<UISelectionItemPattern>().map_err(|_| cannot("be selected"))?.select().map_err(fault)
        }
        UiAct::Expand => {
            element.get_pattern::<UIExpandCollapsePattern>().map_err(|_| cannot("expand"))?.expand().map_err(fault)
        }
        UiAct::Collapse => {
            element.get_pattern::<UIExpandCollapsePattern>().map_err(|_| cannot("collapse"))?.collapse().map_err(fault)
        }
        UiAct::Focus => element.set_focus().map_err(fault),
        UiAct::ScrollIntoView => {
            let item = element.get_pattern::<UIScrollItemPattern>().map_err(|_| cannot("be scrolled to"))?;
            item.scroll_into_view().map_err(fault)
        }
    }
}

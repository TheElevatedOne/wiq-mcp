//! Reads requests from the port and answers each one on a thread of its own.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use qemu_mcp_proto::{Decoder, Fault, Frame, MAX_HEADER, MAX_PAYLOAD, Op, PROTOCOL, VERSION, encode};
use serde::Serialize;
use serde_json::Value;

use crate::port::Port;
use crate::{files, input, jobs, launch, ocr, state, system, tunnel, ui, update, window};

/// A file may come faster than the disk takes it.
const MOST_WAITING: usize = 64 << 20;

/// Nothing else is answered while a file waits for its disk, or for a network drive that is gone.
const DISK_PATIENCE: Duration = Duration::from_secs(20);

/// After this time of refused writes nobody is there who could want an answer.
const HOST_PATIENCE: Duration = Duration::from_secs(2);

pub type Answer = Result<Value, Fault>;

pub fn fault(message: impl ToString) -> Fault {
    Fault { message: message.to_string(), hint: None }
}

pub fn fault_with(message: impl ToString, hint: impl ToString) -> Fault {
    Fault { message: message.to_string(), hint: Some(hint.to_string()) }
}

pub fn value(value: impl Serialize) -> Answer {
    serde_json::to_value(value).map_err(fault)
}

struct Running {
    bytes: Option<Sender<Vec<u8>>>,
    /// How many of them the handler has not taken yet.
    waiting: Arc<AtomicUsize>,
    is_file: bool,
    cancelled: Arc<AtomicBool>,
    /// Interrupts what the handler waits for.
    stop: Option<Box<dyn FnOnce() + Send>>,
}

impl Running {
    fn cancel(self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(stop) = self.stop {
            stop();
        }
    }
}

struct Link {
    port: Port,
    writing: Mutex<()>,
    running: Mutex<HashMap<u64, Running>>,
}

impl Link {
    fn running(&self) -> MutexGuard<'_, HashMap<u64, Running>> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn send(&self, frame: &Frame) -> Result<(), Fault> {
        self.send_bytes(&encode(frame))
    }

    fn send_bytes(&self, bytes: &[u8]) -> Result<(), Fault> {
        let _one_at_a_time = self.writing.lock().unwrap_or_else(|e| e.into_inner());
        self.port.write_all(bytes, HOST_PATIENCE).map_err(fault)
    }

    fn cancel_all(&self) {
        let all: Vec<Running> = self.running().drain().map(|(_, running)| running).collect();
        all.into_iter().for_each(Running::cancel);
    }

    /// Keeps the memory small when the host is faster than the disk. A program behind a
    /// tunnel may never take its bytes, so it does not hold up the other requests.
    fn wait_for_the_disk(&self, id: u64) {
        let mut last = 0;
        let mut since = Instant::now();
        loop {
            let waiting = self.running().get(&id).filter(|r| r.is_file).map(|r| r.waiting.load(Ordering::Acquire));
            match waiting {
                Some(now) if now > MOST_WAITING => {
                    if now != last {
                        (last, since) = (now, Instant::now());
                    }
                }
                _ => return,
            }
            if since.elapsed() > DISK_PATIENCE {
                let running = self.running().remove(&id);
                running.into_iter().for_each(Running::cancel);
                let _ = self.send(&Frame::Failed { id, fault: fault("the disk of the guest takes nothing any more") });
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

/// One request, as its handler sees it.
pub struct Call {
    id: u64,
    link: Arc<Link>,
    incoming: Receiver<Vec<u8>>,
    waiting: Arc<AtomicUsize>,
    cancelled: Arc<AtomicBool>,
}

impl Call {
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Runs `stop` when the host cancels, for handlers that wait for something else.
    pub fn on_cancel(&self, stop: impl FnOnce() + Send + 'static) {
        let mut all = self.link.running();
        if let Some(running) = all.get_mut(&self.id) {
            running.stop = Some(Box::new(stop));
            return;
        }
        drop(all);
        stop();
    }

    /// The next bytes from the host. `None` when it has sent all of them or has gone.
    pub fn next_bytes(&self) -> Option<Vec<u8>> {
        let bytes = self.incoming.recv().ok()?;
        self.waiting.fetch_sub(bytes.len(), Ordering::AcqRel);
        (!self.is_cancelled()).then_some(bytes)
    }

    pub fn send(&self, bytes: &[u8]) -> Result<(), Fault> {
        self.sender().send(bytes)
    }

    /// For a second thread that also sends.
    pub fn sender(&self) -> ByteSender {
        ByteSender { id: self.id, link: self.link.clone(), cancelled: self.cancelled.clone() }
    }
}

#[derive(Clone)]
pub struct ByteSender {
    id: u64,
    link: Arc<Link>,
    cancelled: Arc<AtomicBool>,
}

impl ByteSender {
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub fn send(&self, bytes: &[u8]) -> Result<(), Fault> {
        for part in bytes.chunks(MAX_PAYLOAD / 4) {
            if self.cancelled.load(Ordering::Acquire) {
                return Err(fault("cancelled"));
            }
            self.link.send(&Frame::Data { id: self.id, end: false, bytes: part.to_vec() })?;
        }
        Ok(())
    }

    /// Nobody wants the bytes of the host any more, so `next_bytes` ends.
    pub fn end_input(&self) {
        if let Some(running) = self.link.running().get_mut(&self.id) {
            running.bytes = None;
        }
    }
}

/// Serves the port until it disappears. A host that disconnects is no reason to stop.
pub fn run(port: Port) {
    let link = Arc::new(Link { port, writing: Mutex::new(()), running: Mutex::default() });
    let mut decoder = Decoder::default();
    let mut buffer = vec![0; 256 * 1024];
    let mut failures = 0;
    // Tells a host that still waits for answers of an earlier helper that they will not come.
    let hello = encode(&Frame::Hello { protocol: PROTOCOL, version: VERSION.into(), nonce: 0 });
    let _ = link.port.write_all(&hello, Duration::ZERO);
    while failures < 10 {
        match link.port.read(&mut buffer) {
            Ok(Some(n)) => {
                failures = 0;
                decoder.push(&buffer[..n]);
                while let Some(frame) = decoder.next_frame() {
                    receive(&link, frame);
                }
            }
            silence => {
                // The next host knows nothing of the requests of this one, and the rest of
                // its last message will never come.
                link.cancel_all();
                decoder = Decoder::default();
                failures += u32::from(silence.is_err());
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn receive(link: &Arc<Link>, frame: Frame) {
    match frame {
        Frame::Hello { nonce, .. } => {
            // A new host does not know the requests of the old one.
            link.cancel_all();
            let _ = link.send(&Frame::Hello { protocol: PROTOCOL, version: VERSION.into(), nonce });
        }
        Frame::Request { id, op } => {
            let (bytes, incoming) = channel();
            let (cancelled, waiting) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicUsize::new(0)));
            let is_file = matches!(op, Op::FileWrite { .. } | Op::Update { .. });
            let running = Running {
                bytes: Some(bytes),
                waiting: waiting.clone(),
                is_file,
                cancelled: cancelled.clone(),
                stop: None,
            };
            link.running().insert(id, running);
            let call = Call { id, link: link.clone(), incoming, waiting, cancelled };
            if let Err(e) = std::thread::Builder::new().spawn(move || serve(&call, op)) {
                link.running().remove(&id);
                let _ = link.send(&Frame::Failed { id, fault: fault(e) });
            }
        }
        Frame::Data { id, end, bytes } => {
            link.wait_for_the_disk(id);
            if let Some(running) = link.running().get_mut(&id) {
                if let Some(to) = &running.bytes
                    && !bytes.is_empty()
                {
                    running.waiting.fetch_add(bytes.len(), Ordering::AcqRel);
                    let _ = to.send(bytes);
                }
                if end {
                    running.bytes = None;
                }
            }
        }
        Frame::Cancel { id } => {
            let running = link.running().remove(&id);
            if let Some(running) = running {
                running.cancel();
            }
        }
        Frame::Reply { .. } | Frame::Failed { .. } => {}
    }
}

fn serve(call: &Call, op: Op) {
    let id = call.id;
    let name = format!("{op:?}");
    let name = name.split([' ', '{']).next().unwrap_or_default().to_owned();
    let answer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| answer(call, op)));
    let answer = answer.unwrap_or_else(|_| Err(fault(format!("the helper crashed during {name}"))));
    call.link.running().remove(&id);
    if call.is_cancelled() {
        return;
    }
    let mut bytes = encode(&match answer {
        Ok(value) => Frame::Reply { id, value },
        Err(fault) => Frame::Failed { id, fault },
    });
    if bytes.len() > MAX_HEADER {
        bytes = encode(&Frame::Failed { id, fault: fault(format!("the answer to {name} is too large")) });
    }
    let _ = call.link.send_bytes(&bytes);
}

fn answer(call: &Call, op: Op) -> Answer {
    let needs_the_screen = matches!(
        op,
        Op::Windows
            | Op::WindowAct { .. }
            | Op::UiTree { .. }
            | Op::UiAct { .. }
            | Op::Ocr { .. }
            | Op::TypeText { .. }
    );
    if needs_the_screen && let Some(what) = window::covered_by() {
        return Err(fault_with(what, "use screenshot, and keyboard with via=host"));
    }
    match op {
        Op::Info => value(system::info()),
        Op::SetClock { unix_ms } => system::set_clock(unix_ms),
        Op::JobStart { command, args, shell, limited, cwd, env } => {
            jobs::start(command, args, shell, limited, cwd, env)
        }
        Op::JobWait { job, wait_ms } => jobs::wait(call, job, wait_ms),
        Op::JobOutput { job, offset } => jobs::output(call, job, offset),
        Op::JobKill { job } => jobs::kill(job),
        Op::JobList => jobs::list(),
        Op::Launch { program, args, cwd, env, limited, window_wait_ms } => {
            launch::launch(call, launch::What { program, args, cwd, env }, limited, window_wait_ms)
        }
        Op::Windows => value(window::list()),
        Op::WindowAct { hwnd, act } => window::act(hwnd, act),
        Op::UiTree { hwnd, depth, filter, max } => ui::tree(hwnd, depth, filter, max),
        Op::UiAct { reference, act, value } => ui::act(reference, act, value),
        Op::Ocr { area } => ocr::read(area),
        Op::TypeText { text, paste } => input::type_text(call, &text, paste),
        Op::ClipboardGet => input::clipboard_get(),
        Op::ClipboardSet { text } => input::clipboard_set(&text),
        Op::FileRead { path, offset, max } => files::read(call, &path, offset, max),
        Op::FileWrite { path } => files::write(call, &path),
        Op::FileList { path, pattern, recursive, max } => files::list(call, &path, pattern.as_deref(), recursive, max),
        Op::State { folders, registry } => state::record(call, &folders, &registry),
        Op::TcpOpen { port } => tunnel::tcp(call, port),
        Op::PipeOpen { program, args, cwd } => tunnel::pipe(call, &program, &args, cwd.as_deref()),
        Op::Update { sha256 } => update::update(call, &sha256),
    }
}

//! Reads requests from the port and answers each one on a thread of its own.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use qemu_mcp_proto::{Decoder, Fault, Frame, MAX_PAYLOAD, Op, PROTOCOL, VERSION, encode};
use serde::Serialize;
use serde_json::Value;

use crate::port::Port;
use crate::{files, input, jobs, launch, ocr, state, system, tunnel, ui, update, window};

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
    cancelled: Arc<AtomicBool>,
}

struct Link {
    port: Port,
    writing: Mutex<()>,
    running: Mutex<HashMap<u64, Running>>,
}

impl Link {
    fn send(&self, frame: &Frame) -> Result<(), Fault> {
        let _one_at_a_time = self.writing.lock().unwrap_or_else(|e| e.into_inner());
        self.port.write_all(&encode(frame)).map_err(fault)
    }

    fn cancel_all(&self) {
        for (_, running) in self.running.lock().unwrap().drain() {
            running.cancelled.store(true, Ordering::Release);
        }
    }
}

/// One request, as its handler sees it.
pub struct Call {
    id: u64,
    link: Arc<Link>,
    /// Bytes from the host. Ends when the host has sent all of them or has gone.
    pub incoming: Receiver<Vec<u8>>,
    pub cancelled: Arc<AtomicBool>,
}

impl Call {
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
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
    pub fn send(&self, bytes: &[u8]) -> Result<(), Fault> {
        for part in bytes.chunks(MAX_PAYLOAD / 4) {
            if self.cancelled.load(Ordering::Acquire) {
                return Err(fault("cancelled"));
            }
            self.link.send(&Frame::Data { id: self.id, end: false, bytes: part.to_vec() })?;
        }
        Ok(())
    }
}

/// Serves the port until it disappears. A host that disconnects is no reason to stop.
pub fn run(port: Port) {
    let link = Arc::new(Link { port, writing: Mutex::new(()), running: Mutex::default() });
    let mut decoder = Decoder::default();
    let mut buffer = vec![0; 256 * 1024];
    let mut failures = 0;
    // Tells a host that still waits for answers of an earlier helper that they will not come.
    let _ = link.send(&Frame::Hello { protocol: PROTOCOL, version: VERSION.into(), nonce: 0 });
    while failures < 40 {
        match link.port.read(&mut buffer) {
            Ok(0) | Err(_) => {
                failures += 1;
                std::thread::sleep(Duration::from_millis(250));
                continue;
            }
            Ok(n) => {
                failures = 0;
                decoder.push(&buffer[..n]);
            }
        }
        while let Some(frame) = decoder.next_frame() {
            receive(&link, frame);
        }
    }
    link.cancel_all();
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
            let cancelled = Arc::new(AtomicBool::new(false));
            let running = Running { bytes: Some(bytes), cancelled: cancelled.clone() };
            link.running.lock().unwrap().insert(id, running);
            let call = Call { id, link: link.clone(), incoming, cancelled };
            let link = link.clone();
            std::thread::spawn(move || {
                let name = format!("{op:?}");
                let answer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| answer(&call, op)));
                let answer = answer.unwrap_or_else(|_| {
                    let name = name.split([' ', '{']).next().unwrap_or_default().to_owned();
                    Err(fault(format!("the helper crashed during {name}")))
                });
                link.running.lock().unwrap().remove(&id);
                if call.is_cancelled() {
                    return;
                }
                let _ = link.send(&match answer {
                    Ok(value) => Frame::Reply { id, value },
                    Err(fault) => Frame::Failed { id, fault },
                });
            });
        }
        Frame::Data { id, end, bytes } => {
            if let Some(running) = link.running.lock().unwrap().get_mut(&id) {
                if let Some(to) = &running.bytes
                    && !bytes.is_empty()
                {
                    let _ = to.send(bytes);
                }
                if end {
                    running.bytes = None;
                }
            }
        }
        Frame::Cancel { id } => {
            if let Some(running) = link.running.lock().unwrap().remove(&id) {
                running.cancelled.store(true, Ordering::Release);
            }
        }
        Frame::Reply { .. } | Frame::Failed { .. } => {}
    }
}

fn answer(call: &Call, op: Op) -> Answer {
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
            launch::launch(call, launch::What { program, args, cwd, env, limited }, window_wait_ms)
        }
        Op::Windows => value(window::list()),
        Op::WindowAct { hwnd, act } => window::act(hwnd, act),
        Op::UiTree { hwnd, depth, filter, max } => ui::tree(hwnd, depth, filter, max),
        Op::UiAct { reference, act, value } => ui::act(reference, act, value),
        Op::Ocr { area } => ocr::read(area),
        Op::TypeText { text } => input::type_text(&text),
        Op::ClipboardGet => input::clipboard_get(),
        Op::ClipboardSet { text } => input::clipboard_set(&text),
        Op::FileRead { path, offset, max } => files::read(call, &path, offset, max),
        Op::FileWrite { path } => files::write(call, &path),
        Op::FileList { path, pattern, recursive, max } => files::list(&path, pattern.as_deref(), recursive, max),
        Op::State { folders, registry } => state::record(call, &folders, &registry),
        Op::TcpOpen { port } => tunnel::tcp(call, port),
        Op::PipeOpen { program, args, cwd } => tunnel::pipe(call, &program, &args, cwd.as_deref()),
        Op::Update { sha256 } => update::update(call, &sha256),
    }
}

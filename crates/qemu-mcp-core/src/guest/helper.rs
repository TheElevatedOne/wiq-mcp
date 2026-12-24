//! Host side of the connection to `qemu-mcp-guest.exe`.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use qemu_mcp_proto::{Decoder, Frame, MAX_PAYLOAD, Op, PROTOCOL, VERSION, encode};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use crate::backend::ChannelIo;
use crate::reply::hinted;

type Waiting = Arc<Mutex<HashMap<u64, mpsc::UnboundedSender<Frame>>>>;

pub struct Helper {
    outgoing: mpsc::Sender<Vec<u8>>,
    waiting: Waiting,
    next_id: AtomicU64,
    alive: Arc<AtomicBool>,
    close: Box<dyn Fn() + Send + Sync>,
    pub version: String,
}

impl Drop for Helper {
    fn drop(&mut self) {
        (self.close)();
    }
}

impl Helper {
    /// Says hello until the helper answers. The port exists before the helper runs, so an
    /// open channel alone means nothing.
    pub async fn connect(io: ChannelIo, patience: Duration) -> Result<Arc<Self>> {
        let ChannelIo { mut reader, mut writer, close } = io;
        let waiting: Waiting = Arc::default();
        let alive = Arc::new(AtomicBool::new(true));
        let nonce = random();
        let (hello_tx, hello_rx) = oneshot::channel();

        let (outgoing, mut queue) = mpsc::channel::<Vec<u8>>(16);
        let writing = alive.clone();
        std::thread::spawn(move || {
            while let Some(bytes) = queue.blocking_recv() {
                if writer.write_all(&bytes).is_err() {
                    writing.store(false, Ordering::Release);
                    break;
                }
            }
        });

        let (reading, pending) = (alive.clone(), waiting.clone());
        std::thread::spawn(move || {
            let mut decoder = Decoder::default();
            let mut buffer = vec![0; 256 * 1024];
            let mut hello = Some(hello_tx);
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => decoder.push(&buffer[..n]),
                }
                while let Some(frame) = decoder.next_frame() {
                    let id = match &frame {
                        Frame::Hello { protocol, version, nonce: echoed } if *echoed == nonce => {
                            if let Some(hello) = hello.take() {
                                let _ = hello.send((*protocol, version.clone()));
                            }
                            continue;
                        }
                        Frame::Reply { id, .. } | Frame::Failed { id, .. } | Frame::Data { id, .. } => *id,
                        _ => continue,
                    };
                    let mut waiting = pending.lock().unwrap();
                    let last = matches!(frame, Frame::Reply { .. } | Frame::Failed { .. });
                    if let Some(to) = waiting.get(&id) {
                        let _ = to.send(frame);
                    }
                    if last {
                        waiting.remove(&id);
                    }
                }
            }
            reading.store(false, Ordering::Release);
            pending.lock().unwrap().clear();
        });

        let mut link = Self {
            outgoing,
            waiting,
            // Answers to an earlier connection may still arrive; their numbers must not match.
            next_id: AtomicU64::new(random() >> 1),
            alive,
            close,
            version: String::new(),
        };
        let deadline = Instant::now() + patience;
        let mut hello_rx = hello_rx;
        loop {
            let hello = Frame::Hello { protocol: PROTOCOL, version: VERSION.into(), nonce };
            // The queue only fills up while nobody reads the port.
            let _ = link.outgoing.try_send(encode(&hello));
            match tokio::time::timeout(Duration::from_millis(700), &mut hello_rx).await {
                Ok(Ok((protocol, version))) => {
                    if protocol != PROTOCOL {
                        bail!("the helper speaks protocol {protocol}, this program {PROTOCOL}");
                    }
                    link.version = version;
                    return Ok(Arc::new(link));
                }
                Ok(Err(_)) => bail!("the channel to the helper was closed"),
                Err(_) if Instant::now() > deadline => bail!("the helper does not answer"),
                Err(_) => {}
            }
        }
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// One question, one answer.
    pub async fn ask<T: DeserializeOwned>(self: &Arc<Self>, op: Op) -> Result<T> {
        let mut exchange = self.open(op).await?;
        loop {
            if let Event::Done(value) = exchange.next().await? {
                return serde_json::from_value(value).context("unexpected answer from the helper");
            }
        }
    }

    /// A request with bytes in one or both directions.
    pub async fn open(self: &Arc<Self>, op: Op) -> Result<Exchange> {
        if !self.is_alive() {
            bail!("the connection to the helper is gone");
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::unbounded_channel();
        self.waiting.lock().unwrap().insert(id, tx);
        let exchange = Exchange { id, rx, link: self.clone(), done: false };
        self.send(&Frame::Request { id, op }).await?;
        Ok(exchange)
    }

    async fn send(&self, frame: &Frame) -> Result<()> {
        self.outgoing.send(encode(frame)).await.map_err(|_| anyhow!("the connection to the helper is gone"))
    }
}

pub enum Event {
    Bytes(Vec<u8>),
    /// The guest sends no more bytes.
    End,
    Done(Value),
}

pub struct Exchange {
    id: u64,
    rx: mpsc::UnboundedReceiver<Frame>,
    link: Arc<Helper>,
    done: bool,
}

impl Exchange {
    pub async fn next(&mut self) -> Result<Event> {
        let frame = self.rx.recv().await;
        match frame {
            Some(Frame::Data { end: true, bytes, .. }) if bytes.is_empty() => Ok(Event::End),
            Some(Frame::Data { bytes, .. }) => Ok(Event::Bytes(bytes)),
            Some(Frame::Reply { value, .. }) => {
                self.done = true;
                Ok(Event::Done(value))
            }
            Some(Frame::Failed { fault, .. }) => {
                self.done = true;
                Err(match fault.hint {
                    Some(hint) => hinted(fault.message, hint),
                    None => anyhow!(fault.message),
                })
            }
            _ => {
                self.done = true;
                bail!("the connection to the helper broke")
            }
        }
    }

    pub async fn send(&self, bytes: &[u8]) -> Result<()> {
        for part in bytes.chunks(MAX_PAYLOAD) {
            self.link.send(&Frame::Data { id: self.id, end: false, bytes: part.to_vec() }).await?;
        }
        Ok(())
    }

    pub async fn finish_sending(&self) -> Result<()> {
        self.link.send(&Frame::Data { id: self.id, end: true, bytes: Vec::new() }).await
    }
}

impl Drop for Exchange {
    fn drop(&mut self) {
        self.link.waiting.lock().unwrap().remove(&self.id);
        if !self.done {
            let _ = self.link.outgoing.try_send(encode(&Frame::Cancel { id: self.id }));
        }
    }
}

pub fn random() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    std::collections::hash_map::RandomState::new().build_hasher().finish()
}

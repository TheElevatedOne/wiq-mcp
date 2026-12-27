//! Host side of the connection to `qemu-mcp-guest.exe`.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use qemu_mcp_proto::{Decoder, Frame, MAX_PAYLOAD, Op, PROTOCOL, VERSION, encode};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use crate::backend::ChannelIo;
use crate::reply::hinted;

/// A helper that has not answered a question for this long is given up.
const SILENCE: Duration = Duration::from_secs(30);

/// So much from the guest may wait in memory for whoever takes it.
const MOST_BEHIND: usize = if cfg!(test) { 1 << 20 } else { 64 << 20 };

pub struct Helper {
    outgoing: mpsc::Sender<Vec<u8>>,
    line: Arc<Line>,
    next_id: AtomicU64,
    close: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub version: String,
}

/// Where the answers to one request go.
struct Taker {
    to: mpsc::UnboundedSender<Frame>,
    /// Bytes that it has not taken yet.
    behind: Arc<AtomicUsize>,
    /// The bytes go to a program on this computer, which may never read them.
    is_tunnel: bool,
}

/// What the threads of one connection share.
struct Line {
    waiting: Mutex<HashMap<u64, Taker>>,
    /// Why the connection has ended.
    ended: Mutex<Option<&'static str>>,
    /// When something came from the guest for the last time.
    heard: Mutex<Instant>,
}

impl Line {
    /// Nobody gets an answer any more. The first reason counts.
    fn end(&self, why: &'static str) {
        self.ended.lock().unwrap().get_or_insert(why);
        self.waiting.lock().unwrap().clear();
    }

    fn why_ended(&self) -> Option<&'static str> {
        *self.ended.lock().unwrap()
    }

    fn wait_for(&self, id: u64, is_tunnel: bool) -> Result<(mpsc::UnboundedReceiver<Frame>, Arc<AtomicUsize>)> {
        let (to, rx) = mpsc::unbounded_channel();
        let behind = Arc::new(AtomicUsize::new(0));
        // Under the lock, so that `end` either sees the entry or has already set the reason.
        let mut waiting = self.waiting.lock().unwrap();
        if let Some(why) = self.why_ended() {
            bail!(why);
        }
        waiting.insert(id, Taker { to, behind: behind.clone(), is_tunnel });
        Ok((rx, behind))
    }

    fn hand_over(&self, id: u64, frame: Frame) {
        let size = if let Frame::Data { bytes, .. } = &frame { bytes.len() } else { 0 };
        loop {
            let mut waiting = self.waiting.lock().unwrap();
            let Some(taker) = waiting.get(&id) else { return };
            let behind = taker.behind.load(Ordering::Acquire);
            if taker.is_tunnel && behind > 4 * MOST_BEHIND {
                // Waiting for a program that does not read could hold up everything for ever.
                waiting.remove(&id);
                return;
            }
            if taker.is_tunnel || behind <= MOST_BEHIND {
                taker.behind.fetch_add(size, Ordering::AcqRel);
                let is_last = matches!(frame, Frame::Reply { .. } | Frame::Failed { .. });
                let _ = taker.to.send(frame);
                if is_last {
                    waiting.remove(&id);
                }
                return;
            }
            // The disk of this computer is slower than the guest, so the guest has to wait.
            drop(waiting);
            std::thread::sleep(Duration::from_millis(2));
            *self.heard.lock().unwrap() = Instant::now();
        }
    }

    /// Hands out what comes from the guest until the connection ends. Returns why it did.
    fn read(&self, mut from: impl Read, nonce: u64, hello: oneshot::Sender<(u32, String)>) -> &'static str {
        let mut decoder = Decoder::default();
        let mut buffer = vec![0; 256 * 1024];
        let mut hello = Some(hello);
        loop {
            match from.read(&mut buffer) {
                Ok(0) | Err(_) => return "the connection to the helper broke",
                Ok(n) => decoder.push(&buffer[..n]),
            }
            *self.heard.lock().unwrap() = Instant::now();
            while let Some(frame) = decoder.next_frame() {
                let id = match &frame {
                    Frame::Hello { protocol, version, nonce: echoed } if *echoed == nonce => {
                        if let Some(hello) = hello.take() {
                            let _ = hello.send((*protocol, version.clone()));
                        }
                        continue;
                    }
                    Frame::Hello { nonce: 0, .. } if hello.is_none() => {
                        return "the helper was started anew, and what it was doing for this call is lost";
                    }
                    Frame::Reply { id, .. } | Frame::Failed { id, .. } | Frame::Data { id, .. } => *id,
                    _ => continue,
                };
                self.hand_over(id, frame);
            }
        }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        self.hang_up("nobody uses the connection to the helper any more");
    }
}

impl Helper {
    /// Says hello until the helper answers. The port exists before the helper runs, so an
    /// open channel alone means nothing.
    pub async fn connect(io: ChannelIo, patience: Duration) -> Result<Arc<Self>> {
        let ChannelIo { reader, mut writer, close } = io;
        let line =
            Arc::new(Line { waiting: Mutex::default(), ended: Mutex::default(), heard: Mutex::new(Instant::now()) });
        let nonce = random();
        let (hello_tx, mut hello_rx) = oneshot::channel();

        let (outgoing, mut queue) = mpsc::channel::<Vec<u8>>(16);
        let writing = line.clone();
        std::thread::spawn(move || {
            while let Some(bytes) = queue.blocking_recv() {
                if writer.write_all(&bytes).is_err() {
                    writing.end("the connection to the helper broke");
                    break;
                }
            }
        });
        let reading = line.clone();
        std::thread::spawn(move || reading.end(reading.read(reader, nonce, hello_tx)));

        let mut link = Self {
            outgoing,
            line,
            // Answers to an earlier connection may still arrive; their numbers must not match.
            next_id: AtomicU64::new(random() >> 1),
            close: Mutex::new(Some(close)),
            version: String::new(),
        };
        let deadline = Instant::now() + patience;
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
                    let link = Arc::new(link);
                    tokio::spawn(watch(Arc::downgrade(&link)));
                    return Ok(link);
                }
                Ok(Err(_)) => bail!("the channel to the helper was closed"),
                Err(_) if Instant::now() > deadline => bail!("the helper does not answer"),
                Err(_) => {}
            }
        }
    }

    pub fn is_alive(&self) -> bool {
        self.line.why_ended().is_none()
    }

    /// Ends the connection, also for everybody who still uses it. Does not wait for long,
    /// because closing can take as long as the guest hangs.
    pub async fn close(&self) {
        if let Some(closed) = self.hang_up("the connection to the helper was closed") {
            let _ = tokio::time::timeout(Duration::from_secs(3), closed).await;
        }
    }

    fn hang_up(&self, why: &'static str) -> Option<oneshot::Receiver<()>> {
        self.line.end(why);
        let close = self.close.lock().unwrap().take()?;
        let (done, closed) = oneshot::channel();
        std::thread::spawn(move || {
            close();
            let _ = done.send(());
        });
        Some(closed)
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
        let id = self.new_id();
        let is_tunnel = matches!(op, Op::TcpOpen { .. } | Op::PipeOpen { .. });
        let (rx, behind) = self.line.wait_for(id, is_tunnel)?;
        let exchange = Exchange { id, rx, behind, link: self.clone(), done: false };
        self.send(&Frame::Request { id, op }).await?;
        Ok(exchange)
    }

    fn new_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    async fn send(&self, frame: &Frame) -> Result<()> {
        self.outgoing.send(encode(frame)).await.map_err(|_| self.broken())
    }

    fn broken(&self) -> anyhow::Error {
        anyhow!(self.line.why_ended().unwrap_or("the connection to the helper broke"))
    }
}

/// A guest that hangs or has crashed closes no connection, and whoever waits for an answer
/// would do so for ever. So a helper that says nothing is asked something that costs nothing.
async fn watch(link: Weak<Helper>) {
    let mut asked: Option<Instant> = None;
    loop {
        tokio::time::sleep(Duration::from_secs(3)).await;
        let Some(link) = link.upgrade().filter(|l| l.is_alive()) else { return };
        let heard = *link.line.heard.lock().unwrap();
        asked = asked.filter(|at| *at > heard);
        match asked {
            Some(at) if at.elapsed() > SILENCE => {
                link.hang_up("the helper does not answer any more. Take a screenshot to see the state of the guest");
                return;
            }
            Some(_) => {}
            None if heard.elapsed() > Duration::from_secs(5) && !link.line.waiting.lock().unwrap().is_empty() => {
                // A queue that is full because the guest does not read counts as asked as well.
                let _ = link.outgoing.try_send(encode(&Frame::Request { id: link.new_id(), op: Op::JobList }));
                asked = Some(Instant::now());
            }
            None => {}
        }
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
    behind: Arc<AtomicUsize>,
    link: Arc<Helper>,
    done: bool,
}

impl Exchange {
    pub async fn next(&mut self) -> Result<Event> {
        let frame = self.rx.recv().await;
        self.event(frame)
    }

    /// What has already arrived, for a sender that wants to know whether to go on.
    pub fn arrived(&mut self) -> Result<Option<Event>> {
        match self.rx.try_recv() {
            Err(mpsc::error::TryRecvError::Empty) => Ok(None),
            frame => self.event(frame.ok()).map(Some),
        }
    }

    fn event(&mut self, frame: Option<Frame>) -> Result<Event> {
        match frame {
            Some(Frame::Data { end: true, bytes, .. }) if bytes.is_empty() => Ok(Event::End),
            Some(Frame::Data { bytes, .. }) => {
                self.behind.fetch_sub(bytes.len(), Ordering::AcqRel);
                Ok(Event::Bytes(bytes))
            }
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
            None if !self.done && self.link.is_alive() => bail!("too much of what the guest sent was not taken"),
            _ => {
                self.done = true;
                Err(self.link.broken())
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
        self.link.line.waiting.lock().unwrap().remove(&self.id);
        if self.done {
            return;
        }
        let cancel = encode(&Frame::Cancel { id: self.id });
        if let Err(mpsc::error::TrySendError::Full(cancel)) = self.link.outgoing.try_send(cancel) {
            // The guest is behind with reading. It still has to hear this, or it would go on
            // with something that nobody wants. This ends when it reads or is given up.
            let outgoing = self.link.outgoing.clone();
            std::thread::spawn(move || outgoing.blocking_send(cancel));
        }
    }
}

pub fn random() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    std::collections::hash_map::RandomState::new().build_hasher().finish()
}

#[cfg(test)]
mod tests {
    use std::net::Shutdown;
    use std::os::unix::net::UnixStream;

    use tokio::time::timeout;

    use super::*;

    /// The side of the guest, played by the test.
    struct Guest {
        stream: UnixStream,
        decoder: Decoder,
    }

    impl Guest {
        fn next(&mut self) -> Frame {
            let mut buffer = vec![0; 256 * 1024];
            loop {
                if let Some(frame) = self.decoder.next_frame() {
                    return frame;
                }
                let n = self.stream.read(&mut buffer).unwrap();
                assert!(n > 0, "the host has gone");
                self.decoder.push(&buffer[..n]);
            }
        }

        fn send(&mut self, frame: &Frame) {
            self.stream.write_all(&encode(frame)).unwrap();
        }
    }

    async fn connected() -> (Arc<Helper>, Guest) {
        let (host, stream) = UnixStream::pair().unwrap();
        let (reader, closing) = (host.try_clone().unwrap(), host.try_clone().unwrap());
        let close = move || drop(closing.shutdown(Shutdown::Both));
        let io = ChannelIo { reader: Box::new(reader), writer: Box::new(host), close: Box::new(close) };
        let mut guest = Guest { stream, decoder: Decoder::default() };
        let answer = std::thread::spawn(move || {
            let hello = guest.next();
            guest.send(&hello);
            guest
        });
        let helper = Helper::connect(io, Duration::from_secs(5)).await.unwrap();
        (helper, answer.join().unwrap())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancel_arrives_although_the_guest_is_behind() {
        let (helper, mut guest) = connected().await;
        let exchange = helper.open(Op::FileWrite { path: "x".into() }).await.unwrap();
        let id = exchange.id;
        let block = vec![0; MAX_PAYLOAD];
        while timeout(Duration::from_millis(100), exchange.send(&block)).await.is_ok() {}
        drop(exchange);
        let heard = tokio::task::spawn_blocking(move || {
            loop {
                if let Frame::Cancel { id } = guest.next() {
                    return id;
                }
            }
        });
        assert_eq!(timeout(Duration::from_secs(10), heard).await.unwrap().unwrap(), id);
    }

    /// Sends 32 blocks for a request and counts those that it could get rid of.
    fn flood(mut guest: Guest, id: u64) -> (Arc<AtomicUsize>, std::thread::JoinHandle<Guest>) {
        let sent = Arc::new(AtomicUsize::new(0));
        let count = sent.clone();
        let thread = std::thread::spawn(move || {
            for _ in 0..32 {
                guest.send(&Frame::Data { id, end: false, bytes: vec![7; MOST_BEHIND / 2] });
                count.fetch_add(1, Ordering::Relaxed);
            }
            guest.send(&Frame::Reply { id, value: Value::Null });
            guest
        });
        (sent, thread)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_slow_disk_holds_the_guest_back() {
        let (helper, guest) = connected().await;
        let mut file = helper.open(Op::FileRead { path: "x".into(), offset: 0, max: None }).await.unwrap();
        let (sent, guest) = flood(guest, file.id);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!((3..8).contains(&sent.load(Ordering::Relaxed)), "{sent:?} blocks");
        let mut size = 0;
        while let Event::Bytes(bytes) = file.next().await.unwrap() {
            size += bytes.len();
        }
        assert_eq!(size, 16 * MOST_BEHIND);
        guest.join().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_tunnel_that_nobody_reads_does_not_hold_up_the_rest() {
        let (helper, guest) = connected().await;
        let mut tunnel = helper.open(Op::TcpOpen { port: 80 }).await.unwrap();
        let (_, guest) = flood(guest, tunnel.id);
        let mut guest = tokio::task::spawn_blocking(|| guest.join().unwrap()).await.unwrap();
        let mut other = helper.open(Op::Info).await.unwrap();
        guest.send(&Frame::Reply { id: other.id, value: Value::Null });
        assert!(matches!(other.next().await, Ok(Event::Done(_))));
        let mut size = 0;
        let error = loop {
            match tunnel.next().await {
                Ok(Event::Bytes(bytes)) => size += bytes.len(),
                Ok(_) => panic!("the end is missing, so this must not look like one"),
                Err(e) => break e,
            }
        };
        assert!((4 * MOST_BEHIND..6 * MOST_BEHIND).contains(&size), "{size} bytes");
        assert!(error.to_string().contains("not taken"), "{error:#}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn open_requests_end_with_their_helper() {
        let (helper, mut guest) = connected().await;
        let mut waiting = helper.open(Op::Info).await.unwrap();
        guest.send(&Frame::Hello { protocol: PROTOCOL, version: VERSION.into(), nonce: 0 });
        let error = timeout(Duration::from_secs(5), waiting.next()).await.unwrap().err().unwrap();
        assert!(error.to_string().contains("started anew"), "{error:#}");
        assert!(!helper.is_alive());

        let (helper, _guest) = connected().await;
        let mut waiting = helper.open(Op::Info).await.unwrap();
        helper.close().await;
        let error = timeout(Duration::from_secs(5), waiting.next()).await.unwrap().err().unwrap();
        assert!(error.to_string().contains("was closed"), "{error:#}");
        assert!(helper.open(Op::Info).await.is_err());
    }
}

use serde::{Deserialize, Serialize};

use crate::{Fault, Op};

const MAGIC: [u8; 4] = *b"QMf1";
const PREFIX: usize = 12;
const MAX_HEADER: usize = 16 << 20;
pub const MAX_PAYLOAD: usize = 1 << 20;

/// One message. `Data` carries bytes beside the header, everything else is JSON only.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Frame {
    /// Sent by the host after opening the port and answered with the same nonce.
    Hello {
        protocol: u32,
        version: String,
        nonce: u64,
    },
    Request {
        id: u64,
        op: Op,
    },
    Reply {
        id: u64,
        value: serde_json::Value,
    },
    Failed {
        id: u64,
        fault: Fault,
    },
    /// Bytes that belong to request `id`, in both directions. `end` closes the sender's side.
    Data {
        id: u64,
        #[serde(default)]
        end: bool,
        #[serde(skip)]
        bytes: Vec<u8>,
    },
    /// The host no longer waits for request `id`.
    Cancel {
        id: u64,
    },
}

pub fn encode(frame: &Frame) -> Vec<u8> {
    let header = serde_json::to_vec(frame).expect("frames always serialize");
    let payload: &[u8] = match frame {
        Frame::Data { bytes, .. } => bytes,
        _ => &[],
    };
    let mut out = Vec::with_capacity(PREFIX + header.len() + payload.len());
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&(header.len() as u32).to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&header);
    out.extend_from_slice(payload);
    out
}

#[derive(Default)]
pub struct Decoder {
    buffer: Vec<u8>,
}

impl Decoder {
    pub fn push(&mut self, bytes: &[u8]) {
        self.buffer.extend_from_slice(bytes);
    }

    /// Returns the next complete frame. Garbage in front of it is dropped.
    pub fn next_frame(&mut self) -> Option<Frame> {
        loop {
            let start = self.find_magic();
            if start > 0 {
                self.buffer.drain(..start);
            }
            if self.buffer.len() < PREFIX {
                return None;
            }
            let word = |at: usize| u32::from_le_bytes(self.buffer[at..at + 4].try_into().unwrap()) as usize;
            let (header, payload) = (word(4), word(8));
            if header > MAX_HEADER || payload > MAX_PAYLOAD {
                self.buffer.drain(..1);
                continue;
            }
            let end = PREFIX + header + payload;
            if self.buffer.len() < end {
                return None;
            }
            match serde_json::from_slice::<Frame>(&self.buffer[PREFIX..PREFIX + header]) {
                Ok(mut frame) => {
                    if let Frame::Data { bytes, .. } = &mut frame {
                        *bytes = self.buffer[PREFIX + header..end].to_vec();
                    }
                    self.buffer.drain(..end);
                    return Some(frame);
                }
                Err(_) => {
                    self.buffer.drain(..1);
                }
            }
        }
    }

    /// Position of the magic word, or of a tail that may become one.
    fn find_magic(&self) -> usize {
        let b = &self.buffer;
        (0..b.len()).find(|&i| MAGIC.starts_with(&b[i..b.len().min(i + 4)])).unwrap_or(b.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(id: u64, bytes: &[u8]) -> Frame {
        Frame::Data { id, end: false, bytes: bytes.to_vec() }
    }

    #[test]
    fn frames_survive_being_cut_into_bytes() {
        let mut decoder = Decoder::default();
        let mut seen = 0;
        let mut wire = encode(&data(7, b"hello"));
        wire.extend(encode(&Frame::Cancel { id: 8 }));
        for byte in wire {
            decoder.push(&[byte]);
            while let Some(frame) = decoder.next_frame() {
                match frame {
                    Frame::Data { id: 7, bytes, .. } => assert_eq!(bytes, b"hello"),
                    Frame::Cancel { id: 8 } => {}
                    other => panic!("{other:?}"),
                }
                seen += 1;
            }
        }
        assert_eq!(seen, 2);
    }

    #[test]
    fn the_rest_of_an_old_message_is_skipped() {
        let old = encode(&data(1, &[0; 100]));
        let mut decoder = Decoder::default();
        decoder.push(&old[40..]);
        decoder.push(b"QMf");
        decoder.push(&encode(&data(2, b"new")));
        assert!(matches!(decoder.next_frame(), Some(Frame::Data { id: 2, .. })));
        assert!(decoder.next_frame().is_none());
    }
}

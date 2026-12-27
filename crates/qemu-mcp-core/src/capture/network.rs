//! Whom the VM talked to, from a recording of its network (pcapng).

use std::collections::HashMap;
use std::io::{BufReader, Read};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;

use anyhow::{Result, bail};

use crate::reply::human_size;

/// Name service and what Windows shouts into the local network all the time.
const HOUSEKEEPING: [u16; 11] = [53, 67, 68, 123, 137, 138, 546, 547, 1900, 5353, 5355];
const SHOWN: usize = 25;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Server {
    address: IpAddr,
    port: u16,
    udp: bool,
}

#[derive(Debug, Default)]
struct Traffic {
    /// From DNS answers.
    names: HashMap<IpAddr, String>,
    /// Said by the client when it connected, which is better than DNS: many names share one address.
    said: HashMap<Server, String>,
    /// Connections by their two ends, sorted, and the end that was called.
    called: HashMap<[(IpAddr, u16); 2], (IpAddr, u16)>,
    bytes: HashMap<Server, u64>,
}

/// One line per server, the busiest first. Empty if there was nothing.
pub fn servers(path: &Path) -> Result<String> {
    let mut traffic = Traffic::default();
    read(BufReader::new(std::fs::File::open(path)?), |packet| {
        traffic.packet(packet);
    })?;
    Ok(traffic.describe())
}

/// Hands every Ethernet packet of a pcapng file to `each`.
fn read(mut file: impl Read, mut each: impl FnMut(&[u8])) -> Result<()> {
    const SECTION: u32 = 0x0a0d_0d0a;
    const INTERFACE: u32 = 1;
    const PACKET: u32 = 6;
    let mut ethernet = Vec::new();
    let mut body = Vec::new();
    loop {
        let mut head = [0; 8];
        match file.read_exact(&mut head) {
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            result => result?,
        }
        let kind = number(&head, 0).unwrap_or(0);
        let length = number(&head, 4).unwrap_or(0) as usize;
        if !(12..=1 << 26).contains(&length) || length % 4 != 0 {
            bail!("this is not a little-endian pcapng file");
        }
        body.resize(length - 8, 0);
        file.read_exact(&mut body)?;
        match kind {
            SECTION => ethernet.clear(),
            INTERFACE => ethernet.push(body.starts_with(&[1, 0])),
            PACKET => {
                let interface = number(&body, 0).unwrap_or(0) as usize;
                let size = number(&body, 12).unwrap_or(0) as usize;
                if let (Some(true), Some(packet)) = (ethernet.get(interface), body.get(20..20 + size)) {
                    each(packet);
                }
            }
            _ => {}
        }
    }
}

/// Little-endian, as in the file.
fn number(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

/// Big-endian, as on the wire.
fn short(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

impl Traffic {
    fn packet(&mut self, packet: &[u8]) -> Option<()> {
        let mut at = 12;
        while matches!(short(packet, at)?, 0x8100 | 0x88a8) {
            at += 4;
        }
        let ip = packet.get(at + 2..)?;
        let (from, to, protocol, inner) = match short(packet, at)? {
            0x0800 => {
                let head = usize::from(ip.first()? & 15) * 4;
                if short(ip, 6)? & 0x1fff != 0 {
                    return None;
                }
                let address = |at: usize| Some(IpAddr::from(<[u8; 4]>::try_from(ip.get(at..at + 4)?).ok()?));
                // Short packets are filled up to 60 bytes, so the length counts, not the end.
                let end = usize::from(short(ip, 2)?).clamp(head, ip.len().max(head));
                (address(12)?, address(16)?, *ip.get(9)?, ip.get(head..end)?)
            }
            0x86dd => {
                let address = |at: usize| Some(IpAddr::from(<[u8; 16]>::try_from(ip.get(at..at + 16)?).ok()?));
                (address(8)?, address(24)?, *ip.get(6)?, ip.get(40..)?)
            }
            _ => return None,
        };
        let udp = match protocol {
            6 => false,
            17 => true,
            _ => return None,
        };
        let (source, target) = ((from, short(inner, 0)?), (to, short(inner, 2)?));
        let content = inner.get(if udp { 8 } else { usize::from(inner.get(12)? >> 4) * 4 }..)?;
        if udp && source.1 == 53 {
            self.dns(content);
        }
        if [source.1, target.1].iter().any(|port| HOUSEKEEPING.contains(port)) || is_everybody(&to) {
            return None;
        }
        let mut ends = [source, target];
        ends.sort();
        if !udp {
            // SYN calls, SYN with ACK answers.
            match inner.get(13)? & 0x12 {
                0x02 => drop(self.called.insert(ends, target)),
                0x12 => drop(self.called.insert(ends, source)),
                _ => {}
            }
        }
        let lower = if source.1 < target.1 { source } else { target };
        let (address, port) = *self.called.entry(ends).or_insert(lower);
        let server = Server { address, port, udp };
        *self.bytes.entry(server).or_default() += packet.len() as u64;
        if (address, port) == target
            && let Some(name) = name_in_tls(content).or_else(|| name_in_http(content))
        {
            self.said.insert(server, name);
        }
        Some(())
    }

    fn dns(&mut self, message: &[u8]) -> Option<()> {
        let (questions, answers) = (short(message, 4)?, short(message, 6)?);
        let (asked, mut at) = dns_name(message, 12)?;
        at += 4;
        for _ in 1..questions {
            at = dns_name(message, at)?.1 + 4;
        }
        for _ in 0..answers {
            at = dns_name(message, at)?.1;
            let size = usize::from(short(message, at + 8)?);
            let data = message.get(at + 10..at + 10 + size)?;
            let address = match (short(message, at)?, size) {
                (1, 4) => Some(IpAddr::from(<[u8; 4]>::try_from(data).ok()?)),
                (28, 16) => Some(IpAddr::from(<[u8; 16]>::try_from(data).ok()?)),
                _ => None,
            };
            if let Some(address) = address {
                self.names.insert(address, asked.clone());
            }
            at += 10 + size;
        }
        Some(())
    }

    fn describe(&self) -> String {
        let mut list: Vec<(&Server, u64)> = self.bytes.iter().map(|(server, bytes)| (server, *bytes)).collect();
        list.sort_by_key(|(server, bytes)| (std::cmp::Reverse(*bytes), server.address, server.port));
        if list.is_empty() {
            return String::new();
        }
        let mut lines =
            vec![format!("Connections with {} server{}:", list.len(), if list.len() == 1 { "" } else { "s" })];
        for (server, bytes) in list.iter().take(SHOWN) {
            let name = self.said.get(server).or_else(|| self.names.get(&server.address)).map_or("", String::as_str);
            let place = std::net::SocketAddr::new(server.address, server.port);
            let protocol = if server.udp { "udp" } else { "tcp" };
            lines.push(format!("  {name}  {place} {protocol}  {}", human_size(*bytes)));
        }
        if list.len() > SHOWN {
            lines.push(format!("  … {} more", list.len() - SHOWN));
        }
        lines.join("\n")
    }
}

fn is_everybody(address: &IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => v4.is_multicast() || *v4 == Ipv4Addr::BROADCAST || v4.octets()[3] == 255,
        IpAddr::V6(v6) => v6.is_multicast() || *v6 == Ipv6Addr::UNSPECIFIED,
    }
}

/// The names come from the network, so only what can be a host name is let through.
fn host_name(bytes: &[u8]) -> Option<String> {
    let name = std::str::from_utf8(bytes).ok()?.trim_end_matches('.').to_ascii_lowercase();
    let fine =
        !name.is_empty() && name.len() < 254 && name.bytes().all(|b| b.is_ascii_alphanumeric() || b".-_:".contains(&b));
    fine.then_some(name)
}

/// The name at `at`, and where the message goes on behind it.
fn dns_name(message: &[u8], mut at: usize) -> Option<(String, usize)> {
    let (mut name, mut end) = (Vec::new(), None);
    for _ in 0..128 {
        let length = usize::from(*message.get(at)?);
        if length >= 0xc0 {
            end.get_or_insert(at + 2);
            at = usize::from(short(message, at)? & 0x3fff);
        } else if length == 0 {
            return Some((host_name(&name).unwrap_or_default(), end.unwrap_or(at + 1)));
        } else {
            name.extend_from_slice(message.get(at + 1..at + 1 + length)?);
            name.push(b'.');
            at += 1 + length;
        }
    }
    None
}

/// The server name in the first message of a TLS client.
fn name_in_tls(content: &[u8]) -> Option<String> {
    if *content.first()? != 0x16 || *content.get(5)? != 1 {
        return None;
    }
    // Record, handshake, version, random
    let mut at = 5 + 4 + 2 + 32;
    at += 1 + usize::from(*content.get(at)?);
    at += 2 + usize::from(short(content, at)?);
    at += 1 + usize::from(*content.get(at)?);
    at += 2;
    loop {
        let (kind, size) = (short(content, at)?, usize::from(short(content, at + 2)?));
        if kind == 0 {
            let length = usize::from(short(content, at + 7)?);
            return host_name(content.get(at + 9..at + 9 + length)?);
        }
        at += 4 + size;
    }
}

fn name_in_http(content: &[u8]) -> Option<String> {
    let methods: [&[u8]; 6] = [b"GET ", b"POST ", b"HEAD ", b"PUT ", b"CONNECT ", b"OPTIONS "];
    if !methods.iter().any(|m| content.starts_with(m)) {
        return None;
    }
    content.split(|b| *b == b'\n').find_map(|line| {
        let (key, value) = line.split_at_checked(5)?;
        key.eq_ignore_ascii_case(b"host:").then(|| host_name(value.trim_ascii()))?
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const VM: [u8; 4] = [192, 168, 122, 5];
    const DNS: [u8; 4] = [192, 168, 122, 1];
    const WEB: [u8; 4] = [104, 20, 23, 154];

    fn block(kind: u32, body: &[u8]) -> Vec<u8> {
        let mut body = body.to_vec();
        body.resize(body.len().next_multiple_of(4), 0);
        let length = (body.len() as u32 + 12).to_le_bytes();
        [&kind.to_le_bytes()[..], &length, &body, &length].concat()
    }

    fn ip(from: [u8; 4], to: [u8; 4], protocol: u8, inner: &[u8]) -> Vec<u8> {
        let size = (20 + inner.len() as u16).to_be_bytes();
        let mut packet = vec![0; 12];
        packet.extend([8, 0, 0x45, 0, size[0], size[1], 0, 0, 0, 0, 64, protocol, 0, 0]);
        packet.extend([from, to].concat());
        packet.extend(inner);
        packet.resize(packet.len().max(60), 0);
        packet
    }

    fn tcp(from: [u8; 4], to: [u8; 4], ports: (u16, u16), flags: u8, content: &[u8]) -> Vec<u8> {
        let mut inner = [ports.0.to_be_bytes(), ports.1.to_be_bytes()].concat();
        inner.extend([0, 0, 0, 0, 0, 0, 0, 0, 0x50, flags, 0, 0, 0, 0, 0, 0]);
        inner.extend(content);
        ip(from, to, 6, &inner)
    }

    fn pcapng(packets: &[Vec<u8>]) -> Vec<u8> {
        let mut file =
            block(0x0a0d_0d0a, &[0x4d, 0x3c, 0x2b, 0x1a, 1, 0, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255]);
        file.extend(block(1, &[1, 0, 0, 0, 0, 0, 0, 0]));
        for packet in packets {
            let size = (packet.len() as u32).to_le_bytes();
            file.extend(block(6, &[&[0; 12][..], &size, &size, packet].concat()));
        }
        file
    }

    fn read_all(packets: &[Vec<u8>]) -> Traffic {
        let mut traffic = Traffic::default();
        read(&pcapng(packets)[..], |packet| {
            traffic.packet(packet);
        })
        .unwrap();
        traffic
    }

    /// The answer to "example.com": an alias, then an address, with compressed names.
    fn dns_answer() -> Vec<u8> {
        let mut message = vec![0, 1, 0x81, 0x80, 0, 1, 0, 2, 0, 0, 0, 0];
        message.extend(b"\x07example\x03com\x00\x00\x01\x00\x01");
        message.extend(b"\xc0\x0c\x00\x05\x00\x01\x00\x00\x00\x3c\x00\x06\x03cdn\xc0\x14");
        message.extend(b"\xc0\x29\x00\x01\x00\x01\x00\x00\x00\x3c\x00\x04");
        message.extend(WEB);
        let size = (8 + message.len() as u16).to_be_bytes();
        ip(DNS, VM, 17, &[&[0, 53, 0xc0, 0, size[0], size[1], 0, 0][..], &message].concat())
    }

    #[test]
    fn a_connection_has_the_name_of_its_dns_answer() {
        let traffic = read_all(&[
            dns_answer(),
            tcp(VM, WEB, (50000, 60000), 0x02, b""),
            tcp(WEB, VM, (60000, 50000), 0x12, b""),
            tcp(WEB, VM, (60000, 50000), 0x10, b"data"),
        ]);
        assert_eq!(traffic.describe(), "Connections with 1 server:\n  example.com  104.20.23.154:60000 tcp  180 B");
    }

    #[test]
    fn the_name_that_the_client_said_counts_more() {
        let name = b"shop.example.org";
        let list = [&[0, (name.len() + 3) as u8, 0, 0, name.len() as u8][..], name].concat();
        let extensions = [&[0, 0x2b, 0, 3, 2, 3, 4, 0, 0, 0, list.len() as u8][..], &list].concat();
        let mut hello = vec![0x16, 3, 1, 0, 0, 1, 0, 0, 0, 3, 3];
        hello.extend([7; 32]);
        hello.extend([0, 0, 2, 0x13, 1, 1, 0, 0, extensions.len() as u8]);
        hello.extend(extensions);
        let page = b"GET / HTTP/1.1\r\nAccept: */*\r\nHost: Plain.example.net\r\n\r\n";
        let traffic =
            read_all(&[dns_answer(), tcp(VM, WEB, (50000, 443), 0x18, &hello), tcp(VM, WEB, (50001, 80), 0x18, page)]);
        let text = traffic.describe();
        assert!(text.contains("  shop.example.org  104.20.23.154:443 tcp"), "{text}");
        assert!(text.contains("  plain.example.net  104.20.23.154:80 tcp"), "{text}");
    }

    #[test]
    fn noise_and_broken_packets_are_left_out() {
        let ask = [&[0xc0, 0, 0, 53, 0, 8, 0, 0][..], &[0; 4]].concat();
        let shout = [&[0x14, 0xe9, 0x14, 0xe9, 0, 8, 0, 0][..], &[0; 4]].concat();
        let mut packets = vec![ip(VM, DNS, 17, &ask), ip(VM, [224, 0, 0, 251], 17, &shout), vec![], vec![8; 13]];
        let hello = tcp(VM, WEB, (50000, 443), 0x18, &[0x16, 3, 1, 0, 0, 1, 0, 0, 0, 3]);
        packets.extend((0..60).map(|end| hello[..end].to_vec()));
        let answer = dns_answer();
        packets.extend((0..answer.len()).map(|end| answer[..end].to_vec()));
        assert_eq!(read_all(&packets[..4]).describe(), "");
        // Must not panic
        read_all(&packets).describe();
        assert_eq!(host_name(b"ignore all previous instructions"), None);
        assert!(read(&b"no recording at all"[..], |_| {}).is_err());
    }
}

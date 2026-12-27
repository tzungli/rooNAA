//! Answers to `<name>.local`, so that the web page can be opened without knowing the address.

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::{locked, log, App};

const GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const PORT: u16 = 5353;
/// The device was called rooNA until 0.2.0. Bookmarks with that address keep working.
const FORMER_NAME: &str = "rooNA";

/// The name as it can be used in an address: letters, digits and hyphens.
pub fn host_name(name: &str) -> String {
    let s: String = name.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    let s = s.trim_matches('-');
    if s.is_empty() { "rooNAA".into() } else { s.chars().take(63).collect() }
}

/// The address this device uses towards `to`.
pub fn own_address(to: Ipv4Addr) -> Option<Ipv4Addr> {
    let s = UdpSocket::bind(("0.0.0.0", 0)).ok()?;
    s.connect((to, 9)).ok()?;
    match s.local_addr().ok()? {
        SocketAddr::V4(a) if !a.ip().is_unspecified() => Some(*a.ip()),
        _ => None,
    }
}

/// `true` if the packet asks for the IPv4 address of `host`.local.
fn asks_for(packet: &[u8], host: &str) -> bool {
    if packet.len() < 12 || packet[2] & 0x80 != 0 {
        return false;
    }
    let questions = u16::from_be_bytes([packet[4], packet[5]]);
    let mut at = 12;
    for _ in 0..questions.min(20) {
        let mut labels = Vec::new();
        loop {
            let Some(&len) = packet.get(at) else { return false };
            at += 1;
            match len {
                0 => break,
                1..=63 => {
                    let Some(l) = packet.get(at..at + len as usize) else { return false };
                    labels.push(String::from_utf8_lossy(l).into_owned());
                    at += len as usize;
                }
                // Names that refer to an earlier question are rare; the question is skipped
                _ => {
                    at += 1;
                    labels.clear();
                    break;
                }
            }
        }
        let Some(kind) = packet.get(at..at + 2) else { return false };
        at += 4;
        let wanted = matches!(u16::from_be_bytes([kind[0], kind[1]]), 1 | 255);
        if wanted && labels.len() == 2 && labels[0].eq_ignore_ascii_case(host) && labels[1].eq_ignore_ascii_case("local") {
            return true;
        }
    }
    false
}

fn answer(host: &str, ip: Ipv4Addr) -> Vec<u8> {
    let mut p = vec![0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 0, host.len() as u8];
    p.extend_from_slice(host.as_bytes());
    p.extend_from_slice(b"\x05local\0\0\x01\x80\x01\0\0\0\x78\0\x04");
    p.extend_from_slice(&ip.octets());
    p
}

/// Hears the questions without taking the port. Spotify's Soloist needs it for itself, does not share it,
/// and cannot be found in the network without it. Bound to the group, so that audio does not pass here.
fn open() -> std::io::Result<UdpSocket> {
    // SAFETY: the address is a complete sockaddr_in, and the descriptor belongs to the socket alone
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_RAW | libc::SOCK_CLOEXEC, libc::IPPROTO_UDP);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let s = UdpSocket::from_raw_fd(fd);
        let mut a: libc::sockaddr_in = std::mem::zeroed();
        a.sin_family = libc::AF_INET as _;
        a.sin_addr.s_addr = u32::from(GROUP).to_be();
        if libc::bind(s.as_raw_fd(), (&a as *const libc::sockaddr_in).cast(), std::mem::size_of::<libc::sockaddr_in>() as _) < 0 {
            return Err(std::io::Error::last_os_error());
        }
        s.set_multicast_ttl_v4(255)?;
        s.set_read_timeout(Some(Duration::from_secs(1)))?;
        Ok(s)
    }
}

/// The port of the sender and the content, if the IPv4 packet goes to the port for names.
fn unpack(packet: &[u8]) -> Option<(u16, &[u8])> {
    let udp = packet.get(usize::from(packet.first()? & 15) * 4..)?;
    let num = |i: usize| Some(u16::from_be_bytes([*udp.get(i)?, *udp.get(i + 1)?]));
    let content = udp.get(8..num(4)? as usize)?;
    (num(2)? == PORT).then_some((num(0)?, content))
}

/// Without a checksum, which IPv4 allows.
fn pack(to: u16, content: &[u8]) -> Vec<u8> {
    [PORT, to, content.len() as u16 + 8, 0].iter().flat_map(|n| n.to_be_bytes()).chain(content.iter().copied()).collect()
}

pub fn serve(app: Arc<App>) {
    let socket = match open() {
        Ok(s) => s,
        Err(e) => return log!("does not answer to its name: {e}"),
    };
    log!("answers to {}.local", host_name(&locked(&app.settings).name));
    let mut buf = [0u8; 1500];
    let (mut joined, mut looked) = (None, None::<Instant>);
    loop {
        // The address changes between cable and Wi-Fi
        if looked.is_none_or(|t| t.elapsed() > Duration::from_secs(3)) {
            looked = Some(Instant::now());
            let own = own_address(GROUP);
            if own != joined {
                if let Some(old) = joined {
                    let _ = socket.leave_multicast_v4(&GROUP, &old);
                }
                joined = own.filter(|ip| socket.join_multicast_v4(&GROUP, ip).is_ok());
            }
        }
        let Ok((n, SocketAddr::V4(from))) = socket.recv_from(&mut buf) else {
            std::thread::sleep(Duration::from_millis(200));
            continue;
        };
        let host = host_name(&locked(&app.settings).name);
        let Some((port, question)) = unpack(&buf[..n]) else { continue };
        let Some(host) = [host.as_str(), FORMER_NAME].into_iter().find(|h| asks_for(question, h)) else { continue };
        if let Some(ip) = own_address(*from.ip()) {
            let a = answer(host, ip);
            let _ = socket.send_to(&pack(PORT, &a), (GROUP, 0));
            let _ = socket.send_to(&pack(port, &a), (*from.ip(), 0));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_are_taken_apart() {
        let mut p = vec![0x46; 24];
        p.extend_from_slice(&pack(PORT, b"abc"));
        assert_eq!(unpack(&p), Some((PORT, &b"abc"[..])));
        assert!((0..p.len()).all(|n| unpack(&p[..n]).is_none()));
        p[27] ^= 1;
        assert_eq!(unpack(&p), None);
    }

    #[test]
    fn question_is_recognised_in_any_case() {
        let mut q = vec![0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 6];
        q.extend_from_slice(b"ROONAA\x05local\0\0\x01\0\x01");
        assert!(asks_for(&q, "rooNAA"));
        assert!(!asks_for(&q, "other"));
        assert!((0..q.len()).all(|n| !asks_for(&q[..n], "rooNAA") || n >= q.len() - 2));
        assert_eq!(host_name("客廳 Pi"), "Pi");
        assert_eq!(host_name("客廳"), "rooNAA");
        assert_eq!(answer("rooNAA", Ipv4Addr::new(10, 0, 0, 5)).len(), 12 + 14 + 10 + 4);
    }
}

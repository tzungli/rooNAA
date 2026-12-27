//! A small WebSocket client for the local interface of Soloist (RFC 6455).

use std::io::{Error, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::time::Duration;

const LARGEST: usize = 8 << 20;

pub struct WebSocket {
    socket: TcpStream,
    buffer: Vec<u8>,
    /// The parts of a message that came so far.
    message: Vec<u8>,
}

fn broken(text: &str) -> Error {
    Error::new(ErrorKind::InvalidData, text)
}

/// One frame at the beginning of `b`: whether it is the last part, its kind, and where its data are.
fn frame(b: &[u8]) -> Result<Option<(bool, u8, std::ops::Range<usize>)>, Error> {
    if b.len() < 2 {
        return Ok(None);
    }
    if b[1] & 0x80 != 0 {
        return Err(broken("a server must not mask"));
    }
    let (length, at) = match b[1] {
        126 if b.len() >= 4 => (u16::from_be_bytes([b[2], b[3]]) as u64, 4),
        127 if b.len() >= 10 => (u64::from_be_bytes(b[2..10].try_into().expect("8 bytes")), 10),
        126 | 127 => return Ok(None),
        n => (n as u64, 2),
    };
    if length > LARGEST as u64 {
        return Err(broken("the message is too large"));
    }
    let end = at + length as usize;
    Ok((b.len() >= end).then_some((b[0] & 0x80 != 0, b[0] & 15, at..end)))
}

impl WebSocket {
    pub fn connect(port: u16) -> std::io::Result<Self> {
        let mut socket = TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, port).into(), Duration::from_secs(2))?;
        socket.set_nodelay(true)?;
        socket.set_write_timeout(Some(Duration::from_secs(2)))?;
        socket.set_read_timeout(Some(Duration::from_secs(3)))?;
        // The key only has to have the right form: nothing sits between the two programs
        write!(socket, "GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: cm9vTkFBIHJvb05BQSAhIQ==\r\nSec-WebSocket-Version: 13\r\n\r\n")?;
        let mut head = Vec::new();
        let mut one = [0];
        while !head.ends_with(b"\r\n\r\n") {
            if head.len() > 8192 || socket.read(&mut one)? == 0 {
                return Err(broken("no WebSocket"));
            }
            head.push(one[0]);
        }
        if !head.starts_with(b"HTTP/1.1 101") {
            return Err(broken("no WebSocket"));
        }
        socket.set_read_timeout(Some(Duration::from_millis(1)))?;
        Ok(Self { socket, buffer: Vec::new(), message: Vec::new() })
    }

    fn send_frame(&mut self, kind: u8, data: &[u8]) -> std::io::Result<()> {
        let mut out = vec![0x80 | kind];
        match data.len() {
            n if n < 126 => out.push(0x80 | n as u8),
            n if n < 65536 => {
                out.push(0x80 | 126);
                out.extend_from_slice(&(n as u16).to_be_bytes());
            }
            n => {
                out.push(0x80 | 127);
                out.extend_from_slice(&(n as u64).to_be_bytes());
            }
        }
        let mask = (crate::control::random() as u32).to_ne_bytes();
        out.extend_from_slice(&mask);
        out.extend(data.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        self.socket.write_all(&out)
    }

    pub fn send(&mut self, text: &str) -> std::io::Result<()> {
        self.send_frame(1, text.as_bytes())
    }

    /// The next message, or `None` if there is none within a moment.
    pub fn receive(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        loop {
            while let Some((last, kind, at)) = frame(&self.buffer)? {
                let data = self.buffer[at.clone()].to_vec();
                self.buffer.drain(..at.end);
                match kind {
                    8 => return Err(ErrorKind::ConnectionAborted.into()),
                    9 => self.send_frame(10, &data)?,
                    0..=2 => {
                        self.message.extend_from_slice(&data);
                        if self.message.len() > LARGEST {
                            return Err(broken("the message is too large"));
                        }
                        if last {
                            return Ok(Some(std::mem::take(&mut self.message)));
                        }
                    }
                    _ => {}
                }
            }
            let mut part = [0; 16 * 1024];
            match self.socket.read(&mut part) {
                Ok(0) => return Err(ErrorKind::ConnectionAborted.into()),
                Ok(n) => self.buffer.extend_from_slice(&part[..n]),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => return Ok(None),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_of_every_length_are_found() {
        assert_eq!(frame(&[0x81, 2, b'a', b'b', 9]).unwrap(), Some((true, 1, 2..4)));
        let long = [&[0x01, 126, 1, 0][..], &[0; 256]].concat();
        assert_eq!(frame(&long).unwrap(), Some((false, 1, 4..260)));
        assert_eq!(frame(&long[..259]).unwrap(), None);
        assert!(frame(&[0x81, 127, 0xFF, 0, 0, 0, 0, 0, 0, 0]).is_err() && frame(&[0x81, 0x81]).is_err());
        assert_eq!(frame(&[0x81, 127, 0]).unwrap(), None);
    }
}

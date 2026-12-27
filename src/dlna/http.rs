//! Reads a file from a web address. Goes on where it stopped when the connection breaks.

use std::io::{BufRead, BufReader, Error, ErrorKind, Read, Result, Seek, SeekFrom, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::log;

const CONNECT: Duration = Duration::from_secs(4);
/// A server may need this long, for example while it prepares the audio.
const PATIENCE: Duration = Duration::from_secs(20);
/// Shorter jumps read on instead of asking again.
const SKIP: u64 = 256 * 1024;

pub struct Url {
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl Url {
    pub fn parse(url: &str) -> Option<Self> {
        let rest = url.get(..7).filter(|s| s.eq_ignore_ascii_case("http://")).map(|_| &url[7..])?;
        let rest = rest.split('#').next()?;
        let cut = rest.find(['/', '?']).unwrap_or(rest.len());
        let (authority, path) = rest.split_at(cut);
        let authority = authority.rsplit('@').next()?;
        let (host, port) = match authority.rsplit_once(':') {
            Some((h, p)) => (h, p.parse().ok()?),
            None => (authority, 80),
        };
        let fits = |c: char| c.is_ascii_alphanumeric() || ".-_".contains(c);
        if host.is_empty() || !host.chars().all(fits) {
            return None;
        }
        // Blanks and control characters would end the request line
        let mut p = String::new();
        for b in path.bytes() {
            if b.is_ascii_graphic() { p.push(b as char) } else { p.push_str(&format!("%{b:02X}")) }
        }
        Some(Self { host: host.into(), port, path: if p.starts_with('/') { p } else { format!("/{p}") } })
    }

    pub fn connect(&self, timeout: Duration) -> Result<TcpStream> {
        if self.host.parse::<std::net::Ipv4Addr>().is_err() {
            crate::system::use_router_for_names();
        }
        let mut last = Error::new(ErrorKind::NotFound, "no address for this name");
        for a in (self.host.as_str(), self.port).to_socket_addrs()?.filter(|a| a.is_ipv4()) {
            match TcpStream::connect_timeout(&a, timeout) {
                Ok(s) => return Ok(s),
                Err(e) => last = e,
            }
        }
        Err(last)
    }
}

struct Answer {
    code: u16,
    headers: Vec<(String, String)>,
    body: BufReader<TcpStream>,
}

impl Answer {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|h| h.0 == name).map(|h| h.1.as_str())
    }
}

fn is_wait(e: &Error) -> bool {
    matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted)
}

/// A line of the chunked transfer. A break in the middle of it does not lose the beginning.
fn short_line(body: &mut BufReader<TcpStream>, stop: &AtomicBool) -> Result<String> {
    let began = Instant::now();
    let mut line = Vec::new();
    loop {
        match body.take(1024).read_until(b'\n', &mut line) {
            Ok(_) => return Ok(String::from_utf8_lossy(&line).into_owned()),
            Err(e) if is_wait(&e) && !stop.load(Ordering::SeqCst) && began.elapsed() < PATIENCE => {}
            Err(e) => return Err(if is_wait(&e) { ErrorKind::UnexpectedEof.into() } else { e }),
        }
    }
}

pub struct HttpFile {
    url: Url,
    body: Option<BufReader<TcpStream>>,
    /// Bytes left of a chunk, if the server sends chunks.
    chunk: Option<u64>,
    first_chunk: bool,
    pos: u64,
    len: Option<u64>,
    seekable: bool,
    pub mime: String,
    stop: Arc<AtomicBool>,
    /// How DLNA servers shall send it: audio is streamed, a picture is not.
    transfer: &'static str,
}

impl HttpFile {
    pub fn open(url: &str, stop: Arc<AtomicBool>) -> Result<Self> {
        Self::open_as(url, stop, "Streaming")
    }

    pub fn open_as(url: &str, stop: Arc<AtomicBool>, transfer: &'static str) -> Result<Self> {
        let url = Url::parse(url).ok_or_else(|| Error::new(ErrorKind::InvalidInput, "address not supported"))?;
        let mut f = Self { url, body: None, chunk: None, first_chunk: true, pos: 0, len: None, seekable: false, mime: String::new(), stop, transfer };
        f.request(true)?;
        Ok(f)
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    fn ask(&self) -> Result<Answer> {
        let mut socket = self.url.connect(CONNECT)?;
        socket.set_read_timeout(Some(Duration::from_millis(300)))?;
        socket.set_write_timeout(Some(CONNECT))?;
        let Url { host, port, path } = &self.url;
        let port = if *port == 80 { String::new() } else { format!(":{port}") };
        socket.write_all(
            format!(
                "GET {path} HTTP/1.1\r\nHost: {host}{port}\r\nUser-Agent: rooNAA/{} UPnP/1.0 DLNADOC/1.50\r\nAccept: */*\r\nRange: bytes={}-\r\ntransferMode.dlna.org: {}\r\nConnection: close\r\n\r\n",
                crate::VERSION, self.pos, self.transfer
            )
            .as_bytes(),
        )?;
        let mut body = BufReader::with_capacity(128 * 1024, socket);
        let mut lines = Vec::new();
        let mut line = Vec::new();
        let began = Instant::now();
        loop {
            match (&mut body).take(16 * 1024).read_until(b'\n', &mut line) {
                Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
                Ok(_) => {
                    let text = String::from_utf8_lossy(&line).trim_end().to_string();
                    line.clear();
                    if text.is_empty() {
                        break;
                    }
                    lines.push(text);
                    if lines.len() > 100 {
                        return Err(Error::new(ErrorKind::InvalidData, "too many headers"));
                    }
                }
                Err(e) if is_wait(&e) && !self.stopped() && began.elapsed() < PATIENCE => {}
                Err(e) => return Err(e),
            }
        }
        let code = lines.first().and_then(|l| l.split_whitespace().nth(1)?.parse().ok()).unwrap_or(0);
        let headers = lines.iter().skip(1).filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())).collect();
        Ok(Answer { code, headers, body })
    }

    /// Asks for everything from `pos` on.
    fn request(&mut self, first: bool) -> Result<()> {
        self.body = None;
        for _ in 0..6 {
            let a = self.ask()?;
            match a.code {
                200 | 206 => {
                    let number = |h: &str| a.header(h).and_then(|v| v.parse::<u64>().ok());
                    if a.code == 200 && self.pos > 0 {
                        return Err(Error::new(ErrorKind::Unsupported, "the server cannot jump"));
                    }
                    if first {
                        let total = a.header("content-range").and_then(|r| r.rsplit('/').next()?.trim().parse().ok());
                        self.len = if a.code == 206 { total } else { number("content-length") };
                        self.seekable = self.len.is_some() && (a.code == 206 || a.header("accept-ranges").is_some_and(|v| v.eq_ignore_ascii_case("bytes")));
                        self.mime = a.header("content-type").unwrap_or("").to_ascii_lowercase();
                    }
                    self.chunk = a.header("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked")).then_some(0);
                    self.first_chunk = true;
                    self.body = Some(a.body);
                    return Ok(());
                }
                301 | 302 | 303 | 307 | 308 => {
                    let to = a.header("location").unwrap_or("");
                    let to = if to.starts_with('/') { format!("http://{}:{}{to}", self.url.host, self.url.port) } else { to.to_string() };
                    self.url = Url::parse(&to).ok_or_else(|| Error::new(ErrorKind::Unsupported, "address not supported"))?;
                }
                // Nothing after this position
                416 if !first => return Ok(()),
                code => return Err(Error::other(format!("the server answers {code}"))),
            }
        }
        Err(Error::other("too many redirections"))
    }

    fn read_body(&mut self, buf: &mut [u8]) -> Result<usize> {
        let Some(body) = self.body.as_mut() else { return Ok(0) };
        let mut limit = buf.len();
        if let Some(left) = self.chunk {
            if left == 0 {
                if !self.first_chunk {
                    short_line(body, &self.stop)?;
                }
                let line = short_line(body, &self.stop)?;
                self.first_chunk = false;
                let size = u64::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16).map_err(|_| Error::new(ErrorKind::InvalidData, "chunk"))?;
                self.chunk = Some(size);
                if size == 0 {
                    self.body = None;
                    self.len = Some(self.pos);
                    return Ok(0);
                }
            }
            limit = limit.min(self.chunk.unwrap_or(0) as usize);
        }
        let n = body.read(&mut buf[..limit])?;
        if let Some(c) = self.chunk.as_mut() {
            *c -= n as u64;
        }
        Ok(n)
    }
}

impl Read for HttpFile {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        if buf.is_empty() || self.len.is_some_and(|l| self.pos >= l) {
            return Ok(0);
        }
        let mut waited = Instant::now();
        let mut failures = 0;
        loop {
            if self.stopped() {
                return Err(Error::other("stopped"));
            }
            let problem = match self.read_body(buf) {
                Ok(0) => None,
                Ok(n) => {
                    self.pos += n as u64;
                    return Ok(n);
                }
                Err(e) if is_wait(&e) && waited.elapsed() < PATIENCE => continue,
                Err(e) => Some(e),
            };
            // The server closed the connection, or it broke
            if !self.seekable || self.len.is_some_and(|l| self.pos >= l) {
                return problem.map_or(Ok(0), Err);
            }
            failures += 1;
            if failures > 4 {
                // A file that is shorter than announced is no reason to stop with an error
                return problem.map_or(Ok(0), Err);
            }
            log!("DLNA: connection interrupted at {} bytes, asking again", self.pos);
            let pause = Instant::now();
            while failures > 1 && pause.elapsed() < Duration::from_millis(400 * failures) && !self.stopped() {
                std::thread::sleep(Duration::from_millis(20));
            }
            if let Err(e) = self.request(false) {
                if failures == 4 {
                    return Err(e);
                }
            }
            waited = Instant::now();
        }
    }
}

impl Seek for HttpFile {
    fn seek(&mut self, to: SeekFrom) -> Result<u64> {
        let invalid = || Error::new(ErrorKind::InvalidInput, "position");
        let to = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
            SeekFrom::End(d) => self.len.and_then(|l| l.checked_add_signed(d)),
        }
        .ok_or_else(invalid)?;
        if to == self.pos {
            return Ok(to);
        }
        if to > self.pos && to - self.pos <= SKIP && self.body.is_some() || !self.seekable {
            if to < self.pos {
                return Err(ErrorKind::Unsupported.into());
            }
            let mut rest = to - self.pos;
            let mut waste = [0u8; 16 * 1024];
            while rest > 0 {
                let n = self.read(&mut waste[..rest.min(16 * 1024) as usize])?;
                if n == 0 {
                    break;
                }
                rest -= n as u64;
            }
            return Ok(self.pos);
        }
        self.pos = to;
        self.body = None;
        if self.len.is_none_or(|l| to < l) {
            self.request(false)?;
        }
        Ok(to)
    }
}

impl symphonia::core::io::MediaSource for HttpFile {
    fn is_seekable(&self) -> bool {
        self.seekable
    }

    fn byte_len(&self) -> Option<u64> {
        self.len
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_taken_apart_safely() {
        let p = |u: &str| Url::parse(u).map(|u| (u.host, u.port, u.path));
        assert_eq!(p("http://10.0.0.2:39840/a b?x=1#y"), Some(("10.0.0.2".into(), 39840, "/a%20b?x=1".into())));
        assert_eq!(p("HTTP://nas"), Some(("nas".into(), 80, "/".into())));
        assert_eq!(p("http://nas/歌\r\nX: 1").unwrap().2, "/%E6%AD%8C%0D%0AX:%201");
        assert_eq!((p("https://nas/a"), p("http://"), p("file:///etc"), p("歌歌歌歌")), (None, None, None, None));
    }
}

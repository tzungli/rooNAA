//! Fetches files over an encrypted connection: covers from Spotify and new versions of this program.

use std::io::{Error, ErrorKind, Read, Result, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

fn config() -> Arc<ClientConfig> {
    static CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    CONFIG.get_or_init(|| {
        #[allow(unused_mut)]
        let mut roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        // Where a company looks into every connection, the tests need its certificate (DER)
        #[cfg(test)]
        if let Ok(f) = std::env::var("ROONA_TEST_ROOT") {
            roots.add(std::fs::read(f).expect("a file").into()).expect("a certificate");
        }
        // It lacks the newest key exchange. Covers are no secret, and the other one is hard to build
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let builder = ClientConfig::builder_with_provider(provider).with_safe_default_protocol_versions().expect("ring knows them all");
        Arc::new(builder.with_root_certificates(roots).with_no_client_auth())
    }).clone()
}

fn bad(text: &str) -> Error {
    Error::new(ErrorKind::InvalidData, text)
}

/// `true` if this device can encrypt.
pub fn is_ready() -> bool {
    ServerName::try_from("localhost").is_ok_and(|n| ClientConnection::new(config(), n).is_ok())
}

/// Follows redirections, but only to the allowed servers. Returns the length and the content.
pub fn open(url: &str, allowed: fn(&str) -> bool) -> Result<(u64, Box<dyn Read>)> {
    let mut url = url.to_string();
    for _ in 0..5 {
        let (head, early, from) = ask(&url, allowed)?;
        let mut lines = head.lines();
        let status = lines.next().and_then(|l| l.split(' ').nth(1)).unwrap_or("").to_string();
        let field = |name: &str| lines.clone().filter_map(|l| l.split_once(':')).find(|h| h.0.eq_ignore_ascii_case(name)).map(|h| h.1.trim().to_string());
        match status.as_str() {
            "200" => {
                let length = field("content-length").and_then(|l| l.parse().ok()).ok_or_else(|| bad("no length"))?;
                return Ok((length, Box::new(Complete { left: length, from: std::io::Cursor::new(early).chain(from) })));
            }
            "301" | "302" | "303" | "307" | "308" => url = field("location").ok_or_else(|| bad("no address"))?,
            "404" => return Err(Error::new(ErrorKind::NotFound, "answer 404")),
            _ => return Err(bad(&format!("answer {status}"))),
        }
    }
    Err(bad("too many redirections"))
}

/// Ends with an error if the connection does before the content.
struct Complete<R> {
    left: u64,
    from: R,
}

impl<R: Read> Read for Complete<R> {
    fn read(&mut self, b: &mut [u8]) -> Result<usize> {
        let most = b.len().min(self.left.min(usize::MAX as u64) as usize);
        let n = self.from.read(&mut b[..most])?;
        if n == 0 && most > 0 {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        self.left -= n as u64;
        Ok(n)
    }
}

/// The head of the answer, what came along with it, and the connection.
fn ask(url: &str, allowed: fn(&str) -> bool) -> Result<(String, Vec<u8>, Box<dyn Read>)> {
    // Only for tests on a computer
    let plain = url.strip_prefix("http://").filter(|_| !crate::system::on_device());
    let rest = plain.or_else(|| url.strip_prefix("https://")).ok_or_else(|| bad("address"))?;
    let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    if path.bytes().any(|b| !b.is_ascii_graphic()) || plain.is_none() && !allowed(host) {
        return Err(bad("address"));
    }
    let mut s: Box<dyn ReadWrite> = if plain.is_some() { Box::new(TcpStream::connect(host)?) } else { Box::new(connect(host)?) };
    write!(s, "GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: rooNAA\r\nAccept: */*\r\nConnection: close\r\n\r\n")?;
    let (mut data, mut part) = (Vec::new(), [0; 4096]);
    loop {
        let n = s.read(&mut part)?;
        data.extend_from_slice(&part[..n]);
        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            let early = data.split_off(end + 4);
            return Ok((String::from_utf8_lossy(&data[..end]).into_owned(), early, Box::new(s)));
        }
        if n == 0 || data.len() > 64 * 1024 {
            return Err(bad("no answer"));
        }
    }
}

trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

fn connect(host: &str) -> Result<StreamOwned<ClientConnection, TcpStream>> {
    crate::system::use_router_for_names();
    let to = (host, 443).to_socket_addrs()?.find(|a| a.is_ipv4()).ok_or(ErrorKind::NotFound)?;
    let socket = TcpStream::connect_timeout(&to, Duration::from_secs(5))?;
    socket.set_read_timeout(Some(Duration::from_secs(10)))?;
    socket.set_write_timeout(Some(Duration::from_secs(10)))?;
    let name = ServerName::try_from(host.to_string()).map_err(|_| bad("address"))?;
    let connection = ClientConnection::new(config(), name).map_err(Error::other)?;
    Ok(StreamOwned::new(connection, socket))
}

/// The address must be one that was checked before. Redirections are not followed.
pub fn get(url: &str, most: u64) -> Result<Vec<u8>> {
    let rest = url.strip_prefix("https://").ok_or_else(|| bad("address"))?;
    let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    if path.bytes().any(|b| !b.is_ascii_graphic()) {
        return Err(bad("address"));
    }
    let mut s = connect(host)?;
    // HTTP/1.0, so that the answer comes in one piece
    write!(s, "GET {} HTTP/1.0\r\nHost: {host}\r\nUser-Agent: rooNAA\r\nAccept: image/*\r\nConnection: close\r\n\r\n", if path.is_empty() { "/" } else { path })?;
    let until = Instant::now() + Duration::from_secs(30);
    let (mut data, mut part) = (Vec::new(), [0; 16 * 1024]);
    loop {
        match s.read(&mut part) {
            Ok(0) => break,
            Ok(n) => data.extend_from_slice(&part[..n]),
            // Many servers close without saying goodbye. The length tells if something is missing
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        }
        if data.len() as u64 > most + 16 * 1024 || Instant::now() > until {
            return Err(bad("the file is too large"));
        }
    }
    body(data)
}

fn body(answer: Vec<u8>) -> Result<Vec<u8>> {
    let end = answer.windows(4).position(|w| w == b"\r\n\r\n").ok_or_else(|| bad("no answer"))?;
    let head = String::from_utf8_lossy(&answer[..end]).into_owned();
    let mut lines = head.lines();
    let status = lines.next().and_then(|l| l.split(' ').nth(1)).unwrap_or("").to_string();
    if status != "200" {
        return Err(bad(&format!("answer {status}")));
    }
    let length = lines.filter_map(|l| l.split_once(':')).find(|h| h.0.eq_ignore_ascii_case("content-length")).and_then(|h| h.1.trim().parse::<usize>().ok());
    let data = answer[end + 4..].to_vec();
    if length.is_some_and(|l| l != data.len()) {
        return Err(bad("the answer is not complete"));
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_complete_answers_count() {
        let b = |s: &str| body(s.as_bytes().to_vec());
        assert_eq!(b("HTTP/1.1 200 OK\r\ncontent-length: 3\r\n\r\nabc").unwrap(), b"abc");
        let mut out = Vec::new();
        assert!(Complete { left: 3, from: &b"abc"[..] }.read_to_end(&mut out).is_ok() && Complete { left: 4, from: &b"abc"[..] }.read_to_end(&mut out).is_err());
        assert!(b("HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nabc").is_err() && b("HTTP/1.1 404 No\r\n\r\nabc").is_err() && b("").is_err());
    }
}

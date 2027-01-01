//! Roo Bridge v1 sender output backend — forwards bit-perfect PCM or Native DSD
//! over the LAN to another `rooNAA` receiver.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::alsa::SampleFormat;
use crate::audio::Plan;
use crate::log;
use crate::wire::{self, Header};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeTarget {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub version: String,
}

/// Discover other Roo Bridge v1 receivers (`rooNAA`) on the LAN via UDP broadcast,
/// automatically excluding our own `own_id`.
pub fn discover(timeout: Duration, own_id: &str) -> Vec<BridgeTarget> {
    let Ok(sock) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else {
        return Vec::new();
    };
    let _ = sock.set_broadcast(true);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(180)));

    let mut pkt = Vec::new();
    wire::encode(
        &Header { kind: wire::DISCOVER, stream: 0, offset: 0, seq: 1, flags: 0 },
        &[],
        &mut pkt,
    );
    let _ = sock.send_to(&pkt, (Ipv4Addr::BROADCAST, wire::PORT));

    let mut found = Vec::new();
    let mut seen = HashSet::new();
    let start = Instant::now();
    let mut buf = [0u8; 4096];
    while start.elapsed() < timeout {
        let Ok((n, peer)) = sock.recv_from(&mut buf) else { continue };
        let Some((h, payload)) = wire::decode(&buf[..n]) else { continue };
        if h.kind != wire::ANNOUNCE {
            continue;
        }
        let Ok(v) = serde_json::from_slice::<Value>(payload) else { continue };
        let id = v["id"].as_str().unwrap_or("").to_string();
        if !own_id.is_empty() && id == own_id {
            continue;
        }
        let host = peer.ip().to_string();
        let port = v["port"].as_u64().unwrap_or(wire::PORT as u64) as u16;
        let name = v["name"].as_str().unwrap_or("rooNAA").to_string();
        let version = v["version"].as_str().unwrap_or("").to_string();
        let key = format!("{host}:{port}");
        if seen.insert(key) {
            found.push(BridgeTarget { id, name, host, port, version });
        }
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

fn wire_encoding_name(fmt: SampleFormat) -> &'static str {
    match fmt {
        SampleFormat::S16Le => "s16le",
        SampleFormat::S24Le3 => "s24le3",
        SampleFormat::S32Le | SampleFormat::S24Le => "s32le",
        _ => "dsd_u32_be",
    }
}

pub struct BridgeOutput {
    tcp: TcpStream,
    udp: UdpSocket,
    stream_id: u32,
    frame_bytes: usize,
    frame_rate: u32,
    max_payload_frames: usize,
    offset: u64,
    seq: u32,
    started: Instant,
    running: Arc<AtomicBool>,
    remote_played: Arc<AtomicU64>,
    sent_ring: Arc<Mutex<VecDeque<(u64, Vec<u8>)>>>,
    pkt_buf: Vec<u8>,
    status_thread: Option<JoinHandle<()>>,
    target_buffer_frames: u64,
}

impl BridgeOutput {
    pub fn open(host: &str, port: u16, plan: &Plan, bits: u16, own_name: &str) -> io::Result<(Self, usize)> {
        if host.is_empty() || port == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "no Roo Bridge target configured"));
        }
        let addr: SocketAddr = format!("{host}:{port}")
            .parse()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid Roo Bridge address"))?;
        let mut tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
        tcp.set_nodelay(true)?;
        tcp.set_read_timeout(Some(Duration::from_secs(3)))?;
        tcp.set_write_timeout(Some(Duration::from_secs(3)))?;

        let hello = json!({
            "op": "hello",
            "versions": [wire::VERSION],
            "name": format!("{own_name} (Forward)"),
        });
        tcp.write_all(format!("{hello}\n").as_bytes())?;

        let mut reader = BufReader::new(tcp.try_clone()?);
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let welcome: Value = serde_json::from_str(&line)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("bad welcome: {e}")))?;
        if welcome["op"].as_str() != Some("welcome") {
            return Err(io::Error::other(format!("Roo Bridge rejected hello: {}", line.trim())));
        }
        let mtu = welcome["transport"]["mtu"].as_u64().unwrap_or(1500).clamp(576, 9000) as usize;
        let buffer_ms = welcome["transport"]["buffer_ms"].as_u64().unwrap_or(500).clamp(100, 3000);

        static NEXT_STREAM: AtomicU64 = AtomicU64::new(1);
        let stream_id = NEXT_STREAM.fetch_add(1, Ordering::Relaxed) as u32;
        let enc_name = wire_encoding_name(plan.format);
        let wire_rate = if plan.format.is_dsd() { plan.rate.saturating_mul(32) } else { plan.rate };
        let frame_rate = plan.rate;
        let frame_bytes = plan.format.bytes() * 2;
        let open_msg = json!({
            "op": "open",
            "stream": stream_id,
            "encoding": enc_name,
            "rate": wire_rate,
            "channels": 2,
            "bits": if plan.format.is_dsd() { 1 } else { bits },
            "start_ms": 150,
            "buffer_ms": buffer_ms,
        });
        tcp.write_all(format!("{open_msg}\n").as_bytes())?;

        line.clear();
        reader.read_line(&mut line)?;
        let opened: Value = serde_json::from_str(&line)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("bad opened: {e}")))?;
        if opened["op"].as_str() != Some("opened") {
            return Err(io::Error::other(format!("Roo Bridge open failed: {}", line.trim())));
        }

        // Send static rooNAA forwarding title + Style 1 icon as album cover (Option A: always rooNAA icon)
        let title = if plan.format.is_dsd() {
            format!("rooNAA DSD{} ({} Hz)", (wire_rate / 44_100).max(64), wire_rate)
        } else if plan.dop {
            format!("rooNAA DoP ({} Hz)", plan.rate)
        } else {
            format!("rooNAA PCM ({} Hz / {bits}-bit)", plan.rate)
        };
        let mut now_msg = json!({
            "op": "now_playing",
            "stream": stream_id,
            "from": 0,
            "title": title,
            "artist": "rooNAA",
            "album": "rooNAA Bridge",
        });
        if let Ok(local) = tcp.local_addr() {
            if let std::net::IpAddr::V4(v4) = local.ip() {
                if !v4.is_unspecified() {
                    now_msg["cover"] = json!(format!("http://{v4}/forward-cover.png"));
                }
            }
        }
        let _ = tcp.write_all(format!("{now_msg}\n").as_bytes());

        let udp = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        udp.connect(addr)?;
        let _ = udp.set_read_timeout(Some(Duration::from_millis(50)));

        let max_payload_bytes = mtu.saturating_sub(28 + wire::HEADER + wire::TRAILER).max(256);
        let max_payload_frames = (max_payload_bytes / frame_bytes).max(1);
        let target_buffer_frames = (frame_rate as u64 * buffer_ms / 1000).max(frame_rate as u64 / 5);

        let running = Arc::new(AtomicBool::new(true));
        let remote_played = Arc::new(AtomicU64::new(0));
        let sent_ring: Arc<Mutex<VecDeque<(u64, Vec<u8>)>>> = Arc::new(Mutex::new(VecDeque::with_capacity(2048)));

        let st_run = running.clone();
        let st_played = remote_played.clone();
        let st_ring = sent_ring.clone();
        let st_udp = udp.try_clone()?;
        let st_tcp = tcp.try_clone()?;
        let status_thread = thread::Builder::new()
            .name("roona-bridge-out".into())
            .spawn(move || {
                status_loop(st_run, st_udp, st_tcp, stream_id, frame_bytes, st_played, st_ring);
            })?;

        log!("Roo Bridge output -> {addr} ({enc_name} @ {wire_rate} Hz, mtu {mtu})");
        let period = ((frame_rate as u64 * 10 / 1000) as usize).max(256);
        Ok((
            Self {
                tcp,
                udp,
                stream_id,
                frame_bytes,
                frame_rate,
                max_payload_frames,
                offset: 0,
                seq: 0,
                started: Instant::now(),
                running,
                remote_played,
                sent_ring,
                pkt_buf: Vec::with_capacity(mtu),
                status_thread: Some(status_thread),
                target_buffer_frames,
            },
            period,
        ))
    }

    pub fn write(&mut self, data: &[u8]) -> io::Result<()> {
        let chunk_bytes = self.max_payload_frames * self.frame_bytes;
        for chunk in data.chunks(chunk_bytes) {
            let frames = (chunk.len() / self.frame_bytes) as u64;
            if frames == 0 {
                continue;
            }
            self.seq = self.seq.wrapping_add(1);
            let h = Header {
                kind: wire::AUDIO,
                stream: self.stream_id,
                offset: self.offset,
                seq: self.seq,
                flags: 0,
            };
            wire::encode(&h, chunk, &mut self.pkt_buf);
            self.udp.send(&self.pkt_buf)?;

            {
                let mut ring = self.sent_ring.lock().unwrap_or_else(|e| e.into_inner());
                if ring.len() >= 2048 {
                    ring.pop_front();
                }
                ring.push_back((self.offset, chunk.to_vec()));
            }
            self.offset += frames;
        }

        // Smooth pacing against remote played cursor (or wall clock before first STATUS arrives)
        let played = self.remote_played.load(Ordering::Relaxed);
        if played > 0 {
            let lead = self.offset.saturating_sub(played);
            if lead > self.target_buffer_frames {
                let excess_s = (lead - self.target_buffer_frames) as f64 / self.frame_rate as f64;
                thread::sleep(Duration::from_secs_f64(excess_s.min(0.05)));
            }
        } else {
            let lead = self.offset.saturating_sub(self.target_buffer_frames / 2);
            let due = lead as f64 / self.frame_rate as f64;
            if let Some(wait) = Duration::from_secs_f64(due).checked_sub(self.started.elapsed()) {
                thread::sleep(wait.min(Duration::from_millis(25)));
            }
        }
        Ok(())
    }

    pub fn delay(&self) -> u64 {
        let played = self.remote_played.load(Ordering::Relaxed);
        if played > 0 {
            self.offset.saturating_sub(played)
        } else {
            self.target_buffer_frames / 2
        }
    }
}

impl Drop for BridgeOutput {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        let end_msg = json!({ "op": "end", "stream": self.stream_id, "frames": self.offset });
        let close_msg = json!({ "op": "close", "stream": self.stream_id });
        let _ = self.tcp.write_all(format!("{end_msg}\n{close_msg}\n").as_bytes());
        if let Some(h) = self.status_thread.take() {
            let _ = h.join();
        }
    }
}

fn status_loop(
    running: Arc<AtomicBool>,
    udp: UdpSocket,
    mut tcp: TcpStream,
    stream_id: u32,
    frame_bytes: usize,
    remote_played: Arc<AtomicU64>,
    sent_ring: Arc<Mutex<VecDeque<(u64, Vec<u8>)>>>,
) {
    let mut buf = [0u8; 2048];
    let mut resend_pkt = Vec::with_capacity(2048);
    let mut resend_seq = 0x8000_0000u32;
    let mut last_ping = Instant::now();
    let mut recent_resend: HashMap<u64, Instant> = HashMap::new();

    while running.load(Ordering::Acquire) {
        if last_ping.elapsed() >= Duration::from_secs(3) {
            let _ = tcp.write_all(b"{\"op\":\"ping\"}\n");
            last_ping = Instant::now();
        }
        let Ok(n) = udp.recv(&mut buf) else { continue };
        let Some((h, payload)) = wire::decode(&buf[..n]) else { continue };
        if h.kind != wire::STATUS || h.stream != stream_id || payload.len() < 40 {
            continue;
        }
        let missing_count = payload[1] as usize;
        let played = u64::from_be_bytes(payload[8..16].try_into().unwrap());
        remote_played.store(played, Ordering::Relaxed);

        if missing_count > 0 && payload.len() >= 40 + missing_count * 12 {
            let ring = sent_ring.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            for i in 0..missing_count {
                let off = 40 + i * 12;
                let miss_start = u64::from_be_bytes(payload[off..off + 8].try_into().unwrap());
                let miss_frames = u32::from_be_bytes(payload[off + 8..off + 12].try_into().unwrap()) as u64;
                let miss_end = miss_start.saturating_add(miss_frames);
                for (pkt_off, pkt_data) in ring.iter() {
                    let pkt_frames = (pkt_data.len() / frame_bytes) as u64;
                    if *pkt_off < miss_end && pkt_off.saturating_add(pkt_frames) > miss_start {
                        if recent_resend.get(pkt_off).is_some_and(|t| now.duration_since(*t) < Duration::from_millis(30)) {
                            continue;
                        }
                        recent_resend.insert(*pkt_off, now);
                        resend_seq = resend_seq.wrapping_add(1);
                        let rh = Header {
                            kind: wire::AUDIO,
                            stream: stream_id,
                            offset: *pkt_off,
                            seq: resend_seq,
                            flags: wire::FLAG_RESENT,
                        };
                        wire::encode(&rh, pkt_data, &mut resend_pkt);
                        let _ = udp.send(&resend_pkt);
                    }
                }
            }
            if recent_resend.len() > 256 {
                recent_resend.retain(|_, t| now.duration_since(*t) < Duration::from_secs(2));
            }
        }
    }
}

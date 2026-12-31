//! The UDP side: discovery, audio packets, and the reports the sender adapts to.

use std::io::ErrorKind;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::link::Arrival;
use crate::wire::{self, Header, Status};
use crate::{locked, log, now_us, App, Origin};

const KEPT_INTERVALS: usize = 4096;
/// A gap is asked for again after this time.
const ASK_AGAIN: Duration = Duration::from_millis(5);

#[derive(Default)]
pub struct NetStats {
    pub packets: u64,
    pub bytes: u64,
    pub resent: u64,
    /// Packets that did not arrive the first time.
    pub lost: u64,
    next_seq: Option<u32>,
    last: Option<Instant>,
    /// Any packet of the stream.
    seen: Option<Instant>,
    last_reported: Option<Instant>,
    /// Between two packets, in tenths of a microsecond.
    intervals: Vec<u32>,
    at: usize,
    status_seq: u32,
    pub largest: usize,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Intervals {
    pub average_us: f32,
    pub p1_us: f32,
    pub p50_us: f32,
    pub p99_us: f32,
    pub max_us: f32,
}

impl NetStats {
    fn arrived(&mut self, h: &Header, len: usize, now: Instant) {
        self.packets += 1;
        self.seen = Some(now);
        self.bytes += len as u64;
        self.largest = self.largest.max(len + 28);
        if h.flags & wire::FLAG_RESENT != 0 {
            self.resent += 1;
        }
        if let Some(next) = self.next_seq {
            let skipped = h.seq.wrapping_sub(next);
            if skipped < 1 << 31 {
                self.lost += skipped as u64;
            } else {
                // Came late after all
                self.lost = self.lost.saturating_sub(1);
            }
        }
        if self.next_seq.is_none_or(|n| h.seq.wrapping_sub(n) < 1 << 31) {
            self.next_seq = Some(h.seq.wrapping_add(1));
        }
        if len > wire::HEADER + wire::TRAILER && h.flags & wire::FLAG_RESENT == 0 {
            if let Some(last) = self.last {
                let v = (now.duration_since(last).as_nanos() / 100).min(u32::MAX as u128) as u32;
                if self.intervals.len() < KEPT_INTERVALS {
                    self.intervals.push(v);
                } else {
                    self.intervals[self.at] = v;
                    self.at = (self.at + 1) % KEPT_INTERVALS;
                }
            }
            self.last = Some(now);
        }
    }

    pub fn forget_intervals(&mut self) {
        self.intervals.clear();
        self.at = 0;
        self.last = None;
    }

    pub fn recent_intervals(&self) -> Vec<u32> {
        self.intervals.clone()
    }
}

pub fn summarize(mut v: Vec<u32>) -> Option<Intervals> {
    if v.len() < 100 {
        return None;
    }
    v.sort_unstable();
    let at = |q: f64| v[((v.len() - 1) as f64 * q) as usize] as f32 / 10.0;
    let average_us = v.iter().map(|x| *x as f64).sum::<f64>() as f32 / v.len() as f32 / 10.0;
    Some(Intervals { average_us, p1_us: at(0.01), p50_us: at(0.5), p99_us: at(0.99), max_us: at(1.0) })
}

/// Only the own network may use this device.
pub fn is_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local(),
        IpAddr::V6(v6) => v6.to_ipv4_mapped().is_some_and(|v4| is_local(IpAddr::V4(v4))),
    }
}

/// What this device tells about itself, for ANNOUNCE and for the greeting.
pub fn describe(app: &App) -> serde_json::Value {
    let caps = app.caps();
    let name = locked(&app.settings).name.clone();
    let busy = locked(&app.stream).as_ref().filter(|a| a.from == Origin::Bridge).map(|a| a.peer.to_string());
    let (dac, caps) = caps.map_or((None, None), |(d, c)| (Some(d), Some(c)));
    serde_json::json!({
        "id": app.id, "name": name, "model": "rooNAA", "software": crate::VERSION, "hardware": app.model,
        "versions": [wire::VERSION], "encodings": ["s16le", "s24le3", "s32le", "dsd_u32be"], "channels": [2],
        "dac": dac, "caps": caps, "max_mtu": app.link().max_mtu, "busy": busy,
        "features": ["resend", "resume", "live_transport", "gain", "now_playing", "controls", "buffer", "link", "fec"],
    })
}

/// The report for the sender, if there is somebody to send it to.
fn report(a: &mut crate::Active, now: Instant, out: &mut Vec<u8>) -> Option<SocketAddr> {
    let to = a.reply_to?;
    let s = &a.stream;
    let status = Status {
        state: s.state(),
        played: s.played,
        played_at_us: s.played_at_us,
        now_us: now_us(),
        contiguous: s.contiguous(),
        underruns: s.underruns,
        missing: s.missing(),
    };
    let seq = a.net.status_seq;
    a.net.status_seq = seq.wrapping_add(1);
    a.net.last_reported = Some(now);
    wire::encode(&Header { kind: wire::STATUS, stream: s.id, offset: 0, seq, flags: 0 }, &status.encode(), out);
    Some(to)
}

pub fn receive(app: Arc<App>, port: u16) {
    let socket = loop {
        match UdpSocket::bind(("0.0.0.0", port)) {
            Ok(s) => break s,
            Err(e) => log!("UDP {port} is not available: {e}"),
        }
        std::thread::sleep(Duration::from_secs(1));
    };
    unsafe {
        let size: libc::c_int = 8 << 20;
        for option in [libc::SO_RCVBUF, libc::SO_RCVBUFFORCE] {
            libc::setsockopt(socket.as_raw_fd(), libc::SOL_SOCKET, option, (&size as *const libc::c_int).cast(), 4);
        }
        // Mark STATUS / ANNOUNCE responses as DSCP EF (0xB8) for LAN switch & Wi-Fi WMM Voice priority.
        let dscp_ef: libc::c_int = 0xB8;
        libc::setsockopt(socket.as_raw_fd(), libc::IPPROTO_IP, libc::IP_TOS, (&dscp_ef as *const libc::c_int).cast(), 4);
    }
    crate::system::make_realtime(70, 2);
    let mut buf = vec![0u8; 65536];
    let mut out = Vec::with_capacity(2048);
    let mut fec_scratch = Vec::with_capacity(2048);
    let mut timeout = Duration::ZERO;
    let mut busy_poll = -1i32;
    loop {
        let link = app.link();
        let (info, wanted, immediate) = {
            let s = locked(&app.settings);
            (
                Duration::from_micros(s.transport.info_us as u64),
                s.transport.buffer_auto.then(|| s.buffer_ms(link)),
                s.transport.single_packet && !link.wifi,
            )
        };
        let want_poll = if immediate { 50 } else { 0 };
        if want_poll != busy_poll {
            crate::system::set_udp_busy_poll(socket.as_raw_fd(), want_poll);
            busy_poll = want_poll;
        }
        let wait = info.min(Duration::from_millis(100));
        if wait != timeout {
            let _ = socket.set_read_timeout(Some(wait));
            timeout = wait;
        }
        let got = socket.recv_from(&mut buf);
        let now = Instant::now();
        let mut urgent = false;
        let mut send_status_to: Option<SocketAddr> = None;
        let mut handle_status_now = true;
        match got {
            Ok((n, from)) if is_local(from.ip()) => match wire::decode(&buf[..n]) {
                Some((h, _)) if h.kind == wire::DISCOVER => {
                    let answer = describe(&app).to_string();
                    wire::encode(&Header { kind: wire::ANNOUNCE, stream: 0, offset: 0, seq: h.seq, flags: 0 }, answer.as_bytes(), &mut out);
                    let _ = socket.send_to(&out, from);
                    continue;
                }
                Some((h, payload)) if h.kind == wire::PROBE => {
                    let size = (payload.len() as u16).to_be_bytes();
                    wire::encode(&Header { kind: wire::PROBE_ANSWER, stream: 0, offset: 0, seq: h.seq, flags: 0 }, &size, &mut out);
                    let _ = socket.send_to(&out, from);
                    continue;
                }
                Some((h, payload)) if h.kind == wire::AUDIO || h.kind == wire::FEC => {
                    // Single Mutex acquisition for both packet ingestion and STATUS generation
                    // halves lock contention against the high-priority ALSA/USB output thread.
                    let mut guard = locked(&app.stream);
                    if let Some(a) = guard.as_mut().filter(|a| a.from == Origin::Bridge && a.stream.id == h.stream && a.peer == from.ip()) {
                        a.reply_to = Some(from);
                        if h.kind == wire::AUDIO {
                            let quiet = a.net.seen.map_or(Duration::ZERO, |t| now.duration_since(t));
                            a.net.arrived(&h, n, now);
                            let ends = a.stream.end.is_some_and(|e| a.stream.contiguous() >= e);
                            if let Some(wanted_ms) = wanted.filter(|_| !ends && !a.stream.paused) {
                                let buffered_ms = (a.stream.buffered() * 1000 / a.stream.format.frame_rate() as u64) as u32;
                                let gap = !a.stream.missing().is_empty();
                                if a.level.is_short(&Arrival { buffered_ms, wanted_ms, quiet, every: info, gap }) {
                                    let app = app.clone();
                                    // It writes to the card, for which no packet may wait
                                    std::thread::spawn(move || app.lengthen_buffer(quiet));
                                }
                            }
                            urgent = a.stream.insert(h.offset, payload);
                        } else {
                            let group_count = (h.flags & 0xFF) as u8;
                            a.stream.recover_fec(h.offset, group_count, payload, &mut fec_scratch);
                        }
                        let since = a.net.last_reported.map_or(Duration::MAX, |t| now.duration_since(t));
                        let gap = a.stream.announced_gap();
                        if urgent || since >= info || (gap && since >= ASK_AGAIN) {
                            send_status_to = report(a, now, &mut out);
                        }
                        handle_status_now = false;
                    }
                }
                Some(_) => {}
                None => {
                    app.bad_packets.fetch_add(1, Ordering::Relaxed);
                }
            },
            Ok(_) => {}
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {}
            Err(e) => {
                log!("receiving failed: {e}");
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        if handle_status_now {
            let mut guard = locked(&app.stream);
            if let Some(a) = guard.as_mut() {
                let since = a.net.last_reported.map_or(Duration::MAX, |t| now.duration_since(t));
                let gap = a.stream.announced_gap();
                if urgent || since >= info || (gap && since >= ASK_AGAIN) {
                    send_status_to = report(a, now, &mut out);
                }
            }
        }
        if let Some(to) = send_status_to {
            let _ = socket.send_to(&out, to);
        }
    }
}

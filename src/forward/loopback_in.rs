//! ALSA Loopback (`snd-aloop`, card ID `rooLoopback`) bit-perfect capture bridge.
//!
//! Enables proprietary ALSA-direct receivers such as **HQPlayer NAA (`networkaudiod`)** and
//! **Roon Bridge (RAAT)** to output up to **PCM 768 kHz / 32-bit** and **Native DSD512**
//! to `hw:rooLoopback,0,0` (supported natively by Linux 7.0 `snd-aloop`), while `rooNAA`
//! captures from `hw:rooLoopback,1,0` and forwards the bit-perfect stream to the selected
//! **DLNA Renderer** (e.g. Eversolo T8 / Aurender ACS10) or **Roo Bridge** receiver.
//!
//! Clock synchronization uses `snd-aloop`'s `"PCM Rate Shift 100000"` mixer control driven
//! by a gentle PI servo locked to the stream buffer fill level (±500 ppm, zero ASRC).

use std::fs;
use std::sync::atomic::AtomicU32;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::alsa::{Ctl, Pcm, SampleFormat};
use crate::now::{Heard, Phase, Song};
use crate::settings::OutputMode;
use crate::stream::{Encoding, Format, Stream};
use crate::{locked, log, App, Origin};

pub const LOOPBACK_CARD_ID: &str = "rooLoopback";
const TARGET_BUF_MS: f64 = 120.0;

#[derive(Debug, Clone, Default)]
struct LoopbackStatus {
    active: bool,
    rate: u32,
    is_dsd: bool,
    bits: u16,
    ppm: i64,
}

pub struct Loopback {
    pub gain: AtomicU32,
    status: Mutex<LoopbackStatus>,
}

impl Default for Loopback {
    fn default() -> Self {
        Self {
            gain: AtomicU32::new(65536),
            status: Mutex::new(LoopbackStatus::default()),
        }
    }
}

impl App {
    pub fn loopback_song(&self) -> Option<Heard> {
        let s = locked(&self.loopback.status);
        if !s.active || s.rate == 0 {
            return None;
        }
        let format = if s.is_dsd {
            let mult = (s.rate / 44_100).max(64);
            format!("NAA / Roon DSD{mult}")
        } else {
            let khz = if s.rate % 1000 == 0 {
                format!("{} kHz", s.rate / 1000)
            } else {
                format!("{:.1} kHz", s.rate as f64 / 1000.0)
            };
            format!("NAA / Roon PCM {khz} / {} bit", s.bits)
        };
        Some(Heard {
            song: Song {
                title: "HQPlayer NAA / Roon Bridge".into(),
                artist: "rooLoopback Forward".into(),
                album: String::new(),
                format,
                duration: None,
                art: Vec::new(),
            },
            phase: Phase::Playing,
            position: 0.0,
            next: None,
        })
    }
}

fn find_loopback_card() -> Option<u32> {
    let dir = fs::read_dir("/proc/asound").ok()?;
    for e in dir.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(card) = name.strip_prefix("card").and_then(|n| n.parse::<u32>().ok()) else { continue };
        let id = fs::read_to_string(format!("/proc/asound/card{card}/id")).unwrap_or_default();
        if id.trim() == LOOPBACK_CARD_ID {
            return Some(card);
        }
    }
    None
}

fn target_encoding(fmt: SampleFormat) -> (Encoding, u16) {
    match fmt {
        SampleFormat::S16Le => (Encoding::S16Le, 16),
        SampleFormat::S24Le3 => (Encoding::S24Le3, 24),
        SampleFormat::S24Le => (Encoding::S32Le, 24),
        SampleFormat::S32Le => (Encoding::S32Le, 32),
        SampleFormat::DsdU8
        | SampleFormat::DsdU16Le
        | SampleFormat::DsdU16Be
        | SampleFormat::DsdU32Le
        | SampleFormat::DsdU32Be => (Encoding::DsdU32Be, 1),
    }
}

/// Convert raw ALSA capture bytes from `fmt` into `rooNAA`'s canonical `Encoding` (`out`).
fn convert_captured(fmt: SampleFormat, src: &[u8], out: &mut Vec<u8>) {
    out.clear();
    match fmt {
        SampleFormat::S16Le | SampleFormat::S24Le3 | SampleFormat::S32Le | SampleFormat::DsdU32Be => {
            out.extend_from_slice(src);
        }
        SampleFormat::S24Le => {
            // ALSA S24_LE stores 24-bit sample in low 3 bytes of 32-bit word -> left-align to S32_LE
            out.reserve(src.len());
            for s in src.chunks_exact(4) {
                out.extend_from_slice(&[0, s[0], s[1], s[2]]);
            }
        }
        SampleFormat::DsdU32Le => {
            // Swap each 4-byte channel word from LE to BE (`DsdU32Be`)
            out.reserve(src.len());
            for w in src.chunks_exact(4) {
                out.extend_from_slice(&[w[3], w[2], w[1], w[0]]);
            }
        }
        SampleFormat::DsdU16Be => {
            // Two interleaved 16-bit stereo frames [L0,L1,R0,R1, L2,L3,R2,R3] -> [L0..L3, R0..R3]
            out.reserve(src.len());
            for f in src.chunks_exact(8) {
                out.extend_from_slice(&[f[0], f[1], f[4], f[5], f[2], f[3], f[6], f[7]]);
            }
        }
        SampleFormat::DsdU16Le => {
            out.reserve(src.len());
            for f in src.chunks_exact(8) {
                out.extend_from_slice(&[f[1], f[0], f[5], f[4], f[3], f[2], f[7], f[6]]);
            }
        }
        SampleFormat::DsdU8 => {
            // Four interleaved 8-bit stereo frames [L0,R0, L1,R1, L2,R2, L3,R3] -> [L0..L3, R0..R3]
            out.reserve(src.len());
            for f in src.chunks_exact(8) {
                out.extend_from_slice(&[f[0], f[2], f[4], f[6], f[1], f[3], f[5], f[7]]);
            }
        }
    }
}

fn finish_stream(app: &App, stream_id: u32, offset: u64) {
    let mut guard = locked(&app.stream);
    if let Some(a) = guard.as_mut().filter(|a| a.from == Origin::Loopback && a.stream.id == stream_id) {
        a.stream.end = Some(offset);
    }
}

pub fn supervise(app: Arc<App>) {
    let mut next_stream_id: u32 = 1;
    loop {
        let mode = locked(&app.settings).output.mode;
        if mode == OutputMode::Usb {
            {
                let mut st = locked(&app.loopback.status);
                st.active = false;
                st.rate = 0;
            }
            std::thread::sleep(Duration::from_millis(400));
            continue;
        }

        let Some(card) = find_loopback_card() else {
            std::thread::sleep(Duration::from_secs(2));
            continue;
        };
        let Ok(ctl) = Ctl::open(card) else {
            std::thread::sleep(Duration::from_millis(500));
            continue;
        };

        // Check both cable directions: playback on D0p -> capture on D1c (dev=1), or D1p -> D0c (dev=0)
        let mut active_cap_dev: Option<u32> = None;
        for cap_dev in [1u32, 0u32] {
            if let Some(aid) = ctl.find_id_for_device("PCM Slave Active", cap_dev, 0) {
                if ctl.read_i64(aid).unwrap_or(0) != 0 {
                    active_cap_dev = Some(cap_dev);
                    break;
                }
            }
        }
        let Some(cap_dev) = active_cap_dev else {
            {
                let mut st = locked(&app.loopback.status);
                st.active = false;
                st.rate = 0;
            }
            std::thread::sleep(Duration::from_millis(30));
            continue;
        };

        let active_id = ctl.find_id_for_device("PCM Slave Active", cap_dev, 0);
        let fmt_id = ctl.find_id_for_device("PCM Slave Format", cap_dev, 0);
        let rate_id = ctl.find_id_for_device("PCM Slave Rate", cap_dev, 0);
        let ch_id = ctl.find_id_for_device("PCM Slave Channels", cap_dev, 0);
        let shift_id = ctl.find_id_for_device("PCM Rate Shift 100000", cap_dev, 0);

        let raw_fmt = fmt_id.and_then(|id| ctl.read_i64(id)).unwrap_or(-1);
        let rate = rate_id.and_then(|id| ctl.read_i64(id)).unwrap_or(0).max(0) as u32;
        let channels = ch_id.and_then(|id| ctl.read_i64(id)).unwrap_or(0).max(0) as u16;
        let Some(fmt) = SampleFormat::from_alsa(raw_fmt) else {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        };
        if rate == 0 || channels != 2 {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }

        let capture_node = format!("/dev/snd/pcmC{card}D{cap_dev}c");
        let mut pcm = match Pcm::open_capture(&capture_node, fmt, rate, 2, 10_000, 80_000) {
            Ok(p) => p,
            Err(e) => {
                log!("rooLoopback: cannot open {capture_node} ({} @ {rate} Hz): {e}", fmt.name());
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
        };

        let (encoding, bits) = target_encoding(fmt);
        let stream_rate = if fmt.is_dsd() {
            rate.saturating_mul(fmt.bytes() as u32 * 8)
        } else {
            rate
        };
        let format = Format { encoding, rate: stream_rate, channels: 2 };
        let frame_rate = format.frame_rate() as u64;
        let cap_frames = (frame_rate * 400 / 1000).max(4096);
        let start_frames = (frame_rate * 80 / 1000).max(512);
        let stream_id = next_stream_id;
        next_stream_id = next_stream_id.wrapping_add(1).max(1);
        let stream = Stream::new(stream_id, format, cap_frames, start_frames);

        // Pass `rooplayer = true` so rooNAA bypasses its own upsampling and forwards
        // HQPlayer NAA / Roon Bridge PCM or Native DSD bit-perfectly as-is.
        if let Err(code) = app.begin(Origin::Loopback, stream, bits, true, |_| {}) {
            log!("rooLoopback: cannot acquire output ({code})");
            drop(pcm);
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }

        log!("rooLoopback: capturing {} @ {rate} Hz ({capture_node}) -> forwarding", fmt.name());
        {
            let mut st = locked(&app.loopback.status);
            st.active = true;
            st.rate = stream_rate;
            st.is_dsd = fmt.is_dsd();
            st.bits = bits;
            st.ppm = 0;
        }

        if let Some(sid) = shift_id {
            let _ = ctl.write_i64(sid, 100_000);
        }

        let src_frame_bytes = fmt.bytes() * 2;
        let dst_frame_bytes = format.frame_bytes();
        // Ensure chunk is a multiple of 4 frames for DSD8/DSD16 -> DsdU32Be packing
        let chunk_frames = ((pcm.period.clamp(64, 4096) + 3) / 4) * 4;
        let mut raw_buf = vec![0u8; chunk_frames * src_frame_bytes];
        let mut conv_buf = Vec::with_capacity(raw_buf.len());
        let mut offset: u64 = 0;
        let mut last_ctrl = Instant::now();
        let mut i_term: f64 = 0.0;
        let mut last_shift: i64 = 100_000;

        loop {
            if locked(&app.settings).output.mode == OutputMode::Usb {
                break;
            }
            if active_id.and_then(|id| ctl.read_i64(id)).unwrap_or(0) == 0 {
                log!("rooLoopback: playback stopped");
                break;
            }
            if rate_id.and_then(|id| ctl.read_i64(id)).unwrap_or(0) as u32 != rate
                || fmt_id.and_then(|id| ctl.read_i64(id)).unwrap_or(-1) != raw_fmt
            {
                log!("rooLoopback: format/rate changed, reopening");
                break;
            }

            let read_bytes = match pcm.read(&mut raw_buf) {
                Ok(n) if n > 0 => n,
                Ok(_) => continue,
                Err(e) if e.raw_os_error() == Some(libc::EPIPE) => {
                    let _ = pcm.prepare();
                    continue;
                }
                Err(e) => {
                    log!("rooLoopback: capture read ended ({e})");
                    break;
                }
            };

            let aligned = (read_bytes / (src_frame_bytes * 4).max(src_frame_bytes)) * (src_frame_bytes * 4).max(src_frame_bytes);
            let slice = if fmt.is_dsd() && fmt.bytes() < 4 { &raw_buf[..aligned] } else { &raw_buf[..read_bytes] };
            convert_captured(fmt, slice, &mut conv_buf);
            let frames = (conv_buf.len() / dst_frame_bytes) as u64;
            if frames == 0 {
                continue;
            }

            let buffered_ms = {
                let mut guard = locked(&app.stream);
                let Some(a) = guard.as_mut().filter(|a| a.from == Origin::Loopback && a.stream.id == stream_id) else {
                    break;
                };
                a.stream.insert(offset, &conv_buf);
                offset += frames;
                (a.stream.buffered() as f64 / frame_rate as f64) * 1000.0
            };

            // Gentle PI clock lock via `PCM Rate Shift 100000` (±500 ppm)
            if let Some(sid) = shift_id {
                if last_ctrl.elapsed() >= Duration::from_millis(100) {
                    let dt = last_ctrl.elapsed().as_secs_f64();
                    last_ctrl = Instant::now();
                    // If buffer is fuller than target, slow playback slightly (<100000); if emptier, speed up
                    let err_ms = TARGET_BUF_MS - buffered_ms;
                    i_term = (i_term + err_ms * dt * 0.4).clamp(-200.0, 200.0);
                    let ppm = (err_ms * 2.5 + i_term).clamp(-500.0, 500.0);
                    let shift = (100_000.0 + ppm * 0.1).round() as i64;
                    if (shift - last_shift).abs() >= 1 {
                        if ctl.write_i64(sid, shift) {
                            last_shift = shift;
                            locked(&app.loopback.status).ppm = (shift - 100_000) * 10;
                        }
                    }
                }
            }
        }

        if let Some(sid) = shift_id {
            let _ = ctl.write_i64(sid, 100_000);
        }
        finish_stream(&app, stream_id, offset);
        {
            let mut st = locked(&app.loopback.status);
            st.active = false;
            st.rate = 0;
            st.ppm = 0;
        }
        drop(pcm);
    }
}

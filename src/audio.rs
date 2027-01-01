//! The DAC: what it can do, and the thread that feeds it. The DAC's clock drives everything: this
//! thread writes when the device has room, and the sender adapts to that.

use std::fs;
use std::io::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::alsa::{self, Pcm, SampleFormat};
use crate::forward::bridge_out::BridgeOutput;
use crate::forward::dlna_out::{DlnaOutput, DlnaTarget};
use crate::settings::{DlnaDsdFormat, DsdMode, OutputMode, Settings};
use crate::stream::{Encoding, Format};
use crate::wire::State;
use crate::{log, locked, now_us, App, Origin};

/// Frame rates to ask the DAC for. As native DSD in groups of 32 bits, 705600 is DSD512.
const RATES: [u32; 17] = [
    44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000, 705_600, 768_000, 1_411_200, 1_536_000, 2_822_400, 3_072_000,
    5_644_800, 6_144_000, 11_289_600,
];
const DSD_BASES: [u32; 2] = [2_822_400, 3_072_000];

#[derive(Debug, Clone, PartialEq, Serialize, Default)]
pub struct Caps {
    pub pcm_rates: Vec<u32>,
    /// The widest samples that arrive at the DAC.
    pub pcm_bits: u16,
    /// Bit rates.
    pub dsd_native: Vec<u32>,
    pub dsd_dop: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Device {
    pub card: u32,
    pub node: String,
    pub name: String,
    pub usb_id: String,
    pub firmware: String,
    pub formats: Vec<(SampleFormat, Vec<u32>)>,
}

/// How a stream is handed to the DAC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    pub format: SampleFormat,
    pub rate: u32,
    /// Device frames for one frame of the stream.
    pub per_frame: usize,
    pub dop: bool,
}

impl Device {
    fn rates(&self, f: SampleFormat) -> &[u32] {
        self.formats.iter().find(|x| x.0 == f).map_or(&[], |x| &x.1)
    }

    pub fn caps(&self, dsd: DsdMode) -> Caps {
        let mut caps = Caps::default();
        for r in RATES {
            if r <= 768_000 && self.plan_pcm(r, 32).is_some() {
                caps.pcm_rates.push(r);
            }
        }
        caps.pcm_bits = [(SampleFormat::S32Le, 32), (SampleFormat::S24Le3, 24), (SampleFormat::S24Le, 24)]
            .into_iter()
            .find(|(f, _)| !self.rates(*f).is_empty())
            .map_or(16, |x| x.1);
        for base in DSD_BASES {
            for m in [1, 2, 4, 8, 16] {
                if dsd == DsdMode::Auto && self.plan_native(base * m).is_some() {
                    caps.dsd_native.push(base * m);
                }
                if dsd != DsdMode::Off && self.plan_dop(base * m).is_some() {
                    caps.dsd_dop.push(base * m);
                }
            }
        }
        caps.dsd_native.sort();
        caps.dsd_dop.sort();
        caps
    }

    fn plan_pcm(&self, rate: u32, bits: u16) -> Option<Plan> {
        use SampleFormat::*;
        let order: &[SampleFormat] = if bits <= 16 { &[S16Le, S32Le, S24Le3, S24Le] } else { &[S32Le, S24Le3, S24Le, S16Le] };
        let f = order.iter().find(|f| self.rates(**f).contains(&rate))?;
        Some(Plan { format: *f, rate, per_frame: 1, dop: false })
    }

    fn plan_native(&self, bit_rate: u32) -> Option<Plan> {
        use SampleFormat::*;
        [DsdU32Be, DsdU32Le, DsdU16Be, DsdU16Le, DsdU8].into_iter().find_map(|f| {
            let rate = bit_rate / (f.bytes() as u32 * 8);
            self.rates(f).contains(&rate).then_some(Plan { format: f, rate, per_frame: 4 / f.bytes(), dop: false })
        })
    }

    fn plan_dop(&self, bit_rate: u32) -> Option<Plan> {
        use SampleFormat::*;
        let rate = bit_rate / 16;
        let f = [S32Le, S24Le3, S24Le].into_iter().find(|f| rate <= 768_000 && self.rates(*f).contains(&rate))?;
        Some(Plan { format: f, rate, per_frame: 2, dop: true })
    }

    pub fn plan(&self, f: &Format, bits: u16, dsd: DsdMode) -> Option<Plan> {
        if f.channels != 2 {
            return None;
        }
        if !f.encoding.is_dsd() {
            return self.plan_pcm(f.rate, bits);
        }
        let native = if dsd == DsdMode::Auto { self.plan_native(f.rate) } else { None };
        native.or_else(|| if dsd == DsdMode::Off { None } else { self.plan_dop(f.rate) })
    }
}

/// `true` if the DAC gets every bit of a source with this many significant bits.
pub fn is_exact(plan: &Plan, bits: u16) -> bool {
    use SampleFormat::*;
    plan.format.is_dsd() || plan.dop || bits <= match plan.format {
        S16Le => 16,
        S24Le | S24Le3 => 24,
        _ => 32,
    }
}

fn read_trimmed(path: &str) -> String {
    fs::read_to_string(path).unwrap_or_default().trim().to_string()
}

/// Sound cards that can play, USB ones first.
pub fn list_cards() -> Vec<(u32, String, String, String)> {
    let mut out = Vec::new();
    let Ok(dir) = fs::read_dir("/proc/asound") else { return out };
    for e in dir.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(card) = name.strip_prefix("card").and_then(|n| n.parse::<u32>().ok()) else { continue };
        let card_id = read_trimmed(&format!("/proc/asound/card{card}/id"));
        if card_id == "UAC2Gadget" || card_id == crate::forward::loopback_in::LOOPBACK_CARD_ID {
            continue;
        }
        let Some(node) = (0..8).map(|d| format!("/dev/snd/pcmC{card}D{d}p")).find(|p| fs::metadata(p).is_ok()) else { continue };
        let usb = read_trimmed(&format!("/proc/asound/card{card}/usbid"));
        let title = fs::read_to_string("/proc/asound/cards")
            .unwrap_or_default()
            .lines()
            .find_map(|l| l.trim_start().strip_prefix(&format!("{card} [")).and_then(|r| r.split_once(" - ")).map(|x| x.1.trim().to_string()))
            .unwrap_or_else(|| read_trimmed(&format!("/proc/asound/card{card}/id")));
        out.push((card, node, title, usb));
    }
    out.sort_by_key(|c| (c.3.is_empty(), c.0));
    out
}

fn find_device(choice: &str) -> Option<Device> {
    let cards = list_cards();
    let (card, node, name, usb_id) = cards.iter().find(|c| !choice.is_empty() && c.3 == choice).or(cards.first())?.clone();
    let formats = match alsa::probe(&node, &RATES) {
        Ok(f) => f,
        Err(e) => {
            log!("cannot read what {name} supports: {e}");
            return None;
        }
    };
    let firmware = read_trimmed(&format!("/sys/class/sound/card{card}/device/../bcdDevice"));
    Some(Device { card, node, name, usb_id, firmware, formats })
}

/// A pretend DAC for tests on a computer: takes everything and can write what it hears to a file.
fn simulated() -> Option<Device> {
    std::env::var_os("ROONA_SIMULATED_DAC")?;
    use SampleFormat::*;
    let formats = [S16Le, S24Le3, S32Le, DsdU32Be].map(|f| (f, RATES[..10].to_vec())).to_vec();
    Some(Device { card: 0, node: String::new(), name: "Simulated DAC".into(), usb_id: "0000:0000".into(), firmware: String::new(), formats })
}

/// Builds a virtual `Device` when output mode is DLNA or Roo Bridge (no local USB DAC needed).
pub fn virtual_device(s: &Settings) -> Option<Device> {
    use SampleFormat::*;
    let pcm_rates = RATES[..10].to_vec(); // 44.1 kHz .. 768 kHz
    let dsd_rates = RATES[2..10].to_vec(); // 88.2 kHz .. 768 kHz (DSD64 .. DSD512 as 32-bit frames)
    match s.output.mode {
        OutputMode::Usb => None,
        OutputMode::Dlna => {
            if s.output.dlna_host.is_empty() || s.output.dlna_port == 0 || s.output.dlna_control_url.is_empty() {
                return None;
            }
            let mut formats = vec![
                (S16Le, pcm_rates.clone()),
                (S24Le3, pcm_rates.clone()),
                (S32Le, pcm_rates),
            ];
            if s.output.dlna_dsd != DlnaDsdFormat::Dop {
                formats.push((DsdU32Be, dsd_rates));
            }
            let name = if s.output.dlna_name.is_empty() {
                format!("DLNA ({})", s.output.dlna_host)
            } else {
                s.output.dlna_name.clone()
            };
            Some(Device {
                card: u32::MAX,
                node: format!("dlna://{}:{}{}", s.output.dlna_host, s.output.dlna_port, s.output.dlna_control_url),
                name,
                usb_id: format!("dlna:{}", s.output.dlna_host),
                firmware: format!("{:?}", s.output.dlna_dsd),
                formats,
            })
        }
        OutputMode::RooBridge => {
            if s.output.bridge_host.is_empty() {
                return None;
            }
            let formats = vec![
                (S16Le, pcm_rates.clone()),
                (S24Le3, pcm_rates.clone()),
                (S32Le, pcm_rates),
                (DsdU32Be, dsd_rates),
            ];
            let name = if s.output.bridge_name.is_empty() {
                format!("Roo Bridge ({})", s.output.bridge_host)
            } else {
                s.output.bridge_name.clone()
            };
            Some(Device {
                card: u32::MAX,
                node: format!("roobridge://{}:{}", s.output.bridge_host, s.output.bridge_port),
                name,
                usb_id: format!("roobridge:{}", s.output.bridge_host),
                firmware: "v1".into(),
                formats,
            })
        }
    }
}

enum Output {
    Alsa(Pcm),
    Dlna(DlnaOutput, Plan),
    RooBridge(BridgeOutput),
    Simulated { file: Option<fs::File>, started: Instant, written: u64, rate: f64, frame: usize, buffer: usize },
}

impl Output {
    fn open(dev: &Device, plan: &Plan, s: &Settings, bits: u16) -> std::io::Result<(Self, usize)> {
        if dev.node.starts_with("dlna://") {
            let target = DlnaTarget {
                friendly_name: dev.name.clone(),
                model_name: String::new(),
                host: s.output.dlna_host.clone(),
                port: s.output.dlna_port,
                control_url: s.output.dlna_control_url.clone(),
            };
            let (out, period) = DlnaOutput::open(target, plan, s.output.dlna_dsd)?;
            return Ok((Self::Dlna(out, *plan), period));
        }
        if dev.node.starts_with("roobridge://") {
            let (out, period) = BridgeOutput::open(&s.output.bridge_host, s.output.bridge_port, plan, bits, &s.name)?;
            return Ok((Self::RooBridge(out), period));
        }
        if dev.node.is_empty() {
            let path = std::env::var("ROONA_SIMULATED_DAC").unwrap_or_default();
            let ppm: f64 = std::env::var("ROONA_SIMULATED_PPM").ok().and_then(|v| v.parse().ok()).unwrap_or(0.0);
            let file = path.contains('/').then(|| fs::OpenOptions::new().create(true).append(true).open(path)).transpose()?;
            let rate = plan.rate as f64 * (1.0 + ppm / 1e6);
            let buffer = (plan.rate as u64 * s.usb_buffer_ms as u64 / 1000) as usize;
            let out = Self::Simulated { file, started: Instant::now(), written: 0, rate, frame: plan.format.bytes() * 2, buffer };
            return Ok((out, (plan.rate as u64 * s.usb_period_us as u64 / 1_000_000) as usize));
        }
        let pcm = Pcm::open(&dev.node, plan.format, plan.rate, 2, s.usb_period_us, s.usb_buffer_ms * 1000)?;
        let period = pcm.period;
        Ok((Self::Alsa(pcm), period))
    }

    fn write(&mut self, data: &[u8]) -> std::io::Result<()> {
        match self {
            Self::Alsa(p) => p.write(data),
            Self::Dlna(d, _) => d.write(data),
            Self::RooBridge(b) => b.write(data),
            Self::Simulated { file, started, written, rate, frame, buffer } => {
                if let Some(f) = file {
                    f.write_all(data)?;
                }
                *written += (data.len() / *frame) as u64;
                let due = written.saturating_sub(*buffer as u64) as f64 / *rate;
                std::thread::sleep(Duration::from_secs_f64(due).saturating_sub(started.elapsed()));
                Ok(())
            }
        }
    }

    fn delay(&self) -> u64 {
        match self {
            Self::Alsa(p) => p.delay(),
            Self::Dlna(d, plan) => d.delay(plan),
            Self::RooBridge(b) => b.delay(),
            Self::Simulated { started, written, rate, .. } => written.saturating_sub((started.elapsed().as_secs_f64() * *rate) as u64),
        }
    }

    fn recover(&mut self) -> std::io::Result<()> {
        match self {
            Self::Alsa(p) => p.prepare(),
            _ => Ok(()),
        }
    }
}

/// Rewrites stream frames as device frames. Never changes the value of a sample that fits.
struct Converter {
    from: Encoding,
    plan: Plan,
    dop_marker: bool,
}

impl Converter {
    fn run(&mut self, src: &[u8], out: &mut Vec<u8>) {
        out.clear();
        use SampleFormat::*;
        if self.from.is_dsd() {
            for f in src.chunks_exact(8) {
                let (l, r) = (&f[..4], &f[4..]);
                match (self.plan.dop, self.plan.format) {
                    (true, format) => {
                        for i in [0, 2] {
                            let mark = if self.dop_marker { 0xFA } else { 0x05 };
                            self.dop_marker = !self.dop_marker;
                            for c in [l, r] {
                                match format {
                                    S32Le => out.extend_from_slice(&[0, c[i + 1], c[i], mark]),
                                    S24Le => out.extend_from_slice(&[c[i + 1], c[i], mark, 0]),
                                    _ => out.extend_from_slice(&[c[i + 1], c[i], mark]),
                                }
                            }
                        }
                    }
                    (_, DsdU32Le) => {
                        for c in [l, r] {
                            out.extend_from_slice(&[c[3], c[2], c[1], c[0]]);
                        }
                    }
                    (_, DsdU16Be) => {
                        for i in [0, 2] {
                            out.extend_from_slice(&[l[i], l[i + 1], r[i], r[i + 1]]);
                        }
                    }
                    (_, DsdU16Le) => {
                        for i in [0, 2] {
                            out.extend_from_slice(&[l[i + 1], l[i], r[i + 1], r[i]]);
                        }
                    }
                    (_, DsdU8) => {
                        for i in 0..4 {
                            out.extend_from_slice(&[l[i], r[i]]);
                        }
                    }
                    _ => out.extend_from_slice(f),
                }
            }
            return;
        }
        match (self.from, self.plan.format) {
            (Encoding::S16Le, S16Le) | (Encoding::S24Le3, S24Le3) | (Encoding::S32Le, S32Le) => out.extend_from_slice(src),
            (from, to) => {
                for s in src.chunks_exact(from.sample_bytes()) {
                    // Left-aligned in 32 bits
                    let v = match from {
                        Encoding::S16Le => [0, 0, s[0], s[1]],
                        Encoding::S24Le3 => [0, s[0], s[1], s[2]],
                        _ => [s[0], s[1], s[2], s[3]],
                    };
                    match to {
                        S16Le => out.extend_from_slice(&v[2..]),
                        S24Le3 => out.extend_from_slice(&v[1..]),
                        S24Le => out.extend_from_slice(&[v[1], v[2], v[3], if v[3] & 0x80 != 0 { 0xFF } else { 0 }]),
                        _ => out.extend_from_slice(&v),
                    }
                }
            }
        }
    }
}

/// Moves evenly from one volume to the other. Full volume leaves everything as it is. DSD can only be
/// muted.
fn apply_gain(frames: &mut [u8], encoding: Encoding, from: u32, to: u32) {
    if from == 65536 && to == 65536 {
        return;
    }
    if encoding.is_dsd() {
        if to == 0 {
            frames.fill(encoding.silence());
        }
        return;
    }
    let bytes = encoding.sample_bytes();
    let count = (frames.len() / (bytes * 2)).max(1) as i64;
    for (i, f) in frames.chunks_exact_mut(bytes * 2).enumerate() {
        let g = from as i64 + (to as i64 - from as i64) * (i as i64 + 1) / count;
        for s in f.chunks_exact_mut(bytes) {
            let mut b = [0u8; 4];
            b[4 - bytes..].copy_from_slice(s);
            let shift = 8 * (4 - bytes as u32);
            let v = (i32::from_le_bytes(b) >> shift) as i64;
            let v = ((v * g + 32768) >> 16) as i32;
            s.copy_from_slice(&(v << shift).to_le_bytes()[4 - bytes..]);
        }
    }
}

/// What the DAC does now, for the web page.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Playing {
    pub device_format: String,
    pub rate: u32,
    pub dop: bool,
    pub native_dsd: bool,
    pub exact: bool,
    pub period_frames: usize,
}

/// Returns `(pid, comm)` of the process currently holding any playback PCM on `card`, if any.
pub fn dac_owner_pid(card: u32) -> Option<(u32, String)> {
    let dir = fs::read_dir(format!("/proc/asound/card{card}")).ok()?;
    for e in dir.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !(name.starts_with("pcm") && name.ends_with('p')) {
            continue;
        }
        let status = fs::read_to_string(e.path().join("sub0/status")).unwrap_or_default();
        for line in status.lines() {
            if let Some(rest) = line.trim().strip_prefix("owner_pid") {
                let pid_str = rest.trim_start_matches([':', ' ', '\t']);
                if let Ok(pid) = pid_str.parse::<u32>() {
                    if pid > 0 {
                        let comm = read_trimmed(&format!("/proc/{pid}/comm"));
                        return Some((pid, comm));
                    }
                }
            }
        }
    }
    None
}

/// Returns the ALSA card index of the currently selected USB DAC, if any.
pub fn active_card(app: &App) -> Option<u32> {
    if let Some(dev) = locked(&app.device).as_ref() {
        return Some(dev.card);
    }
    let choice = locked(&app.settings).device.clone();
    let cards = list_cards();
    cards.iter().find(|c| !choice.is_empty() && c.3 == choice).or(cards.first()).map(|c| c.0)
}

/// Preempts an external audio daemon (HQPlayer NAA or Roon Bridge) that currently holds `card`.
/// Returns `Some(pid)` if a takeover signal/bounce was issued.
pub fn preempt_external_holder(app: &App, card: u32, force_kill: bool) -> Option<u32> {
    let (pid, comm) = dac_owner_pid(card)?;
    if pid == std::process::id() {
        return None;
    }
    let lower = comm.to_ascii_lowercase();
    let cmdline = fs::read_to_string(format!("/proc/{pid}/cmdline"))
        .unwrap_or_default()
        .replace('\0', " ")
        .to_ascii_lowercase();
    if lower.contains("networkaudiod") || cmdline.contains("networkaudiod") {
        log!("last-in wins: taking over DAC from HQPlayer NAA (pid {pid})");
        if force_kill {
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        } else {
            app.naa_bounce();
        }
        return Some(pid);
    }
    if lower.contains("raat") || lower.contains("roon") || cmdline.contains("raatserver") || cmdline.contains("roonbridge") {
        let sig = if force_kill { libc::SIGKILL } else { libc::SIGTERM };
        log!("last-in wins: taking over DAC from Roon Bridge ({comm} pid {pid})");
        unsafe { libc::kill(pid as libc::pid_t, sig) };
        return Some(pid);
    }
    None
}

/// Looks for the DAC (or updates virtual DLNA / Roo Bridge output) while nothing is playing.
pub fn watch_devices(app: Arc<App>) {
    let mut seen: Option<(Vec<(u32, String, String, String)>, String, crate::settings::OutputSettings)> = None;
    loop {
        let s = locked(&app.settings).clone();
        let choice = s.device.clone();
        let cards = if s.output.mode == OutputMode::Usb { list_cards() } else { Vec::new() };
        let now = (cards, choice.clone(), s.output.clone());
        let busy = locked(&app.playing).is_some();
        if app.rescan.swap(false, std::sync::atomic::Ordering::SeqCst) || (seen.as_ref() != Some(&now) && !busy) {
            let dev = if s.output.mode != OutputMode::Usb {
                virtual_device(&s)
            } else {
                simulated().or_else(|| find_device(&choice))
            };
            let failed = s.output.mode == OutputMode::Usb && dev.is_none() && !now.0.is_empty();
            {
                let mut cur = locked(&app.device);
                // If probe only failed because HQPlayer NAA or Roon Bridge is currently holding the DAC,
                // keep the cached Device info so rooNAA can still preempt and take over when requested.
                let keep_cached = failed && cur.as_ref().is_some_and(|d| now.0.iter().any(|c| c.0 == d.card));
                if !keep_cached && *cur != dev {
                    match &dev {
                        Some(d) => log!("Output: {} ({}, {})", d.name, d.usb_id, d.firmware),
                        None => log!("no output device"),
                    }
                    *cur = dev;
                }
            }
            app.caps_changed();
            // A device that was busy is asked again
            seen = (!failed).then_some(now);
        }
        std::thread::sleep(Duration::from_millis(700));
    }
}

struct Running {
    out: Output,
    conv: Converter,
    period: usize,
    encoding: Encoding,
    idle_since: Option<Instant>,
    release_after: Duration,
    /// At the end of the last period.
    gain: u32,
    /// What the gain belongs to.
    playing: Option<(Origin, u32)>,
    /// When a soft end has left the device.
    quiet_at: Instant,
}

impl Running {
    /// Plays the last moment of what was replaced or stopped. `None` if there is nothing.
    fn fade_out(&mut self, app: &App, frames: &mut Vec<u8>, device: &mut Vec<u8>) -> Option<std::io::Result<()>> {
        let mut leaving = locked(&app.leaving);
        let a = leaving.as_mut()?;
        if (a.plan, a.encoding()) != (self.conv.plan, self.encoding) {
            *leaving = None;
            return None;
        }
        let n = (self.period / self.conv.plan.per_frame).max(1);
        frames.resize(n * self.encoding.sample_bytes() * 2, 0);
        let real = match &a.upsampling {
            Some(u) => u.0.pull(&mut a.stream, frames).0,
            None => a.stream.pull(frames),
        };
        if real < n as u64 {
            *leaving = None;
        }
        drop(leaving);
        apply_gain(frames, self.encoding, self.gain, self.gain);
        self.conv.run(frames, device);
        let written = self.out.write(device);
        self.note_soft_end();
        Some(written)
    }

    fn note_soft_end(&mut self) {
        self.quiet_at = Instant::now() + Duration::from_secs_f64((self.out.delay() as f64 / self.conv.plan.rate as f64).min(0.6));
    }

    /// Before the device is closed: it would drop what it still holds, and with it the soft end.
    fn let_out(&self) {
        std::thread::sleep(self.quiet_at.saturating_duration_since(Instant::now()));
    }
}

/// Plays whatever stream is open. Between two streams of the same format the DAC gets silence, so
/// that it does not lose its lock.
pub fn play(app: Arc<App>) {
    crate::system::make_realtime(80, 3);
    let mut run: Option<Running> = None;
    let (mut frames, mut device) = (Vec::new(), Vec::new());
    loop {
        if app.release_dac.swap(false, std::sync::atomic::Ordering::SeqCst) {
            run = None;
            *locked(&app.playing) = None;
            *locked(&app.leaving) = None;
        }
        if let Some(r) = run.as_mut() {
            if let Some(last) = r.fade_out(&app, &mut frames, &mut device) {
                if last.is_err() {
                    *locked(&app.leaving) = None;
                }
                continue;
            }
        } else {
            *locked(&app.leaving) = None;
        }
        let wanted = locked(&app.stream).as_mut().map(|a| {
            if std::mem::take(&mut a.restart) {
                run = None;
            }
            (a.plan, a.encoding())
        });
        let fits = |r: &Running, (plan, enc): &(Plan, Encoding)| r.conv.plan == *plan && r.encoding == *enc;
        if let (Some(r), Some(w)) = (&run, &wanted) {
            if !fits(r, w) {
                r.let_out();
                run = None;
            }
        }
        if run.is_none() {
            let Some((plan, encoding)) = wanted else {
                *locked(&app.playing) = None;
                std::thread::park_timeout(Duration::from_millis(20));
                continue;
            };
            let Some(dev) = locked(&app.device).clone() else {
                app.fail_stream("no_device");
                continue;
            };
            let settings = locked(&app.settings).clone();
            let src_bits = locked(&app.stream).as_ref().map_or(32, |a| a.bits);
            let opened = match Output::open(&dev, &plan, &settings, src_bits) {
                Ok(v) => Ok(v),
                Err(e) if dev.card != u32::MAX && e.raw_os_error() == Some(libc::EBUSY) => {
                    // Last-in wins: if HQPlayer NAA or Roon Bridge is holding the DAC, preempt it and retry.
                    let mut last_err = e;
                    if preempt_external_holder(&app, dev.card, false).is_some() {
                        let start = Instant::now();
                        let mut killed = false;
                        let mut res = Err(last_err);
                        while start.elapsed() < Duration::from_millis(1800) {
                            std::thread::sleep(Duration::from_millis(50));
                            if start.elapsed() > Duration::from_millis(900) && !killed {
                                killed = true;
                                preempt_external_holder(&app, dev.card, true);
                            }
                            match Output::open(&dev, &plan, &settings, src_bits) {
                                Ok(v) => {
                                    res = Ok(v);
                                    break;
                                }
                                Err(err) if err.raw_os_error() == Some(libc::EBUSY) => {
                                    last_err = err;
                                    res = Err(last_err);
                                }
                                Err(err) => {
                                    res = Err(err);
                                    break;
                                }
                            }
                        }
                        res
                    } else {
                        Err(last_err)
                    }
                }
                Err(e) => Err(e),
            };
            match opened {
                Ok((out, period)) => {
                    let (bits, upsampled) = locked(&app.stream).as_ref().map_or((32, false), |a| (a.bits, a.upsampling.is_some()));
                    log!("Output opened: {} at {} Hz{}, period {period}", plan.format.name(), plan.rate, if plan.dop { " (DoP)" } else { "" });
                    *locked(&app.playing) = Some(Playing {
                        device_format: plan.format.name().into(),
                        rate: plan.rate,
                        dop: plan.dop,
                        native_dsd: plan.format.is_dsd(),
                        exact: !upsampled && is_exact(&plan, bits),
                        period_frames: period,
                    });
                    let mut r = Running { out, conv: Converter { from: encoding, plan, dop_marker: false }, period, encoding, idle_since: None, release_after: Duration::from_secs(settings.release_after_s as u64), gain: 65536, playing: None, quiet_at: Instant::now() };
                    // The first moments get lost while a USB DAC adjusts to another rate; skip for network targets
                    let mute_ms = if dev.card == u32::MAX { 0 } else { settings.relock_mute_ms };
                    let frame = encoding.sample_bytes() * 2;
                    let mute = (plan.rate as u64 / plan.per_frame as u64 * mute_ms as u64 / 1000) as usize;
                    frames.clear();
                    frames.resize(mute * frame, encoding.silence());
                    let mut ok = true;
                    for part in frames.chunks((period / plan.per_frame).max(1) * frame) {
                        r.conv.run(part, &mut device);
                        ok &= r.out.write(&device).is_ok();
                    }
                    if !ok {
                        log!("the DAC refused the silence at the start");
                    }
                    run = Some(r);
                }
                Err(e) => {
                    log!("the DAC cannot be opened: {e}");
                    app.fail_stream("device_error");
                }
            }
            continue;
        }

        let r = run.as_mut().expect("checked above");
        let fb = r.encoding.sample_bytes() * 2;
        let n = (r.period / r.conv.plan.per_frame).max(1);
        frames.resize(n * fb, 0);
        let mut close = false;
        let (mut gain, mut soft_end) = (r.gain, false);
        {
            let mut guard = locked(&app.stream);
            match guard.as_mut() {
                Some(a) if fits(r, &(a.plan, a.encoding())) => {
                    r.idle_since = None;
                    gain = app.volume_of(a.from).load(std::sync::atomic::Ordering::Relaxed);
                    if a.upsampling.is_some() && gain > 0 {
                        // The volume is already in it. Only silence comes at once
                        gain = 65536;
                    }
                    let playing = Some((a.from, a.stream.id));
                    if r.playing != playing {
                        // Never from the volume of something else to this one
                        (r.playing, r.gain) = (playing, gain);
                    }
                    let underruns = a.stream.underruns;
                    let (real, before) = match &a.upsampling {
                        Some(u) => u.0.pull(&mut a.stream, &mut frames),
                        None => {
                            let before = a.stream.read_position();
                            (a.stream.pull(&mut frames), before)
                        }
                    };
                    let in_source = |frames: u64| match &a.upsampling {
                        Some(u) => u.0.source_position(frames).min(a.stream.read_position()),
                        None => frames,
                    };
                    if a.stream.underruns != underruns {
                        let position = in_source(before) as f64 / a.stream.format.frame_rate() as f64;
                        let slow = a.upsampling.as_ref().is_some_and(|u| u.0.status().too_slow);
                        log!("no audio left at {position:.1} s, {}", if slow { "the upsampling is too slow" } else if a.stream.announced_gap() { "packets are missing" } else { "nothing was sent" });
                    }
                    // The device still holds the newest frames; the last of them may be silence
                    let behind = r.out.delay() / r.conv.plan.per_frame as u64;
                    a.stream.played = a.stream.played.max(in_source(before.saturating_sub(behind.saturating_sub(a.silence))));
                    if a.stream.paused && real > 0 {
                        soft_end = true;
                    }
                    a.silence = if real > 0 { n as u64 - real } else { a.silence + n as u64 };
                    let state = a.stream.state();
                    a.stream.played_at_us = now_us();
                    if state == State::Ended && a.stream.played >= a.stream.read_position() && !a.reported_end {
                        a.reported_end = true;
                        if a.from == Origin::Bridge {
                            app.notify_end(a.stream.id);
                        }
                    }
                }
                Some(_) => close = true,
                None => {
                    frames.fill(r.encoding.silence());
                    let since = *r.idle_since.get_or_insert_with(Instant::now);
                    close = since.elapsed() > r.release_after;
                }
            }
        }
        if close {
            run = None;
            continue;
        }
        apply_gain(&mut frames, r.encoding, r.gain, gain);
        r.gain = gain;
        r.conv.run(&frames, &mut device);
        let written = r.out.write(&device);
        if soft_end {
            r.note_soft_end();
        }
        if let Err(e) = written {
            if e.raw_os_error() == Some(libc::EPIPE) {
                app.count_xrun();
                if r.out.recover().is_ok() && r.out.write(&device).is_ok() {
                    continue;
                }
            }
            log!("the DAC stopped: {e}");
            run = None;
            *locked(&app.playing) = None;
            app.fail_stream("device_lost");
            app.rescan.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn convert(from: Encoding, format: SampleFormat, dop: bool, src: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        Converter { from, plan: Plan { format, rate: 1, per_frame: 1, dop }, dop_marker: false }.run(src, &mut out);
        out
    }

    #[test]
    fn samples_keep_their_value_in_every_container() {
        use SampleFormat::*;
        assert_eq!(convert(Encoding::S24Le3, S32Le, false, &[1, 2, 3, 4, 5, 6]), [0, 1, 2, 3, 0, 4, 5, 6]);
        assert_eq!(convert(Encoding::S32Le, S24Le3, false, &[0, 1, 2, 3, 0, 4, 5, 6]), [1, 2, 3, 4, 5, 6]);
        assert_eq!(convert(Encoding::S24Le3, S24Le, false, &[1, 2, 0x83]), [1, 2, 0x83, 0xFF]);
        let dsd = [1, 2, 3, 4, 5, 6, 7, 8];
        assert_eq!(convert(Encoding::DsdU32Be, DsdU32Be, false, &dsd), dsd);
        assert_eq!(convert(Encoding::DsdU32Be, DsdU32Le, false, &dsd), [4, 3, 2, 1, 8, 7, 6, 5]);
        assert_eq!(convert(Encoding::DsdU32Be, DsdU8, false, &dsd), [1, 5, 2, 6, 3, 7, 4, 8]);
        assert_eq!(convert(Encoding::DsdU32Be, DsdU16Le, false, &dsd), [2, 1, 6, 5, 4, 3, 8, 7]);
        assert_eq!(convert(Encoding::DsdU32Be, S24Le3, true, &dsd), [2, 1, 5, 6, 5, 5, 4, 3, 0xFA, 8, 7, 0xFA]);
        assert_eq!(convert(Encoding::DsdU32Be, S32Le, true, &dsd)[..8], [0, 2, 1, 5, 0, 6, 5, 5]);
    }

    #[test]
    fn volume_changes_evenly_and_full_volume_changes_nothing() {
        let mut f: Vec<u8> = [8_000_000i32, -8_000_000].iter().cycle().take(8).flat_map(|v| v.to_le_bytes()).collect();
        let original = f.clone();
        apply_gain(&mut f, Encoding::S32Le, 65536, 65536);
        assert_eq!(f, original);
        apply_gain(&mut f, Encoding::S32Le, 65536, 0);
        let v: Vec<i32> = f.chunks(4).map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
        assert_eq!(v, [6_000_000, -6_000_000, 4_000_000, -4_000_000, 2_000_000, -2_000_000, 0, 0]);
        let mut s = [0u8, 0, 0x40, 0, 0, 0xC0];
        apply_gain(&mut s, Encoding::S24Le3, 32768, 32768);
        assert_eq!(s, [0, 0, 0x20, 0, 0, 0xE0]);
    }

    #[test]
    fn dsd_goes_natively_if_possible_and_otherwise_as_dop() {
        let mut d = Device {
            card: 0,
            node: String::new(),
            name: String::new(),
            usb_id: String::new(),
            firmware: String::new(),
            formats: vec![(SampleFormat::S32Le, vec![44_100, 176_400, 352_800]), (SampleFormat::DsdU32Be, vec![88_200, 705_600])],
        };
        let f = |rate| Format { encoding: Encoding::DsdU32Be, rate, channels: 2 };
        assert_eq!(d.plan(&f(22_579_200), 1, DsdMode::Auto).unwrap(), Plan { format: SampleFormat::DsdU32Be, rate: 705_600, per_frame: 1, dop: false });
        assert_eq!(d.plan(&f(5_644_800), 1, DsdMode::Auto).unwrap(), Plan { format: SampleFormat::S32Le, rate: 352_800, per_frame: 2, dop: true });
        assert!(d.plan(&f(2_822_400), 1, DsdMode::Dop).unwrap().dop);
        assert_eq!(d.plan(&f(2_822_400), 1, DsdMode::Off), None);
        let caps = d.caps(DsdMode::Auto);
        assert_eq!((caps.dsd_native, caps.dsd_dop, caps.pcm_bits), (vec![2_822_400, 22_579_200], vec![2_822_400, 5_644_800], 32));
        d.formats.remove(1);
        assert_eq!(d.plan(&f(22_579_200), 1, DsdMode::Auto), None);
    }
}

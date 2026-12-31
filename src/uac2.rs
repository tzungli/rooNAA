//! USB Audio Class 2.0 Gadget (UAC2) input: turns the Raspberry Pi's USB-C OTG port
//! into a plug-and-play 24-bit / 44.1–192 kHz USB audio interface for Windows, macOS,
//! Android, iOS, or game consoles, routing incoming PCM directly through rooNAA's
//! 64-bit upsampling / DSD modulation pipeline to the connected USB DAC.
//!
//! Clock synchronization uses Linux `usb_f_uac2`'s asynchronous USB feedback endpoint
//! (`Capture Pitch 1000000` ALSA control) driven by a gentle PI loop locked to the
//! physical USB DAC's own crystal clock — zero ASRC distortion, zero drift.

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use std::{fs, io};

use serde_json::{json, Value};

use crate::alsa::{Ctl, Pcm, SampleFormat};
use crate::now::{Heard, Phase, Song};
use crate::stream::{Encoding, Format, Stream};
use crate::{locked, log, system, App, Origin};

const GADGET_ROOT: &str = "/sys/kernel/config/usb_gadget/roona_uac2";
const SUPPORTED_RATES: &str = "44100,48000,88200,96000,176400,192000";
/// Target buffer depth (ms) for low-latency video/gaming lip-sync.
const TARGET_BUF_MS: f64 = 35.0;

#[derive(Debug, Clone, Default)]
struct Status {
    /// "off" | "no_udc" | "ready" | "streaming" | "failed"
    state: &'static str,
    rate: u32,
    ppm: i64,
    udc: String,
    detail: String,
    failure: Option<&'static str>,
}

pub struct Uac2 {
    leaving: AtomicBool,
    pub gain: AtomicU32,
    status: Mutex<Status>,
    wake: (Mutex<u64>, Condvar),
}

impl Default for Uac2 {
    fn default() -> Self {
        Self {
            leaving: AtomicBool::new(false),
            gain: AtomicU32::new(65536),
            status: Mutex::new(Status { state: "off", ..Status::default() }),
            wake: (Mutex::new(0), Condvar::new()),
        }
    }
}

impl Uac2 {
    pub fn notify(&self) {
        let mut g = locked(&self.wake.0);
        *g = g.wrapping_add(1);
        self.wake.1.notify_all();
    }

    pub fn set_failure(&self, code: &'static str) {
        locked(&self.status).failure = Some(code);
    }

    fn wait_change(&self, seen: &mut u64, timeout: Duration) {
        let g = locked(&self.wake.0);
        if *g != *seen {
            *seen = *g;
            return;
        }
        let (g, _) = self.wake.1.wait_timeout(g, timeout).unwrap_or_else(|e| e.into_inner());
        *seen = *g;
    }
}

impl App {
    pub fn uac2_status(&self) -> Value {
        let s = locked(&self.uac2.status).clone();
        json!({
            "state": s.state,
            "rate": s.rate,
            "ppm": s.ppm,
            "udc": s.udc,
            "detail": s.detail,
            "error": s.failure,
        })
    }

    pub fn uac2_changed(&self) {
        self.uac2.notify();
    }

    pub fn uac2_leave(&self) {
        self.uac2.leaving.store(true, Ordering::SeqCst);
        self.uac2.notify();
    }

    pub fn uac2_song(&self) -> Option<Heard> {
        let s = locked(&self.uac2.status);
        if s.state != "streaming" || s.rate == 0 {
            return None;
        }
        let khz = if s.rate % 1000 == 0 {
            format!("{} kHz", s.rate / 1000)
        } else {
            format!("{:.1} kHz", s.rate as f64 / 1000.0)
        };
        Some(Heard {
            song: Song {
                title: "USB Audio Input".into(),
                artist: "UAC2 Gadget".into(),
                album: String::new(),
                format: format!("USB PCM {khz} / 24 bit"),
                duration: None,
                art: Vec::new(),
            },
            phase: Phase::Playing,
            position: 0.0,
            next: None,
        })
    }
}

fn find_udc() -> Option<String> {
    let entries = fs::read_dir("/sys/class/udc").ok()?;
    let mut names: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .collect();
    names.sort();
    names.into_iter().next()
}

fn find_uac2_card() -> Option<u32> {
    let dir = fs::read_dir("/proc/asound").ok()?;
    for e in dir.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(card) = name.strip_prefix("card").and_then(|n| n.parse::<u32>().ok()) else { continue };
        let id = fs::read_to_string(format!("/proc/asound/card{card}/id")).unwrap_or_default();
        if id.trim() == "UAC2Gadget" {
            return Some(card);
        }
    }
    None
}

fn write_attr(path: &Path, val: &str) -> io::Result<()> {
    fs::write(path, val)
}

fn setup_gadget(name: &str, serial: &str) -> Result<String, String> {
    if !system::on_device() {
        return Err("not_on_device".into());
    }
    // Load required kernel modules on demand
    for m in ["libcomposite", "dwc2", "usb_f_uac2"] {
        let _ = Command::new("modprobe").arg(m).output();
    }
    if !Path::new("/sys/kernel/config/usb_gadget").exists() {
        let _ = Command::new("mount").args(["-t", "configfs", "none", "/sys/kernel/config"]).output();
    }
    if !Path::new("/sys/kernel/config/usb_gadget").exists() {
        return Err("no_configfs".into());
    }
    let udc = find_udc().ok_or_else(|| "no_udc".to_string())?;
    teardown_gadget();

    let g = PathBuf::from(GADGET_ROOT);
    let str_dir = g.join("strings/0x409");
    let cfg_dir = g.join("configs/c.1");
    let cfg_str = cfg_dir.join("strings/0x409");
    let fn_dir = g.join("functions/uac2.usb0");

    let mk = |p: &Path| fs::create_dir_all(p).map_err(|e| format!("gadget mkdir {}: {e}", p.display()));
    mk(&str_dir)?;
    mk(&cfg_str)?;
    mk(&fn_dir)?;

    let prod = format!("{name} USB Audio");
    let clean_serial: String = serial.chars().filter(|c| c.is_ascii_alphanumeric()).take(24).collect();
    let serial_str = if clean_serial.is_empty() { "ROONAA0001".to_string() } else { clean_serial };

    let set = |p: PathBuf, v: &str| write_attr(&p, v).map_err(|e| format!("gadget write {}: {e}", p.display()));
    set(g.join("idVendor"), "0x1d6b")?;
    set(g.join("idProduct"), "0x0104")?;
    set(g.join("bcdDevice"), "0x0100")?;
    set(g.join("bcdUSB"), "0x0200")?;
    set(str_dir.join("serialnumber"), &serial_str)?;
    set(str_dir.join("manufacturer"), "rooNAA")?;
    set(str_dir.join("product"), &prod)?;

    set(cfg_dir.join("MaxPower"), "100")?;
    set(cfg_str.join("configuration"), "UAC2 Audio")?;

    // Playback-only USB DAC device on the host (Host -> Pi capture direction only; no mic).
    set(fn_dir.join("p_chmask"), "0")?;
    set(fn_dir.join("c_chmask"), "3")?;
    set(fn_dir.join("c_srate"), SUPPORTED_RATES)?;
    set(fn_dir.join("c_ssize"), "3")?; // 24-bit S24_3LE: universal across Win/Mac/iOS/Android/Consoles
    let _ = write_attr(&fn_dir.join("c_sync"), "asynchronous");
    let _ = write_attr(&fn_dir.join("function_name"), &prod);

    symlink(&fn_dir, cfg_dir.join("uac2.usb0")).map_err(|e| format!("gadget link: {e}"))?;
    set(g.join("UDC"), &udc)?;
    Ok(udc)
}

fn teardown_gadget() {
    let g = PathBuf::from(GADGET_ROOT);
    if !g.exists() {
        return;
    }
    let _ = fs::write(g.join("UDC"), "\n");
    let _ = fs::remove_file(g.join("configs/c.1/uac2.usb0"));
    let _ = fs::remove_dir(g.join("configs/c.1/strings/0x409"));
    let _ = fs::remove_dir(g.join("configs/c.1"));
    let _ = fs::remove_dir(g.join("functions/uac2.usb0"));
    let _ = fs::remove_dir(g.join("strings/0x409"));
    let _ = fs::remove_dir(&g);
}

fn stop_uac2_stream(app: &App, stream_id: u32) {
    let mut s = locked(&app.stream);
    if s.as_ref().is_some_and(|a| a.from == Origin::Uac2 && a.stream.id == stream_id) {
        app.replace_stream(&mut s, None);
    }
}

/// Supervises the UAC2 Gadget and bridges incoming USB audio from host PC/phone/console
/// into rooNAA's upsampling + DAC pipeline with hardware asynchronous clock lock.
pub fn supervise(app: Arc<App>) {
    let mut seen = 0u64;
    let mut active_gadget: Option<String> = None; // device name bound to gadget
    let mut next_stream_id: u32 = 1;

    loop {
        let leaving = app.uac2.leaving.load(Ordering::Acquire);
        let (enabled, name) = {
            let s = locked(&app.settings);
            (s.uac2.enabled && !leaving, s.name.clone())
        };

        // Tear down gadget if disabled, leaving, or device name changed
        if !enabled || active_gadget.as_ref().is_some_and(|n| *n != name) {
            if active_gadget.take().is_some() {
                log!("UAC2: tearing down USB Audio Gadget");
                teardown_gadget();
            }
            if !enabled {
                {
                    let mut st = locked(&app.uac2.status);
                    st.state = "off";
                    st.rate = 0;
                    st.ppm = 0;
                    st.detail.clear();
                    st.failure = None;
                }
                if leaving {
                    return;
                }
                app.uac2.wait_change(&mut seen, Duration::from_secs(2));
                continue;
            }
        }

        // Bring up gadget if not active
        if active_gadget.is_none() {
            match setup_gadget(&name, &app.id) {
                Ok(udc) => {
                    log!("UAC2: USB Audio Gadget active on {udc} as '{name} USB Audio'");
                    active_gadget = Some(name.clone());
                    let mut st = locked(&app.uac2.status);
                    st.state = "ready";
                    st.udc = udc;
                    st.detail.clear();
                    st.failure = None;
                }
                Err(e) => {
                    log!("UAC2: setup failed ({e})");
                    let mut st = locked(&app.uac2.status);
                    st.state = if e == "no_udc" { "no_udc" } else { "failed" };
                    st.detail = e;
                    drop(st);
                    app.uac2.wait_change(&mut seen, Duration::from_secs(5));
                    continue;
                }
            }
        }

        // Wait for ALSA card `UAC2Gadget` to appear
        let Some(card) = find_uac2_card() else {
            app.uac2.wait_change(&mut seen, Duration::from_millis(250));
            continue;
        };
        let Ok(ctl) = Ctl::open(card) else {
            app.uac2.wait_change(&mut seen, Duration::from_millis(250));
            continue;
        };
        let rate_id = ctl.find_id("Capture Rate");
        let pitch_id = ctl.find_id("Capture Pitch 1000000");

        // Poll host sample rate; when host starts playing, stream immediately
        let rate = rate_id.and_then(|id| ctl.read_i64(id)).unwrap_or(0).max(0) as u32;
        if rate == 0 {
            {
                let mut st = locked(&app.uac2.status);
                if st.state != "ready" {
                    st.state = "ready";
                    st.rate = 0;
                    st.ppm = 0;
                }
            }
            app.uac2.wait_change(&mut seen, Duration::from_millis(30));
            continue;
        }

        // Host started streaming at `rate` Hz (24-bit S24_3LE stereo)!
        let capture_node = format!("/dev/snd/pcmC{card}D0c");
        let mut pcm = match Pcm::open_capture(&capture_node, SampleFormat::S24Le3, rate, 2, 4_000, 20_000) {
            Ok(p) => p,
            Err(e) => {
                log!("UAC2: cannot open {capture_node} at {rate} Hz: {e}");
                app.uac2.wait_change(&mut seen, Duration::from_millis(200));
                continue;
            }
        };

        let stream_id = next_stream_id;
        next_stream_id = next_stream_id.wrapping_add(1).max(1);
        let format = Format { encoding: Encoding::S24Le3, rate, channels: 2 };
        let cap_frames = (rate as u64 * 180 / 1000).max(4096);
        let start_frames = (rate as u64 * 25 / 1000).max(256);
        let stream = Stream::new(stream_id, format, cap_frames, start_frames);

        if let Err(code) = app.begin(Origin::Uac2, stream, 24, false, |_| {}) {
            log!("UAC2: cannot acquire DAC ({code})");
            locked(&app.uac2.status).failure = Some(code);
            drop(pcm);
            app.uac2.wait_change(&mut seen, Duration::from_millis(500));
            continue;
        }

        log!("UAC2: streaming {rate} Hz / 24-bit from USB host");
        {
            let mut st = locked(&app.uac2.status);
            st.state = "streaming";
            st.rate = rate;
            st.ppm = 0;
            st.failure = None;
        }

        if let Some(pid) = pitch_id {
            let _ = ctl.write_i64(pid, 1_000_000);
        }

        let frame_bytes = format.frame_bytes();
        let chunk_frames = pcm.period.clamp(64, 2048);
        let mut buf = vec![0u8; chunk_frames * frame_bytes];
        let mut offset: u64 = 0;
        let mut last_ctrl = Instant::now();
        let mut i_term: f64 = 0.0;
        let mut last_ppm: i64 = 0;

        loop {
            // Check stop conditions every iteration
            if app.uac2.leaving.load(Ordering::Acquire) || !locked(&app.settings).uac2.enabled {
                break;
            }
            if let Some(rid) = rate_id {
                let cur_rate = ctl.read_i64(rid).unwrap_or(0).max(0) as u32;
                if cur_rate != rate {
                    log!("UAC2: host rate changed ({rate} -> {cur_rate} Hz)");
                    break;
                }
            }
            match pcm.read(&mut buf) {
                Ok(0) => continue,
                Ok(n) => {
                    let frames = (n / frame_bytes) as u64;
                    if frames == 0 {
                        continue;
                    }
                    let buffered = {
                        let mut guard = locked(&app.stream);
                        let Some(a) = guard.as_mut().filter(|a| a.from == Origin::Uac2 && a.stream.id == stream_id) else {
                            break;
                        };
                        a.stream.insert(offset, &buf[..frames as usize * frame_bytes]);
                        offset = offset.saturating_add(frames);
                        a.stream.buffered()
                    };
                    // Asynchronous USB feedback PI controller locked to the USB DAC crystal
                    if last_ctrl.elapsed() >= Duration::from_millis(100) {
                        last_ctrl = Instant::now();
                        let buf_ms = buffered as f64 * 1000.0 / rate as f64;
                        let err_ms = buf_ms - TARGET_BUF_MS;
                        i_term = (i_term + err_ms * 0.08).clamp(-150.0, 150.0);
                        let ppm = (-err_ms * 6.0 - i_term).clamp(-400.0, 400.0).round() as i64;
                        if ppm != last_ppm {
                            last_ppm = ppm;
                            if let Some(pid) = pitch_id {
                                let _ = ctl.write_i64(pid, 1_000_000 + ppm);
                            }
                            locked(&app.uac2.status).ppm = ppm;
                        }
                    }
                }
                Err(e) => {
                    if e.raw_os_error() == Some(libc::EPIPE) {
                        let _ = pcm.prepare();
                        continue;
                    }
                    log!("UAC2: capture read ended ({e})");
                    break;
                }
            }
        }

        if let Some(pid) = pitch_id {
            let _ = ctl.write_i64(pid, 1_000_000);
        }
        drop(pcm);
        stop_uac2_stream(&app, stream_id);
        {
            let mut st = locked(&app.uac2.status);
            if st.state == "streaming" {
                st.state = "ready";
                st.rate = 0;
                st.ppm = 0;
            }
        }
    }
}

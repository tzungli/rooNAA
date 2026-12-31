//! HQPlayer Network Audio Adapter (NAA) receiver support.
//!
//! Signalyst's `networkaudiod` is proprietary and is never bundled in rooNAA.
//! Users either trigger a one-click download directly from Signalyst's official
//! repository on the web page, or upload the official ARM64 `.deb` manually.
//! When enabled, rooNAA releases the USB DAC cleanly and runs `networkaudiod`
//! inside an isolated tmpfs chroot with direct `/dev/snd` access.

use std::ffi::CString;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use std::{fs, io};

use serde_json::{json, Value};

use crate::{https, locked, log, system, App};

const SIGNALYST_DIR_URL: &str = "https://www.signalyst.com/bins/naa/linux/trixie/";
const MAX_DEB_BYTES: usize = 32 << 20;
const CHROOT_DIR: &str = "/run/hqp-naa";

fn is_signalyst_host(host: &str) -> bool {
    matches!(host, "www.signalyst.com" | "signalyst.com" | "www.signalyst.eu" | "signalyst.eu")
}

#[derive(Debug, Clone, Default)]
struct Status {
    /// "off" | "not_installed" | "downloading" | "starting" | "running" | "failed"
    state: &'static str,
    installed: bool,
    version: String,
    detail: String,
    progress: f32,
    downloading: bool,
}

pub struct HqpNaa {
    /// True whenever HQPlayer NAA daemon is running in background.
    active: AtomicBool,
    leaving: AtomicBool,
    bounce: AtomicBool,
    last_yield: Mutex<Option<Instant>>,
    status: Mutex<Status>,
    wake: (Mutex<u64>, Condvar),
}

impl Default for HqpNaa {
    fn default() -> Self {
        let installed = system::load_naa().is_some();
        let version = system::load_naa_version().unwrap_or_default();
        Self {
            active: AtomicBool::new(false),
            leaving: AtomicBool::new(false),
            bounce: AtomicBool::new(false),
            last_yield: Mutex::new(None),
            status: Mutex::new(Status {
                state: if installed { "off" } else { "not_installed" },
                installed,
                version,
                detail: String::new(),
                progress: 0.0,
                downloading: false,
            }),
            wake: (Mutex::new(0), Condvar::new()),
        }
    }
}

impl HqpNaa {
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    pub fn notify(&self) {
        let mut g = locked(&self.wake.0);
        *g = g.wrapping_add(1);
        self.wake.1.notify_all();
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
    pub fn naa_active(&self) -> bool {
        self.naa.is_active()
    }

    pub fn naa_status(&self) -> Value {
        let s = locked(&self.naa.status).clone();
        json!({
            "state": s.state,
            "installed": s.installed,
            "running": s.state == "running",
            "active": self.naa.is_active(),
            "version": s.version,
            "detail": s.detail,
            "progress": s.progress,
            "downloading": s.downloading,
        })
    }

    pub fn naa_changed(&self) {
        self.naa.notify();
    }

    /// Briefly restarts `networkaudiod` so it immediately releases ALSA and returns to idle.
    pub fn naa_bounce(&self) {
        self.naa.bounce.store(true, Ordering::SeqCst);
        self.naa.notify();
    }

    /// Called when HQPlayer connects/starts playing: release rooNAA or Roon Bridge from the DAC (last-in wins).
    fn yield_others_for_naa(self: &Arc<Self>) {
        {
            let mut last = locked(&self.naa.last_yield);
            if last.is_some_and(|t| t.elapsed() < Duration::from_millis(1500)) {
                return;
            }
            *last = Some(Instant::now());
        }
        if locked(&self.stream).is_some() || locked(&self.playing).is_some() {
            log!("last-in wins: HQPlayer NAA taking over DAC from rooNAA");
            self.yield_dac_now();
        }
        if let Some(card) = crate::audio::active_card(self) {
            if let Some((pid, comm)) = crate::audio::dac_owner_pid(card) {
                let lower = comm.to_ascii_lowercase();
                if lower.contains("raat") || lower.contains("roon") {
                    log!("last-in wins: HQPlayer NAA taking over DAC from Roon Bridge ({comm} pid {pid})");
                    unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
                }
            }
        }
    }

    pub fn naa_leave(&self) {
        self.naa.leaving.store(true, Ordering::SeqCst);
        self.naa.notify();
        let start = Instant::now();
        while self.naa.is_active() && start.elapsed() < Duration::from_secs(4) {
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Manually upload an official Signalyst `networkaudiod_*_arm64.deb`.
    pub fn naa_install(&self, deb: &[u8]) -> Result<Value, String> {
        if deb.len() > MAX_DEB_BYTES {
            return Err("too_large".into());
        }
        let (bin, _xml, ver) = extract_from_deb(deb).map_err(String::from)?;
        drop(bin);
        let ver = ver.unwrap_or_else(|| "manual".into());
        system::save_naa(Some(deb), Some(&ver)).map_err(|e| format!("card: {e}"))?;
        {
            let mut st = locked(&self.naa.status);
            st.installed = true;
            st.version = ver.clone();
            st.detail.clear();
            if st.state == "not_installed" || st.state == "failed" {
                st.state = "off";
            }
        }
        log!("HQPlayer NAA installed ({ver})");
        self.naa.notify();
        Ok(json!({ "ok": true, "version": ver }))
    }

    /// Remove the installed `networkaudiod` package and disable HQPlayer NAA mode.
    pub fn naa_remove(&self) -> Result<Value, String> {
        {
            let mut s = locked(&self.settings);
            if s.hqp_naa.enabled {
                s.hqp_naa.enabled = false;
                let _ = system::save_settings(&s);
            }
        }
        self.naa.notify();
        let start = Instant::now();
        while self.naa.is_active() && start.elapsed() < Duration::from_secs(4) {
            std::thread::sleep(Duration::from_millis(25));
        }
        system::save_naa(None, None).map_err(|e| format!("card: {e}"))?;
        {
            let mut st = locked(&self.naa.status);
            st.installed = false;
            st.version.clear();
            st.detail.clear();
            st.state = "not_installed";
        }
        log!("HQPlayer NAA removed");
        Ok(json!({ "ok": true }))
    }

    /// Starts a background download of the latest official Signalyst ARM64 `.deb`.
    pub fn naa_download(self: &Arc<Self>) -> Result<Value, String> {
        {
            let mut st = locked(&self.naa.status);
            if st.downloading {
                return Err("busy".into());
            }
            st.downloading = true;
            st.state = "downloading";
            st.progress = 0.0;
            st.detail.clear();
        }
        let app = self.clone();
        std::thread::Builder::new()
            .name("naa-download".into())
            .spawn(move || {
                let res = download_latest(&app);
                let mut st = locked(&app.naa.status);
                st.downloading = false;
                match res {
                    Ok(ver) => {
                        st.installed = true;
                        st.version = ver.clone();
                        st.progress = 1.0;
                        st.detail.clear();
                        st.state = if locked(&app.settings).hqp_naa.enabled { "starting" } else { "off" };
                        drop(st);
                        log!("HQPlayer NAA downloaded from Signalyst ({ver})");
                        app.naa.notify();
                    }
                    Err(e) => {
                        log!("HQPlayer NAA download failed: {e}");
                        st.detail = e;
                        st.progress = 0.0;
                        st.state = if st.installed { "off" } else { "failed" };
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(json!({ "ok": true }))
    }
}

fn download_latest(app: &App) -> Result<String, String> {
    let _ = system::set_clock();
    let listing = https::get(SIGNALYST_DIR_URL, 512 * 1024).map_err(|e| format!("network: {e}"))?;
    let html = String::from_utf8_lossy(&listing);
    let (filename, ver) = pick_latest_deb(&html).ok_or_else(|| "no_package_found".to_string())?;
    let url = format!("{SIGNALYST_DIR_URL}{filename}");
    log!("HQPlayer NAA: downloading {url}");
    let (len, mut stream) = https::open(&url, is_signalyst_host).map_err(|e| format!("network: {e}"))?;
    if len as usize > MAX_DEB_BYTES {
        return Err("too_large".into());
    }
    let mut data = Vec::with_capacity(len as usize);
    let mut buf = [0u8; 32 * 1024];
    loop {
        let n = stream.read(&mut buf).map_err(|e| format!("network: {e}"))?;
        if n == 0 {
            break;
        }
        data.extend_from_slice(&buf[..n]);
        if data.len() > MAX_DEB_BYTES {
            return Err("too_large".into());
        }
        if len > 0 {
            locked(&app.naa.status).progress = (data.len() as f32 / len as f32).min(0.99);
        }
    }
    let (bin, _xml, parsed_ver) = extract_from_deb(&data).map_err(String::from)?;
    drop(bin);
    let final_ver = parsed_ver.unwrap_or(ver);
    system::save_naa(Some(&data), Some(&final_ver)).map_err(|e| format!("card: {e}"))?;
    Ok(final_ver)
}

/// Finds the newest `networkaudiod_<ver>_arm64.deb` link in Signalyst's directory listing.
fn pick_latest_deb(html: &str) -> Option<(String, String)> {
    let mut best: Option<(Vec<u32>, String, String)> = None;
    let mut rest = html;
    while let Some(i) = rest.find("networkaudiod_") {
        rest = &rest[i..];
        let end = rest.find(|c: char| matches!(c, '"' | '\'' | '<' | '>' | ' ' | '\n' | '\r')).unwrap_or(rest.len());
        let name = &rest[..end];
        rest = &rest[end..];
        if let Some(ver) = name.strip_prefix("networkaudiod_").and_then(|s| s.strip_suffix("_arm64.deb")) {
            let key: Vec<u32> = ver.split(|c: char| !c.is_ascii_digit()).filter(|s| !s.is_empty()).filter_map(|s| s.parse().ok()).collect();
            if best.as_ref().is_none_or(|b| key > b.0) {
                best = Some((key, name.to_string(), ver.to_string()));
            }
        }
    }
    best.map(|(_, name, ver)| (name, ver))
}

/// Parses a Debian `.deb` (`ar` archive) and returns `(networkaudiod_elf, optional_xml, optional_version)`.
fn extract_from_deb(deb: &[u8]) -> Result<(Vec<u8>, Option<Vec<u8>>, Option<String>), &'static str> {
    if !deb.starts_with(b"!<arch>\n") {
        return Err("archive");
    }
    let mut pos = 8usize;
    let mut data_tar: Option<(&str, &[u8])> = None;
    let mut control_tar: Option<(&str, &[u8])> = None;
    while pos + 60 <= deb.len() {
        let hdr = &deb[pos..pos + 60];
        if &hdr[58..60] != b"`\n" {
            return Err("archive");
        }
        let name = std::str::from_utf8(&hdr[..16]).map_err(|_| "archive")?.trim().trim_end_matches('/');
        let size: usize = std::str::from_utf8(&hdr[48..58]).map_err(|_| "archive")?.trim().parse().map_err(|_| "archive")?;
        pos += 60;
        let end = pos.checked_add(size).filter(|e| *e <= deb.len()).ok_or("archive")?;
        let payload = &deb[pos..end];
        if name.starts_with("data.tar.") {
            data_tar = Some((name, payload));
        } else if name.starts_with("control.tar.") {
            control_tar = Some((name, payload));
        }
        pos = end + (size & 1);
    }
    let (data_name, data_bytes) = data_tar.ok_or("archive")?;
    let bin = extract_tar_member(data_name, data_bytes, "usr/sbin/networkaudiod")?.ok_or("no_networkaudiod")?;
    let machine: u8 = if cfg!(target_arch = "aarch64") { 0xB7 } else { 62 };
    if bin.len() < 64 || &bin[..5] != b"\x7fELF\x02" || bin[18] != machine {
        return Err("wrong_system");
    }
    let xml = extract_tar_member(data_name, data_bytes, "etc/networkaudiod/networkaudiod.xml").ok().flatten();
    let version = control_tar
        .and_then(|(n, b)| extract_tar_member(n, b, "control").ok().flatten())
        .and_then(|ctrl| {
            String::from_utf8_lossy(&ctrl)
                .lines()
                .find_map(|l| l.strip_prefix("Version:").map(|v| v.trim().to_string()))
        });
    Ok((bin, xml, version))
}

fn decompress_tar(name: &str, bytes: &[u8]) -> Result<Vec<u8>, &'static str> {
    if name.ends_with(".zst") {
        let dec = ruzstd::StreamingDecoder::new(bytes).map_err(|_| "archive")?;
        let mut out = Vec::new();
        dec.take(64 << 20).read_to_end(&mut out).map_err(|_| "archive")?;
        return Ok(out);
    }
    if name.ends_with(".gz") {
        let dec = flate2::read::GzDecoder::new(bytes);
        let mut out = Vec::new();
        dec.take(64 << 20).read_to_end(&mut out).map_err(|_| "archive")?;
        return Ok(out);
    }
    if !name.ends_with(".xz") {
        return Ok(bytes.to_vec());
    }
    let mut child = Command::new("xz")
        .arg("-dc")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "archive")?;
    let mut stdin = child.stdin.take().ok_or("archive")?;
    let owned = bytes.to_vec();
    let feed = std::thread::spawn(move || {
        let _ = stdin.write_all(&owned);
    });
    let mut out = Vec::new();
    let _ = child.stdout.take().ok_or("archive")?.take(64 << 20).read_to_end(&mut out);
    let _ = feed.join();
    if !child.wait().map_err(|_| "archive")?.success() {
        return Err("archive");
    }
    Ok(out)
}

fn octal(field: &[u8]) -> Option<usize> {
    let text = std::str::from_utf8(field).ok()?.trim_matches(['\0', ' ']);
    if text.is_empty() { Some(0) } else { usize::from_str_radix(text, 8).ok() }
}

fn extract_tar_member(tar_name: &str, compressed: &[u8], target: &str) -> Result<Option<Vec<u8>>, &'static str> {
    let tar = decompress_tar(tar_name, compressed)?;
    let mut pos = 0usize;
    while pos + 512 <= tar.len() {
        let h = &tar[pos..pos + 512];
        pos += 512;
        if h.iter().all(|b| *b == 0) {
            break;
        }
        let size = octal(&h[124..136]).ok_or("archive")?;
        let name = std::str::from_utf8(h[..100].split(|b| *b == 0).next().unwrap_or_default()).unwrap_or("");
        let norm = name.trim_start_matches("./").trim_start_matches('/');
        let is_file = matches!(h[156], b'0' | 0);
        let end = pos.checked_add(size).filter(|e| *e <= tar.len()).ok_or("archive")?;
        if is_file && norm == target {
            return Ok(Some(tar[pos..end].to_vec()));
        }
        pos = pos.checked_add(size.div_ceil(512) * 512).ok_or("archive")?;
    }
    Ok(None)
}

struct NaaPlace {
    root: PathBuf,
    closed_off: bool,
}

fn mount(from: &str, to: &Path, kind: &str, flags: libc::c_ulong, options: &str) -> io::Result<()> {
    fs::create_dir_all(to)?;
    let c = |s: &str| CString::new(s).map_err(io::Error::other);
    let (from, to, kind, options) = (c(from)?, c(&to.to_string_lossy())?, c(kind)?, c(options)?);
    if unsafe { libc::mount(from.as_ptr(), to.as_ptr(), kind.as_ptr(), flags, options.as_ptr().cast()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

impl NaaPlace {
    fn prepare(bin: &[u8], xml: Option<&[u8]>, hostname: &str) -> io::Result<Self> {
        let place = Self { root: PathBuf::from(CHROOT_DIR), closed_off: system::on_device() };
        let r = &place.root;
        if place.closed_off {
            place.remove();
            mount("tmpfs", r, "tmpfs", libc::MS_NODEV | libc::MS_NOSUID, "size=128m,mode=755")?;
            let mut tar = Command::new("tar")
                .args(["-xJ", "-f", "-", "-C"])
                .arg(r)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?;
            tar.stdin.take().expect("piped").write_all(crate::spotify::program::RUNTIME)?;
            if !tar.wait()?.success() {
                return Err(io::Error::other("runtime unpack failed"));
            }
            // Bind-mount host /dev (devtmpfs) so USB DACs hot-plugged or powered on later appear in /dev/snd
            mount("/dev", &r.join("dev"), "", libc::MS_BIND | libc::MS_REC, "")?;
            mount("proc", &r.join("proc"), "proc", libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC, "")?;
            mount("sys", &r.join("sys"), "sysfs", libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC, "")?;
            system::use_router_for_names();
            let _ = fs::copy("/etc/resolv.conf", r.join("etc/resolv.conf"));
            let safe_host: String = hostname.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
            let hosts = if safe_host.is_empty() {
                "127.0.0.1 localhost\n".to_string()
            } else {
                format!("127.0.0.1 localhost {safe_host}\n")
            };
            let _ = fs::write(r.join("etc/hosts"), hosts);
        } else {
            fs::create_dir_all(r)?;
        }
        fs::create_dir_all(r.join("usr/sbin"))?;
        fs::create_dir_all(r.join("etc/networkaudiod"))?;
        fs::create_dir_all(r.join("tmp"))?;
        let _ = fs::set_permissions(r.join("tmp"), fs::Permissions::from_mode(0o1777));
        let prog = r.join("usr/sbin/networkaudiod");
        fs::write(&prog, bin)?;
        fs::set_permissions(&prog, fs::Permissions::from_mode(0o755))?;
        if let Some(x) = xml {
            let _ = fs::write(r.join("etc/networkaudiod/networkaudiod.xml"), x);
        }
        Ok(place)
    }

    fn spawn(&self, name: &str) -> io::Result<Child> {
        let mut c = Command::new("/usr/sbin/networkaudiod");
        c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        c.env_clear()
            .env("HOME", "/tmp")
            .env("TMPDIR", "/tmp")
            .env("LANG", "C.UTF-8")
            .env("LD_LIBRARY_PATH", "/usr/lib/aarch64-linux-gnu")
            .env("ALSA_CONFIG_PATH", "/usr/share/alsa/alsa.conf")
            .env("NETWORKAUDIOD_NAME", name);
        if self.closed_off {
            let root = CString::new(self.root.to_string_lossy().as_bytes()).expect("no zero byte");
            // SAFETY: only async-signal-safe syscalls between fork and exec
            unsafe {
                c.pre_exec(move || {
                    let ok = |r: libc::c_int| if r < 0 { Err(io::Error::last_os_error()) } else { Ok(()) };
                    ok(libc::chroot(root.as_ptr()))?;
                    ok(libc::chdir(c"/".as_ptr()))?;
                    ok(libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL))
                });
            }
        }
        c.spawn()
    }

    fn remove(&self) {
        if !self.closed_off {
            let _ = fs::remove_dir_all(&self.root);
            return;
        }
        for part in ["sys", "proc", "dev", ""] {
            if let Ok(p) = CString::new(self.root.join(part).to_string_lossy().trim_end_matches('/')) {
                unsafe { libc::umount2(p.as_ptr(), libc::MNT_DETACH) };
            }
        }
    }
}

impl Drop for NaaPlace {
    fn drop(&mut self) {
        self.remove();
    }
}

fn stop_child(child: &mut Child) {
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    let began = Instant::now();
    while began.elapsed() < Duration::from_secs(3) {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Supervises the HQPlayer NAA daemon and manages clean DAC handoff with rooNAA.
pub fn supervise(app: Arc<App>) {
    let mut seen = 0u64;
    let mut running: Option<(NaaPlace, Child, String)> = None;
    loop {
        let leaving = app.naa.leaving.load(Ordering::Acquire);
        let (enabled, name) = {
            let s = locked(&app.settings);
            (s.hqp_naa.enabled && !leaving, s.name.clone())
        };

        // Stop if disabled, leaving, bounced for takeover, or device name changed
        let bounced = app.naa.bounce.swap(false, Ordering::SeqCst);
        let should_stop = !enabled || bounced || running.as_ref().is_some_and(|(_, _, n)| *n != name);
        if should_stop {
            if let Some((place, mut child, _)) = running.take() {
                log!("HQPlayer NAA: {} networkaudiod", if bounced { "bouncing" } else { "stopping" });
                stop_child(&mut child);
                drop(place);
            }
            if !enabled {
                let was_active = app.naa.active.swap(false, Ordering::SeqCst);
                if was_active {
                    log!("HQPlayer NAA: released DAC back to rooNAA");
                    app.rescan.store(true, Ordering::SeqCst);
                }
                let mut st = locked(&app.naa.status);
                if !st.downloading {
                    st.state = if st.installed { "off" } else { "not_installed" };
                    st.detail.clear();
                }
                drop(st);
                if leaving {
                    return;
                }
                app.naa.wait_change(&mut seen, Duration::from_secs(2));
                continue;
            }
        }

        // Monitor already-running daemon
        if let Some((place, mut child, run_name)) = running.take() {
            match child.try_wait() {
                Ok(None) => {
                    running = Some((place, child, run_name));
                    app.naa.wait_change(&mut seen, Duration::from_millis(500));
                    continue;
                }
                Ok(Some(code)) => {
                    log!("HQPlayer NAA: networkaudiod exited ({code})");
                    drop(place);
                    let mut st = locked(&app.naa.status);
                    st.state = "failed";
                    st.detail = format!("exited ({code})");
                    drop(st);
                    app.naa.wait_change(&mut seen, Duration::from_secs(5));
                    continue;
                }
                Err(e) => {
                    log!("HQPlayer NAA: wait error: {e}");
                    drop(place);
                    app.naa.wait_change(&mut seen, Duration::from_secs(3));
                    continue;
                }
            }
        }

        // Enabled and not yet running: check installed package
        let Some(deb) = system::load_naa() else {
            let mut st = locked(&app.naa.status);
            if !st.downloading {
                st.installed = false;
                st.state = "not_installed";
            }
            drop(st);
            app.naa.wait_change(&mut seen, Duration::from_secs(2));
            continue;
        };

        // Coexist alongside rooNAA & Roon Bridge: do not force-stop rooNAA streams;
        // both release the USB DAC when idle so whichever source plays takes it cleanly.
        {
            let mut st = locked(&app.naa.status);
            st.installed = true;
            if !st.downloading {
                st.state = "starting";
                st.detail.clear();
            }
        }
        app.naa.active.store(true, Ordering::SeqCst);

        match extract_from_deb(&deb) {
            Ok((bin, xml, ver)) => {
                if let Some(v) = ver {
                    locked(&app.naa.status).version = v;
                }
                match NaaPlace::prepare(&bin, xml.as_deref(), &name).and_then(|p| p.spawn(&name).map(|c| (p, c))) {
                    Ok((place, mut child)) => {
                        let wants_dac = |line: &str| {
                            let l = line.to_ascii_lowercase();
                            l.contains("connection from")
                                || l.contains("device or resource busy")
                                || l.contains("resource busy")
                                || l.contains("failed to open")
                                || l.contains("set_format")
                                || l.contains("begin")
                        };
                        if let Some(out) = child.stdout.take() {
                            let app_out = app.clone();
                            std::thread::spawn(move || {
                                for line in BufReader::new(out).lines().map_while(Result::ok) {
                                    let t = line.trim();
                                    if !t.is_empty() {
                                        log!("HQPlayer NAA: {t}");
                                        if wants_dac(t) {
                                            app_out.yield_others_for_naa();
                                        }
                                    }
                                }
                            });
                        }
                        if let Some(err) = child.stderr.take() {
                            let app_err = app.clone();
                            std::thread::spawn(move || {
                                for line in BufReader::new(err).lines().map_while(Result::ok) {
                                    let t = line.trim();
                                    if !t.is_empty() {
                                        log!("HQPlayer NAA: {t}");
                                        if wants_dac(t) {
                                            app_err.yield_others_for_naa();
                                        }
                                    }
                                }
                            });
                        }
                        log!("HQPlayer NAA: networkaudiod started as '{name}'");
                        {
                            let mut st = locked(&app.naa.status);
                            st.state = "running";
                            st.detail.clear();
                        }
                        running = Some((place, child, name));
                    }
                    Err(e) => {
                        log!("HQPlayer NAA: failed to start: {e}");
                        let mut st = locked(&app.naa.status);
                        st.state = "failed";
                        st.detail = e.to_string();
                        drop(st);
                        app.naa.wait_change(&mut seen, Duration::from_secs(5));
                    }
                }
            }
            Err(e) => {
                log!("HQPlayer NAA: invalid package ({e})");
                let mut st = locked(&app.naa.status);
                st.state = "failed";
                st.detail = e.to_string();
                drop(st);
                app.naa.wait_change(&mut seen, Duration::from_secs(5));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_newest_arm64_deb() {
        let html = r#"
            <a href="networkaudiod_5.1.8-68_arm64.deb">5.1.8</a>
            <a href="networkaudiod_6.1.4-71_arm64.deb">6.1.4</a>
            <a href="networkaudiod_6.2.0-73_arm64.deb">6.2.0</a>
            <a href="networkaudiod_6.2.0-73_amd64.deb">amd64</a>
        "#;
        assert_eq!(
            pick_latest_deb(html),
            Some(("networkaudiod_6.2.0-73_arm64.deb".into(), "6.2.0-73".into()))
        );
    }
}

//! Roon Bridge (RAAT) coexisting background receiver for rooNAA.
//!
//! Roon Bridge is proprietary to Roon Labs and is never bundled in rooNAA.
//! Users either trigger a one-click download from Roon Labs' official build server
//! on the web page, or upload `RoonBridge_linuxarmv8.tar.bz2` manually.
//! When enabled, Roon Bridge runs continuously in the background alongside rooNAA
//! and HQPlayer NAA (inside an isolated tmpfs chroot with direct `/dev/snd` access),
//! bypassing all rooNAA DSP and outputting bit-perfect PCM/DSD directly to the USB DAC.

use std::ffi::CString;
use std::io::{BufRead, BufReader, Cursor, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use std::{fs, io};

use serde_json::{json, Value};

use crate::{https, locked, log, system, App};

const ROON_DOWNLOAD_URL: &str = "https://download.roonlabs.net/builds/RoonBridge_linuxarmv8.tar.bz2";
const MAX_ARCHIVE_BYTES: usize = 128 << 20;
const CHROOT_DIR: &str = "/run/roon-bridge";

fn is_roon_host(host: &str) -> bool {
    matches!(host, "download.roonlabs.net" | "download.roonlabs.com")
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

pub struct RoonBridge {
    active: AtomicBool,
    leaving: AtomicBool,
    last_yield: Mutex<Option<Instant>>,
    status: Mutex<Status>,
    wake: (Mutex<u64>, Condvar),
}

impl Default for RoonBridge {
    fn default() -> Self {
        let installed = system::load_roon().is_some();
        let version = system::load_roon_version().unwrap_or_default();
        Self {
            active: AtomicBool::new(false),
            leaving: AtomicBool::new(false),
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

impl RoonBridge {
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
    pub fn roon_status(&self) -> Value {
        let s = locked(&self.roon.status).clone();
        json!({
            "state": s.state,
            "installed": s.installed,
            "running": s.state == "running",
            "active": self.roon.is_active(),
            "version": s.version,
            "detail": s.detail,
            "progress": s.progress,
            "downloading": s.downloading,
        })
    }

    pub fn roon_changed(&self) {
        self.roon.notify();
    }

    /// Called when Roon starts playback or hits ALSA busy: release rooNAA or HQPlayer NAA (last-in wins).
    fn yield_others_for_roon(self: &Arc<Self>) {
        {
            let mut last = locked(&self.roon.last_yield);
            if last.is_some_and(|t| t.elapsed() < Duration::from_millis(1500)) {
                return;
            }
            *last = Some(Instant::now());
        }
        if locked(&self.stream).is_some() || locked(&self.playing).is_some() {
            log!("last-in wins: Roon Bridge taking over DAC from rooNAA");
            self.yield_dac_now();
        }
        if let Some(card) = crate::audio::active_card(self) {
            if let Some((pid, comm)) = crate::audio::dac_owner_pid(card) {
                let lower = comm.to_ascii_lowercase();
                if lower.contains("networkaudiod") {
                    log!("last-in wins: Roon Bridge taking over DAC from HQPlayer NAA (pid {pid})");
                    self.naa_bounce();
                }
            }
        }
    }

    pub fn roon_leave(&self) {
        self.roon.leaving.store(true, Ordering::SeqCst);
        self.roon.notify();
        let start = Instant::now();
        while self.roon.is_active() && start.elapsed() < Duration::from_secs(4) {
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Manually upload `RoonBridge_linuxarmv8.tar.bz2`.
    pub fn roon_install(&self, archive: &[u8]) -> Result<Value, String> {
        if archive.len() > MAX_ARCHIVE_BYTES {
            return Err("too_large".into());
        }
        let ver = validate_roon_archive(archive).map_err(String::from)?;
        system::save_roon(Some(archive), Some(&ver)).map_err(|e| format!("card: {e}"))?;
        {
            let mut st = locked(&self.roon.status);
            st.installed = true;
            st.version = ver.clone();
            st.detail.clear();
            if st.state == "not_installed" || st.state == "failed" {
                st.state = "off";
            }
        }
        log!("Roon Bridge installed ({ver})");
        self.roon.notify();
        Ok(json!({ "ok": true, "version": ver }))
    }

    /// Remove the installed Roon Bridge archive and stop the daemon.
    pub fn roon_remove(&self) -> Result<Value, String> {
        {
            let mut s = locked(&self.settings);
            if s.roon_bridge.enabled {
                s.roon_bridge.enabled = false;
                let _ = system::save_settings(&s);
            }
        }
        self.roon.notify();
        let start = Instant::now();
        while self.roon.is_active() && start.elapsed() < Duration::from_secs(4) {
            std::thread::sleep(Duration::from_millis(25));
        }
        system::save_roon(None, None).map_err(|e| format!("card: {e}"))?;
        {
            let mut st = locked(&self.roon.status);
            st.installed = false;
            st.version.clear();
            st.detail.clear();
            st.state = "not_installed";
        }
        log!("Roon Bridge removed");
        Ok(json!({ "ok": true }))
    }

    /// Starts a background download of `RoonBridge_linuxarmv8.tar.bz2` from Roon Labs.
    pub fn roon_download(self: &Arc<Self>) -> Result<Value, String> {
        {
            let mut st = locked(&self.roon.status);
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
            .name("roon-download".into())
            .spawn(move || {
                let res = download_latest(&app);
                let mut st = locked(&app.roon.status);
                st.downloading = false;
                match res {
                    Ok(ver) => {
                        st.installed = true;
                        st.version = ver.clone();
                        st.progress = 1.0;
                        st.detail.clear();
                        st.state = if locked(&app.settings).roon_bridge.enabled { "starting" } else { "off" };
                        drop(st);
                        log!("Roon Bridge downloaded from Roon Labs ({ver})");
                        app.roon.notify();
                    }
                    Err(e) => {
                        log!("Roon Bridge download failed: {e}");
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
    log!("Roon Bridge: downloading {ROON_DOWNLOAD_URL}");
    let (len, mut stream) = https::open(ROON_DOWNLOAD_URL, is_roon_host).map_err(|e| format!("network: {e}"))?;
    if len as usize > MAX_ARCHIVE_BYTES {
        return Err("too_large".into());
    }
    let mut data = Vec::with_capacity((len as usize).min(64 << 20));
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = stream.read(&mut buf).map_err(|e| format!("network: {e}"))?;
        if n == 0 {
            break;
        }
        data.extend_from_slice(&buf[..n]);
        if data.len() > MAX_ARCHIVE_BYTES {
            return Err("too_large".into());
        }
        if len > 0 {
            locked(&app.roon.status).progress = (data.len() as f32 / len as f32).min(0.99);
        }
    }
    let ver = validate_roon_archive(&data).map_err(String::from)?;
    system::save_roon(Some(&data), Some(&ver)).map_err(|e| format!("card: {e}"))?;
    Ok(ver)
}

fn parse_octal(field: &[u8]) -> usize {
    let s = std::str::from_utf8(field).unwrap_or("").trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    usize::from_str_radix(s, 8).unwrap_or(0)
}

fn sanitize_rel_path(raw: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for c in Path::new(raw.trim_start_matches("./")).components() {
        match c {
            Component::Normal(p) => out.push(p),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if out.as_os_str().is_empty() { None } else { Some(out) }
}

/// Walks a `.tar.bz2` archive using pure-Rust `bzip2_rs` and passes each entry to `visit`.
fn walk_tar_bz2<F>(archive: &[u8], mut visit: F) -> Result<(), &'static str>
where
    F: FnMut(&str, u8, u32, &str, &[u8]) -> Result<(), &'static str>,
{
    if archive.len() < 4 || &archive[..2] != b"BZ" {
        return Err("not_bz2");
    }
    let mut dec = bzip2_rs::DecoderReader::new(Cursor::new(archive));
    let mut hdr = [0u8; 512];
    let mut long_name: Option<String> = None;
    let mut long_link: Option<String> = None;

    loop {
        let mut got = 0usize;
        while got < 512 {
            match dec.read(&mut hdr[got..]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(_) => return Err("archive"),
            }
        }
        if got == 0 || hdr.iter().all(|&b| b == 0) {
            break;
        }
        if got < 512 {
            return Err("archive");
        }
        let name_end = hdr[..100].iter().position(|&b| b == 0).unwrap_or(100);
        let base_name = String::from_utf8_lossy(&hdr[..name_end]).into_owned();
        let prefix_end = hdr[345..500].iter().position(|&b| b == 0).unwrap_or(155);
        let prefix = String::from_utf8_lossy(&hdr[345..345 + prefix_end]);
        let name = long_name.take().unwrap_or_else(|| {
            if prefix.is_empty() { base_name } else { format!("{prefix}/{base_name}") }
        });
        let mode = parse_octal(&hdr[100..108]) as u32;
        let size = parse_octal(&hdr[124..136]);
        let kind = hdr[156];
        let link_end = hdr[157..257].iter().position(|&b| b == 0).unwrap_or(100);
        let link = long_link.take().unwrap_or_else(|| {
            String::from_utf8_lossy(&hdr[157..157 + link_end]).into_owned()
        });

        let mut data = vec![0u8; size];
        if size > 0 {
            dec.read_exact(&mut data).map_err(|_| "archive")?;
        }
        let pad = (512 - (size % 512)) % 512;
        if pad > 0 {
            let mut skip = [0u8; 512];
            dec.read_exact(&mut skip[..pad]).map_err(|_| "archive")?;
        }

        match kind {
            b'L' => {
                long_name = Some(String::from_utf8_lossy(&data).trim_end_matches('\0').to_string());
            }
            b'K' => {
                long_link = Some(String::from_utf8_lossy(&data).trim_end_matches('\0').to_string());
            }
            b'x' | b'g' => {}
            _ => visit(&name, kind, mode, &link, &data)?,
        }
    }
    Ok(())
}

/// Validates that `archive` is an official ARM64 `RoonBridge_linuxarmv8.tar.bz2` and returns its version.
fn validate_roon_archive(archive: &[u8]) -> Result<String, &'static str> {
    let mut found_bridge = false;
    let mut wrong_arch = false;
    let mut version = String::new();
    let expected_machine: u8 = if cfg!(target_arch = "aarch64") { 0xB7 } else { 62 };

    walk_tar_bz2(archive, |name, kind, _mode, _link, data| {
        let clean = name.trim_start_matches("./");
        if (kind == 0 || kind == b'0')
            && (clean == "RoonBridge/Bridge/RoonBridge" || clean == "RoonBridge/Bridge/RoonBridgeHelper")
        {
            if data.len() > 20 && &data[..4] == b"\x7fELF" && data[18] != expected_machine {
                wrong_arch = true;
            }
            found_bridge = true;
        } else if (kind == 0 || kind == b'0') && clean == "RoonBridge/VERSION" {
            let lines: Vec<&str> = std::str::from_utf8(data).unwrap_or("").lines().collect();
            if let Some(v) = lines.get(1).or_else(|| lines.first()) {
                version = v.trim().to_string();
            }
        }
        Ok(())
    })?;

    if wrong_arch {
        return Err("wrong_arch");
    }
    if !found_bridge {
        return Err("no_roonbridge");
    }
    if version.is_empty() {
        version = "installed".into();
    }
    Ok(version)
}

fn mount(source: &str, target: &Path, fstype: &str, flags: libc::c_ulong, data: &str) -> io::Result<()> {
    let src = CString::new(source).map_err(io::Error::other)?;
    let dst = CString::new(target.to_string_lossy().as_bytes()).map_err(io::Error::other)?;
    let fs = CString::new(fstype).map_err(io::Error::other)?;
    let opt = CString::new(data).map_err(io::Error::other)?;
    let rc = unsafe { libc::mount(src.as_ptr(), dst.as_ptr(), fs.as_ptr(), flags, opt.as_ptr().cast()) };
    if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

struct RoonPlace {
    root: PathBuf,
    closed_off: bool,
}

impl RoonPlace {
    fn prepare(archive: &[u8], hostname: &str) -> io::Result<Self> {
        let r = PathBuf::from(CHROOT_DIR);
        let closed_off = system::on_device();
        let place = Self { root: r.clone(), closed_off };
        if closed_off {
            place.remove();
            fs::create_dir_all(&r)?;
            mount("tmpfs", &r, "tmpfs", libc::MS_NOSUID, "size=256M")?;
            let mut tar = Command::new("tar")
                .args(["-xJ", "-f", "-", "-C"])
                .arg(&r)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?;
            tar.stdin.take().expect("piped").write_all(crate::spotify::program::RUNTIME)?;
            if !tar.wait()?.success() {
                return Err(io::Error::other("runtime unpack failed"));
            }
            for dir in ["dev", "proc", "sys", "data/roon", "bin", "usr/bin"] {
                fs::create_dir_all(r.join(dir))?;
            }
            if Path::new("/bin/busybox").exists() {
                let bb = r.join("bin/busybox");
                fs::copy("/bin/busybox", &bb)?;
                let _ = fs::set_permissions(&bb, fs::Permissions::from_mode(0o755));
                for cmd in [
                    "sh", "basename", "grep", "rm", "mv", "mkdir", "ps", "awk", "kill", "tar",
                    "sleep", "env", "uname", "cat", "ls", "chmod", "chown", "id", "hostname",
                    "echo", "test", "[", "true", "false", "dirname", "readlink", "find", "tr",
                    "sed", "cut", "head", "tail", "which",
                ] {
                    let link_path = r.join("bin").join(cmd);
                    let _ = fs::remove_file(&link_path);
                    let _ = symlink("busybox", &link_path);
                }
            }
            mount("/dev", &r.join("dev"), "", libc::MS_BIND | libc::MS_REC, "")?;
            mount("proc", &r.join("proc"), "proc", libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC, "")?;
            mount("sys", &r.join("sys"), "sysfs", libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC, "")?;
            if let Some(id) = system::load_roon_id() {
                let _ = fs::write(r.join("data/roon/.rmembid"), id);
            }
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
            fs::create_dir_all(&r)?;
        }
        fs::create_dir_all(r.join("opt"))?;
        fs::create_dir_all(r.join("tmp"))?;
        let _ = fs::set_permissions(r.join("tmp"), fs::Permissions::from_mode(0o1777));

        let opt_dir = r.join("opt");
        walk_tar_bz2(archive, |name, kind, mode, link, data| {
            let Some(rel) = sanitize_rel_path(name) else {
                return Ok(());
            };
            let dst = opt_dir.join(rel);
            match kind {
                b'5' => {
                    let _ = fs::create_dir_all(&dst);
                }
                b'2' => {
                    if let Some(p) = dst.parent() {
                        let _ = fs::create_dir_all(p);
                    }
                    let _ = fs::remove_file(&dst);
                    let _ = symlink(link, &dst);
                }
                0 | b'0' => {
                    if let Some(p) = dst.parent() {
                        let _ = fs::create_dir_all(p);
                    }
                    fs::write(&dst, data).map_err(|_| "write")?;
                    let perm = if mode != 0 { mode & 0o777 } else { 0o755 };
                    let _ = fs::set_permissions(&dst, fs::Permissions::from_mode(perm));
                }
                _ => {}
            }
            Ok(())
        })
        .map_err(|e| io::Error::other(e))?;

        Ok(place)
    }

    fn spawn(&self) -> io::Result<Child> {
        let mut c = Command::new("/opt/RoonBridge/Bridge/RoonBridge");
        c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        c.env_clear()
            .env("PATH", "/bin:/usr/bin")
            .env("HOME", "/data/roon")
            .env("TMPDIR", "/tmp")
            .env("LANG", "C.UTF-8")
            .env("ROON_DATAROOT", "/data/roon")
            .env("ROON_ID_DIR", "/data/roon")
            .env("DOTNET_SYSTEM_GLOBALIZATION_INVARIANT", "1")
            .env("ALSA_CONFIG_PATH", "/usr/share/alsa/alsa.conf")
            .env("LD_LIBRARY_PATH", "/usr/lib/aarch64-linux-gnu:/opt/RoonBridge/Bridge:/opt/RoonBridge/RoonMono/lib");
        if self.closed_off {
            let root = CString::new(self.root.to_string_lossy().as_bytes()).expect("no zero byte");
            // SAFETY: only async-signal-safe syscalls between fork and exec
            unsafe {
                c.pre_exec(move || {
                    let ok = |r: libc::c_int| if r < 0 { Err(io::Error::last_os_error()) } else { Ok(()) };
                    ok(libc::chroot(root.as_ptr()))?;
                    ok(libc::chdir(c"/opt/RoonBridge".as_ptr()))?;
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
        let _ = fs::remove_dir(&self.root);
    }
}

impl Drop for RoonPlace {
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

fn line_wants_dac(line: &str) -> bool {
    let l = line.to_ascii_lowercase();
    l.contains("\"request\":\"setup\"")
        || l.contains("starting playback")
        || l.contains("device or resource busy")
        || l.contains("ebusy")
        || (l.contains("alsa") && l.contains("busy"))
}

/// Tails `RAATServer_log.txt` while Roon Bridge runs so Roon playback immediately preempts rooNAA / NAA,
/// and persists `.rmembid` once generated so Roon Core recognizes this device across reboots.
fn watch_raat_log(app: Arc<App>, stop: Arc<AtomicBool>) {
    let data_dir = PathBuf::from(CHROOT_DIR).join("data/roon");
    let log_path = data_dir.join("RAATServer/Logs/RAATServer_log.txt");
    let id_path = data_dir.join(".rmembid");
    let mut saved_id = system::load_roon_id();
    let mut pos: u64 = fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);
    let mut buf = Vec::new();
    let mut ticks: u32 = 0;
    while !stop.load(Ordering::Acquire) {
        if let Ok(meta) = fs::metadata(&log_path) {
            let len = meta.len();
            if len < pos {
                // Log rotated
                pos = 0;
            }
            if len > pos {
                if let Ok(mut f) = fs::File::open(&log_path) {
                    if f.seek(SeekFrom::Start(pos)).is_ok() {
                        buf.clear();
                        let to_read = (len - pos).min(64 * 1024) as usize;
                        buf.resize(to_read, 0);
                        if let Ok(n) = f.read(&mut buf) {
                            pos += n as u64;
                            let text = String::from_utf8_lossy(&buf[..n]);
                            if text.lines().any(line_wants_dac) {
                                app.yield_others_for_roon();
                            }
                        }
                    }
                }
            }
        }
        ticks = ticks.wrapping_add(1);
        if ticks % 40 == 0 {
            if let Ok(cur_id) = fs::read(&id_path) {
                if !cur_id.is_empty() && saved_id.as_deref() != Some(cur_id.as_slice()) {
                    if system::save_roon_id(Some(&cur_id)).is_ok() {
                        saved_id = Some(cur_id);
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Supervises Roon Bridge as a coexisting background daemon alongside rooNAA & HQPlayer NAA.
pub fn supervise(app: Arc<App>) {
    let mut seen = 0u64;
    let mut running: Option<(RoonPlace, Child, String, Arc<AtomicBool>)> = None;
    loop {
        let leaving = app.roon.leaving.load(Ordering::Acquire);
        let (enabled, name) = {
            let s = locked(&app.settings);
            (s.roon_bridge.enabled && !leaving, s.name.clone())
        };

        let should_stop = !enabled || running.as_ref().is_some_and(|(_, _, n, _)| *n != name);
        if should_stop {
            if let Some((place, mut child, _, log_stop)) = running.take() {
                log!("Roon Bridge: stopping");
                log_stop.store(true, Ordering::SeqCst);
                stop_child(&mut child);
                drop(place);
            }
            if !enabled {
                app.roon.active.store(false, Ordering::SeqCst);
                let mut st = locked(&app.roon.status);
                if !st.downloading {
                    st.state = if st.installed { "off" } else { "not_installed" };
                    st.detail.clear();
                }
                drop(st);
                if leaving {
                    return;
                }
                app.roon.wait_change(&mut seen, Duration::from_secs(2));
                continue;
            }
        }

        if let Some((place, mut child, run_name, log_stop)) = running.take() {
            match child.try_wait() {
                Ok(None) => {
                    running = Some((place, child, run_name, log_stop));
                    app.roon.wait_change(&mut seen, Duration::from_millis(500));
                    continue;
                }
                Ok(Some(code)) => {
                    log!("Roon Bridge: exited ({code})");
                    log_stop.store(true, Ordering::SeqCst);
                    drop(place);
                    app.roon.active.store(false, Ordering::SeqCst);
                    let mut st = locked(&app.roon.status);
                    st.state = "failed";
                    st.detail = format!("exited ({code})");
                    drop(st);
                    app.roon.wait_change(&mut seen, Duration::from_secs(5));
                    continue;
                }
                Err(e) => {
                    log!("Roon Bridge: wait error: {e}");
                    log_stop.store(true, Ordering::SeqCst);
                    drop(place);
                    app.roon.active.store(false, Ordering::SeqCst);
                    app.roon.wait_change(&mut seen, Duration::from_secs(3));
                    continue;
                }
            }
        }

        let Some(archive) = system::load_roon() else {
            let mut st = locked(&app.roon.status);
            if !st.downloading {
                st.installed = false;
                st.state = "not_installed";
            }
            drop(st);
            app.roon.wait_change(&mut seen, Duration::from_secs(2));
            continue;
        };

        {
            let mut st = locked(&app.roon.status);
            st.installed = true;
            if !st.downloading {
                st.state = "starting";
                st.detail.clear();
            }
        }

        match RoonPlace::prepare(&archive, &name).and_then(|p| p.spawn().map(|c| (p, c))) {
            Ok((place, mut child)) => {
                if let Some(out) = child.stdout.take() {
                    let app_out = app.clone();
                    std::thread::spawn(move || {
                        for line in BufReader::new(out).lines().map_while(Result::ok) {
                            let t = line.trim();
                            if !t.is_empty() {
                                log!("Roon Bridge: {t}");
                                if line_wants_dac(t) {
                                    app_out.yield_others_for_roon();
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
                                log!("Roon Bridge: {t}");
                                if line_wants_dac(t) {
                                    app_err.yield_others_for_roon();
                                }
                            }
                        }
                    });
                }
                let log_stop = Arc::new(AtomicBool::new(false));
                {
                    let app_log = app.clone();
                    let stop_log = log_stop.clone();
                    std::thread::spawn(move || watch_raat_log(app_log, stop_log));
                }
                app.roon.active.store(true, Ordering::SeqCst);
                log!("Roon Bridge: started (coexisting with rooNAA)");
                {
                    let mut st = locked(&app.roon.status);
                    st.state = "running";
                    st.detail.clear();
                }
                running = Some((place, child, name, log_stop));
            }
            Err(e) => {
                log!("Roon Bridge: failed to start: {e}");
                app.roon.active.store(false, Ordering::SeqCst);
                let mut st = locked(&app.roon.status);
                st.state = "failed";
                st.detail = e.to_string();
                drop(st);
                app.roon.wait_change(&mut seen, Duration::from_secs(5));
            }
        }
    }
}

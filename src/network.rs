//! Network drivers that are only loaded when they are switched on: large packets on the wired
//! connection of the Raspberry Pi 4, and Wi-Fi. While both are off, nothing of this file runs.
//!
//! The wired connection always goes first. With a cable plugged in, Wi-Fi only searches for networks
//! and checks a new password, so that the device can always be reached through the cable.

use std::io::Write;
use std::os::unix::net::UnixDatagram;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{fs, io};

use serde::Serialize;

use crate::settings::WifiSettings;
use crate::{locked, log, system, App};

const JUMBO_DRIVER: &[u8] = include_bytes!("../extras/built/genet-jumbo.ko.xz");
const WIFI: &[u8] = include_bytes!("../extras/built/wifi.tar.xz");
const DIR: &str = "/run/wifi";
const CARD: &str = "wlan0";
const SUPPLICANT: &str = "/run/wpa/wlan0";
/// Time for the cable to report a connection after the start.
const CABLE_FIRST: Duration = Duration::from_secs(12);
const CHECK_TIME: Duration = Duration::from_secs(25);

fn run(program: &str, args: &[&str]) -> bool {
    let r = Command::new(program).args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
    r.is_ok_and(|s| s.success())
}

/// Starts a program that keeps running. It is collected when it ends.
fn start(program: &str, args: &[&str]) {
    match Command::new(program).args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
        Ok(mut child) => drop(std::thread::spawn(move || child.wait())),
        Err(e) => log!("{program} cannot be started: {e}"),
    }
}

fn unpack(packed: &[u8], program: &str, args: &[&str], to: Stdio) -> io::Result<()> {
    let mut child = Command::new(program).args(args).stdin(Stdio::piped()).stdout(to).stderr(Stdio::null()).spawn()?;
    child.stdin.take().expect("piped").write_all(packed)?;
    if child.wait()?.success() { Ok(()) } else { Err(io::Error::other("cannot be unpacked")) }
}

fn wait_for(path: &str, seconds: u64) -> bool {
    let began = Instant::now();
    while fs::metadata(path).is_err() {
        if began.elapsed() > Duration::from_secs(seconds) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// Asks for an address on the cable again, as the start script does.
fn restart_wired() {
    run("pkill", &["-f", "/etc/network"]);
    run("pkill", &["-f", "udhcpc -f -i eth0"]);
    run("ip", &["addr", "flush", "dev", "eth0"]);
    start("/bin/sh", &["/etc/network"]);
}

/// Replaces the kernel's own driver of the Pi 4, which stops at 1500 bytes. Other devices keep
/// theirs. If anything goes wrong, the kernel's own driver comes back.
pub fn load_jumbo_driver() {
    let driver = |l: &str| fs::read_link(l).ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
    if !system::on_device() || !wait_for("/sys/class/net/eth0/device", 10) {
        return;
    }
    let Some(device) = driver("/sys/class/net/eth0/device") else { return };
    if driver("/sys/class/net/eth0/device/driver").as_deref() != Some("bcmgenet") {
        return;
    }
    let file = "/run/genet-jumbo.ko";
    let unpacked = fs::File::create(file).and_then(|f| unpack(JUMBO_DRIVER, "xz", &["-dc"], f.into()));
    if let Err(e) = unpacked {
        log!("large packets: {e}");
        return;
    }
    run("pkill", &["-f", "/etc/network"]);
    run("pkill", &["-f", "udhcpc -f -i eth0"]);
    let own = "/sys/bus/platform/drivers/bcmgenet";
    let _ = fs::write(format!("{own}/unbind"), &device);
    if run("insmod", &[file]) && wait_for("/sys/class/net/eth0", 5) {
        log!("large packets: driver loaded");
    } else {
        log!("large packets: the driver does not work here, using the one of the kernel");
        run("rmmod", &["genet-jumbo"]);
        let _ = fs::write(format!("{own}/bind"), &device);
        wait_for("/sys/class/net/eth0", 5);
    }
    let _ = fs::remove_file(file);
    start("/bin/sh", &["/etc/network"]);
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Found {
    pub ssid: String,
    /// dBm
    pub signal: i32,
    /// "open", "password" or "unsupported"
    pub security: &'static str,
    pub five_ghz: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Status {
    /// "" while off, then "loading", "failed", "no_network", "searching", "connecting", "address",
    /// "connected", "ready" (cable in use, the password was checked), "cable", "wrong_password" or
    /// "not_found".
    pub state: &'static str,
    pub scanning: bool,
    pub networks: Vec<Found>,
    pub signal: Option<i32>,
    /// Mbit/s
    pub speed: Option<u32>,
    pub frequency: Option<u32>,
}

#[derive(Default)]
pub struct Wifi {
    status: Mutex<Status>,
    /// Audio goes over the air.
    active: AtomicBool,
    scan: AtomicBool,
    changed: AtomicBool,
}

impl Wifi {
    pub fn status(&self) -> Status {
        locked(&self.status).clone()
    }

    pub fn active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    pub fn scan(&self) {
        self.scan.store(true, Ordering::Relaxed);
    }

    /// Another network or password was saved.
    pub fn changed(&self) {
        self.changed.store(true, Ordering::Relaxed);
    }

    fn set(&self, state: &'static str) {
        let mut s = locked(&self.status);
        if s.state != state {
            log!("Wi-Fi: {}", state.replace('_', " "));
            s.state = state;
        }
    }
}

/// The key that is made of name and password. Only this is saved, not the password.
pub fn key(ssid: &[u8], password: &str) -> String {
    let mut out = Vec::new();
    for block in 1u32..=2 {
        let mut u = hmac_sha1(password.as_bytes(), &[ssid, &block.to_be_bytes()].concat());
        let mut t = u;
        for _ in 1..4096 {
            u = hmac_sha1(password.as_bytes(), &u);
            t.iter_mut().zip(u).for_each(|(t, u)| *t ^= u);
        }
        out.extend_from_slice(&t);
    }
    out[..32].iter().map(|b| format!("{b:02x}")).collect()
}

fn hmac_sha1(key: &[u8], message: &[u8]) -> [u8; 20] {
    let mut k = [0u8; 64];
    k[..key.len()].copy_from_slice(key);
    let inner = sha1(&[&k.map(|b| b ^ 0x36)[..], message].concat());
    sha1(&[&k.map(|b| b ^ 0x5c)[..], &inner].concat())
}

fn sha1(message: &[u8]) -> [u8; 20] {
    let mut h = [0x67452301u32, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0];
    let mut m = message.to_vec();
    m.push(0x80);
    m.resize(m.len() + (120 - m.len() % 64) % 64, 0);
    m.extend_from_slice(&(message.len() as u64 * 8).to_be_bytes());
    for chunk in m.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (w, b) in w.iter_mut().zip(chunk.chunks_exact(4)) {
            *w = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, w) in w.iter().enumerate() {
            let (f, k) = match i / 20 {
                0 => ((b & c) | (!b & d), 0x5a827999),
                1 => (b ^ c ^ d, 0x6ed9eba1),
                2 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
                _ => (b ^ c ^ d, 0xca62c1d6u32),
            };
            let t = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(*w);
            (e, d, c, b, a) = (d, c, b.rotate_left(30), a, t);
        }
        for (h, v) in h.iter_mut().zip([a, b, c, d, e]) {
            *h = h.wrapping_add(v);
        }
    }
    let mut out = [0; 20];
    out.chunks_exact_mut(4).zip(h).for_each(|(o, h)| o.copy_from_slice(&h.to_be_bytes()));
    out
}

/// The settings of wpa_supplicant. The name is written as hexadecimal digits, so it can hold anything.
fn supplicant_settings(w: &WifiSettings) -> String {
    let mut s = format!("ctrl_interface=/run/wpa\ncountry={}\n", w.country);
    if !w.ssid.is_empty() {
        let ssid: String = w.ssid.bytes().map(|b| format!("{b:02x}")).collect();
        let security = if w.key.is_empty() { "key_mgmt=NONE".into() } else { format!("key_mgmt=WPA-PSK\n psk={}", w.key) };
        s += &format!("network={{\n ssid={ssid}\n scan_ssid=1\n {security}\n disabled=1\n}}\n");
    }
    s
}

/// One line for each name, the strongest first.
fn read_networks(text: &str) -> Vec<Found> {
    let mut all: Vec<Found> = Vec::new();
    for line in text.lines().skip(1) {
        let mut f = line.splitn(5, '\t').skip(1);
        let (Some(frequency), Some(signal), Some(flags), Some(name)) = (f.next(), f.next(), f.next(), f.next()) else { continue };
        let ssid = plain_name(name);
        if ssid.is_empty() || ssid.starts_with('\0') {
            continue;
        }
        let security = if flags.contains("PSK") {
            "password"
        } else if ["WPA", "RSN", "WEP", "SAE", "OWE", "EAP"].iter().any(|k| flags.contains(k)) {
            "unsupported"
        } else {
            "open"
        };
        all.push(Found { ssid, signal: signal.parse().unwrap_or(-100), security, five_ghz: frequency.parse().unwrap_or(0) > 4000 });
    }
    all.sort_by_key(|f| -f.signal);
    let mut names = std::collections::HashSet::new();
    all.retain(|f| names.insert(f.ssid.clone()));
    all
}

/// wpa_supplicant writes everything but ASCII as `\xNN`.
fn plain_name(s: &str) -> String {
    let mut out = Vec::new();
    let mut c = s.bytes();
    while let Some(b) = c.next() {
        if b != b'\\' {
            out.push(b);
            continue;
        }
        match c.next() {
            Some(b'x') => {
                let hex = [c.next().unwrap_or(b'0'), c.next().unwrap_or(b'0')];
                out.push(std::str::from_utf8(&hex).ok().and_then(|h| u8::from_str_radix(h, 16).ok()).unwrap_or(b'?'));
            }
            Some(b'n') => out.push(b'\n'),
            Some(b'r') => out.push(b'\r'),
            Some(b't') => out.push(b'\t'),
            Some(b'e') => out.push(0x1b),
            Some(o) => out.push(o),
            None => {}
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Commands to wpa_supplicant, and what it reports by itself.
struct Supplicant {
    commands: UnixDatagram,
    events: UnixDatagram,
}

impl Supplicant {
    fn connect() -> io::Result<Self> {
        let open = |own: &str| {
            let _ = fs::remove_file(own);
            let s = UnixDatagram::bind(own)?;
            s.connect(SUPPLICANT)?;
            s.set_read_timeout(Some(Duration::from_secs(3)))?;
            Ok::<_, io::Error>(s)
        };
        let s = Self { commands: open("/run/wpa-commands")?, events: open("/run/wpa-events")? };
        s.events.send(b"ATTACH")?;
        let mut buf = [0; 64];
        s.events.recv(&mut buf)?;
        s.events.set_nonblocking(true)?;
        Ok(s)
    }

    fn ask(&self, command: &str) -> io::Result<String> {
        self.commands.send(command.as_bytes())?;
        let mut buf = vec![0; 65536];
        let n = self.commands.recv(&mut buf)?;
        Ok(String::from_utf8_lossy(&buf[..n]).into_owned())
    }

    fn events(&self) -> Vec<String> {
        let mut buf = [0; 4096];
        std::iter::from_fn(|| self.events.recv(&mut buf).ok().map(|n| String::from_utf8_lossy(&buf[..n]).into_owned())).collect()
    }
}

fn value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
}

fn has_address(card: &str) -> bool {
    let r = Command::new("ip").args(["-4", "-o", "addr", "show", "dev", card]).stdin(Stdio::null()).output();
    r.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains(" inet "))
}

fn cable() -> bool {
    fs::read_to_string("/sys/class/net/eth0/carrier").is_ok_and(|s| s.trim() == "1")
}

fn load(app: &App) -> io::Result<Supplicant> {
    fs::create_dir_all(DIR)?;
    unpack(WIFI, "tar", &["-xJ", "-f", "-", "-C", DIR], Stdio::null())?;
    fs::write("/sys/module/firmware_class/parameters/path", format!("{DIR}/firmware"))?;
    // The driver asks the kernel for a part of itself by name
    let helper = format!("{DIR}/load");
    fs::write(&helper, format!("#!/bin/sh\nfor n; do case \"$n\" in brcmfmac-*) exec /bin/busybox insmod {DIR}/$n.ko;; esac; done\nexit 1\n"))?;
    run("chmod", &["755", &helper]);
    fs::write("/proc/sys/kernel/modprobe", &helper)?;
    for m in ["rfkill", "cfg80211", "brcmutil", "bcm2835-mmc", "brcmfmac"] {
        if !run("insmod", &[&format!("{DIR}/{m}.ko")]) && fs::metadata(format!("/sys/module/{}", m.replace('-', "_"))).is_err() {
            log!("Wi-Fi: {m} cannot be loaded");
        }
    }
    if !wait_for(&format!("/sys/class/net/{CARD}"), 20) {
        return Err(io::Error::other("no Wi-Fi hardware was found"));
    }
    connect(&locked(&app.settings).wifi.clone())
}

fn connect(w: &WifiSettings) -> io::Result<Supplicant> {
    let file = "/run/wpa.conf";
    fs::write(file, supplicant_settings(w))?;
    run("chmod", &["600", file]);
    start(&format!("{DIR}/wpa_supplicant"), &["-i", CARD, "-D", "nl80211", "-c", file]);
    if !wait_for(SUPPLICANT, 10) {
        return Err(io::Error::other("wpa_supplicant does not answer"));
    }
    let s = Supplicant::connect()?;
    // The chip would otherwise sleep between packets
    s.ask("SET ps 0")?;
    Ok(s)
}

/// Runs only while Wi-Fi is switched on.
pub fn supervise(app: Arc<App>) {
    let wifi = &app.wifi;
    wifi.set("loading");
    let mut s = match load(&app) {
        Ok(s) => s,
        Err(e) => {
            log!("Wi-Fi: {e}");
            wifi.set("failed");
            return;
        }
    };
    let began = Instant::now();
    wifi.scan();
    // While a cable is used: until when a new password is checked
    let mut check = None::<Instant>;
    let mut checked = false;
    let mut scanning = None::<Instant>;
    let mut scanned = Instant::now();
    let mut joined = false;
    let mut asked_address = false;
    let mut problem = None::<&'static str>;
    let mut cable_seen = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(500));
        if fs::metadata(SUPPLICANT).is_err() {
            log!("Wi-Fi: wpa_supplicant ended, starting it again");
            (joined, asked_address) = (false, false);
            match connect(&locked(&app.settings).wifi.clone()) {
                Ok(new) => s = new,
                Err(_) => std::thread::sleep(Duration::from_secs(5)),
            }
            continue;
        }
        let saved = locked(&app.settings).wifi.clone();
        if wifi.changed.swap(false, Ordering::Relaxed) {
            let _ = s.ask("DISCONNECT");
            let _ = fs::write("/run/wpa.conf", supplicant_settings(&saved));
            let _ = s.ask("RECONFIGURE");
            run("pkill", &["-f", "udhcpc -f -i wlan0"]);
            run("ip", &["addr", "flush", "dev", CARD]);
            (joined, asked_address, problem, checked) = (false, false, None, false);
            check = Some(Instant::now());
            wifi.active.store(false, Ordering::Relaxed);
        }
        // An access point may only appear later, and someone waits for the list
        if saved.ssid.is_empty() && scanned.elapsed() > Duration::from_secs(10) && locked(&wifi.status).networks.is_empty() {
            wifi.scan();
        }
        if scanning.is_none() && wifi.scan.load(Ordering::Relaxed) && s.ask("SCAN").is_ok_and(|a| a.starts_with("OK")) {
            wifi.scan.store(false, Ordering::Relaxed);
            scanned = Instant::now();
            scanning = Some(scanned);
        }
        for e in s.events() {
            if e.contains("CTRL-EVENT-SCAN-RESULTS") {
                if let Ok(list) = s.ask("SCAN_RESULTS") {
                    locked(&wifi.status).networks = read_networks(&list);
                }
                scanning = None;
            } else if e.contains("reason=WRONG_KEY") || e.contains("pre-shared key may be incorrect") {
                problem = Some("wrong_password");
            } else if e.contains("CTRL-EVENT-NETWORK-NOT-FOUND") && problem != Some("wrong_password") {
                problem = Some("not_found");
            } else if e.contains("CTRL-EVENT-CONNECTED") {
                problem = None;
            }
        }
        if scanning.is_some_and(|t| t.elapsed() > Duration::from_secs(15)) {
            scanning = None;
        }
        locked(&wifi.status).scanning = scanning.is_some();

        let cable = cable();
        if cable {
            cable_seen = Instant::now();
        }
        let status = s.ask("STATUS").unwrap_or_default();
        let associated = value(&status, "wpa_state") == Some("COMPLETED");
        if saved.ssid.is_empty() {
            wifi.set("no_network");
            continue;
        }
        if cable {
            if wifi.active() {
                // Back to the cable, but only once it can be used
                if !has_address("eth0") {
                    if !asked_address {
                        restart_wired();
                        asked_address = true;
                    }
                    continue;
                }
                wifi.active.store(false, Ordering::Relaxed);
                app.transport_changed();
            }
            if check.is_some_and(|t| associated || t.elapsed() > CHECK_TIME) {
                checked = associated;
                check = None;
            }
            if check.is_some() {
                if !joined {
                    let _ = s.ask("ENABLE_NETWORK all");
                    let _ = s.ask("RECONNECT");
                    joined = true;
                }
                wifi.set(problem.unwrap_or("connecting"));
            } else {
                if joined {
                    let _ = s.ask("DISCONNECT");
                    let _ = s.ask("DISABLE_NETWORK all");
                    run("pkill", &["-f", "udhcpc -f -i wlan0"]);
                    run("ip", &["addr", "flush", "dev", CARD]);
                    joined = false;
                }
                asked_address = false;
                wifi.set(if checked { "ready" } else { problem.unwrap_or("cable") });
            }
            let mut st = locked(&wifi.status);
            (st.signal, st.speed, st.frequency) = (None, None, None);
            continue;
        }

        // No cable
        if !wifi.active() && (began.elapsed() < CABLE_FIRST || cable_seen.elapsed() < Duration::from_secs(3)) {
            continue;
        }
        if !joined {
            let _ = s.ask("ENABLE_NETWORK all");
            let _ = s.ask("RECONNECT");
            joined = true;
        }
        check = None;
        if !associated {
            wifi.set(problem.unwrap_or("connecting"));
            continue;
        }
        checked = true;
        if !wifi.active() {
            // The address of the cable would otherwise still be used
            run("pkill", &["-f", "udhcpc -f -i eth0"]);
            run("ip", &["addr", "flush", "dev", "eth0"]);
            let _ = s.ask("SET ps 0");
            start("udhcpc", &["-f", "-i", CARD, "-s", "/etc/dhcp", "-t", "4", "-T", "2", "-A", "10", "-x", "hostname:rooNAA"]);
            wifi.active.store(true, Ordering::Relaxed);
            asked_address = false;
            app.transport_changed();
        }
        wifi.set(if has_address(CARD) { "connected" } else { "address" });
        if let Ok(p) = s.ask("SIGNAL_POLL") {
            let mut st = locked(&wifi.status);
            st.signal = value(&p, "RSSI").and_then(|v| v.parse().ok());
            st.speed = value(&p, "LINKSPEED").and_then(|v| v.parse().ok());
            st.frequency = value(&p, "FREQUENCY").and_then(|v| v.parse().ok());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_match_the_examples_of_the_standard() {
        assert_eq!(key(b"IEEE", "password"), "f42c6fc52df0ebef9ebb4b90b38a5f902e83fe1b135a70e23aed762e9710a12e");
        assert_eq!(key(b"ThisIsASSID", "ThisIsAPassword"), "0dc0d6eb90555ed6419756b9a15ec3e3209b63df707dd508d14581f8982721af");
        for n in [0usize, 54, 55, 56, 63, 64, 65] {
            assert_eq!(sha1(&vec![b'a'; n]).len(), 20);
        }
        let hex = |b: [u8; 20]| b.iter().map(|b| format!("{b:02x}")).collect::<String>();
        assert_eq!(hex(sha1(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")), "84983e441c3bd26ebaae4aa1f95129e5e54670f1");
        assert_eq!(hex(sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
    }

    #[test]
    fn found_networks_are_listed_once_with_their_names() {
        let list = "bssid / frequency / signal level / flags / ssid\n\
            00:00:00:00:00:01\t2412\t-60\t[WPA2-PSK-CCMP][ESS]\tHome\n\
            00:00:00:00:00:02\t5180\t-48\t[WPA2-PSK+SAE-CCMP][ESS]\tHome\n\
            00:00:00:00:00:03\t2412\t-70\t[ESS]\t\\xe5\\xae\\xb6\\\\\n\
            00:00:00:00:00:04\t2412\t-71\t[WPA2-SAE-CCMP][ESS]\tNew\n\
            00:00:00:00:00:05\t2412\t-72\t[ESS]\t\n";
        let f = |ssid: &str, signal, security, five_ghz| Found { ssid: ssid.into(), signal, security, five_ghz };
        assert_eq!(read_networks(list), [f("Home", -48, "password", true), f("家\\", -70, "open", false), f("New", -71, "unsupported", false)]);
    }

    #[test]
    fn names_cannot_change_the_settings_of_the_supplicant() {
        let w = WifiSettings { ssid: "a\"\n}".into(), key: "00".repeat(32), ..Default::default() };
        let s = supplicant_settings(&w);
        assert!(s.contains("ssid=61220a7d\n") && !s.contains('"'));
    }
}

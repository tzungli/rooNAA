//! The Raspberry Pi itself: files on the card, priorities, lights, restart.

use std::ffi::CString;
use std::fs;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::PathBuf;

use crate::log;
use crate::settings::Settings;

/// `true` on the rooNAA card, `false` when the program runs on a computer for tests.
pub fn on_device() -> bool {
    std::env::var_os("ROONA_DEVICE").is_some()
}

fn data_dir() -> PathBuf {
    std::env::var_os("ROONA_DATA").map_or_else(|| PathBuf::from("."), PathBuf::from)
}

#[derive(Clone, Copy, PartialEq)]
enum Card {
    ReadOnly,
    Writable,
    /// Every change of the directory is on the card before the next one begins.
    InOrder,
}

fn remount(card: Card) {
    if !on_device() {
        return;
    }
    let dir = CString::new("/boot").expect("no zero byte");
    let flags = match card {
        Card::ReadOnly => libc::MS_RDONLY,
        Card::Writable => 0,
        Card::InOrder => libc::MS_SYNCHRONOUS,
    };
    if unsafe { libc::mount(std::ptr::null(), dir.as_ptr(), std::ptr::null(), libc::MS_REMOUNT | flags, std::ptr::null()) } < 0 {
        log!("the card cannot be mounted again: {}", std::io::Error::last_os_error());
    }
}

/// Writes completely or not at all. The card is only writable for this moment, so that pulling the
/// plug cannot damage it.
///
/// First the new files are written beside the old ones, then they take their names. Without
/// `Card::InOrder` the old file could already be gone on the card before the new one has its name.
static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn store(files: &[(&str, Option<&[u8]>)]) -> std::io::Result<()> {
    let _guard = crate::locked(&ONE_AT_A_TIME);
    let part = |name: &str| data_dir().join(format!("{name}.new"));
    // One sector is written completely or not at all. This is the safest way for the start settings,
    // without which the card would not start.
    let one_sector = |name: &str, data: &[u8]| data.len() <= 512 && fs::metadata(data_dir().join(name)).is_ok_and(|m| m.len() == data.len() as u64);
    remount(Card::Writable);
    let result = (|| {
        for (name, data) in files {
            if let Some(data) = data.filter(|d| !one_sector(name, d)) {
                let mut f = fs::File::create(part(name))?;
                f.write_all(data)?;
                f.sync_all()?;
            }
        }
        unsafe { libc::sync() };
        remount(Card::InOrder);
        for (name, data) in files {
            let path = data_dir().join(name);
            if let Some(data) = data.filter(|d| one_sector(name, d)) {
                let mut f = fs::File::options().write(true).open(&path)?;
                f.write_all(data)?;
                f.sync_all()?;
            } else if data.is_some() {
                fs::rename(part(name), &path)?;
            } else if path.exists() {
                fs::remove_file(&path)?;
            }
        }
        fs::File::open(data_dir())?.sync_all()
    })();
    unsafe { libc::sync() };
    remount(Card::ReadOnly);
    result
}

const SPEEDS: &str = "speed.json";

pub fn load_speeds() -> Option<String> {
    fs::read_to_string(data_dir().join(SPEEDS)).ok()
}

pub fn save_speeds(json: &[u8]) -> std::io::Result<()> {
    store(&[(SPEEDS, Some(json))])
}

const CARD_CONFIG: &str = "config.txt";

/// The official 1.8 GHz of later Raspberry Pi 4 boards instead of 1.5.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct Boost {
    /// What the card asks for.
    pub on: bool,
    /// The highest clock since the last start, 0 if unknown.
    pub most_mhz: u32,
}

/// The first boards lack the stronger supply for the processor. The Raspberry Pi 400 and 5 run at their
/// full clock without this.
fn can_boost(model: &str) -> bool {
    let revision = model.strip_prefix("Raspberry Pi 4 Model B Rev 1.").and_then(|r| r.parse::<u32>().ok());
    revision.is_some_and(|r| r >= 4)
}

fn is_boosted(config: &str) -> bool {
    config.lines().filter_map(|l| l.trim().strip_prefix("arm_boost=")).next_back() == Some("1")
}

/// Leaves every other line as it is. The new one goes to the top, ahead of any part for certain models only.
fn with_boost(config: &str, on: bool) -> String {
    let rest = config.split_inclusive('\n').filter(|l| !l.trim().starts_with("arm_boost="));
    on.then_some("arm_boost=1\n").into_iter().chain(rest).collect()
}

/// `None` if this device has no such choice.
pub fn boost(model: &str) -> Option<Boost> {
    static MOST: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    if !can_boost(model) {
        return None;
    }
    let config = fs::read_to_string(data_dir().join(CARD_CONFIG)).ok()?;
    Some(Boost { on: is_boosted(&config), most_mhz: *MOST.get_or_init(most_mhz) })
}

/// Counts from the next start. The measured speeds are for the other clock, so they are removed.
pub fn set_boost(on: bool) -> std::io::Result<()> {
    let config = card_config()?;
    store(&[(CARD_CONFIG, Some(with_boost(&config, on).as_bytes())), (SPEEDS, None)])
}

pub fn load_settings() -> Settings {
    parse_settings(&fs::read_to_string(data_dir().join("roona.json")).unwrap_or_default())
}

fn parse_settings(text: &str) -> Settings {
    if text.is_empty() {
        return Settings::default();
    }
    match serde_json::from_str::<Settings>(text).map_err(|e| e.to_string()).and_then(|s| s.checked().map_err(String::from)) {
        Ok(mut s) => {
            // The default name until 0.2.0, which was saved along with any other setting
            if s.name == "rooNA" {
                s.name = Settings::default().name;
            }
            // One-time seamless migration: upgrade the old -4.0 dB default headroom to -3.0 dB
            if !s.headroom_default_v3 {
                if (s.upsampling.headroom_db - (-4.0)).abs() < 1e-4 {
                    s.upsampling.headroom_db = -3.0;
                }
                s.headroom_default_v3 = true;
            }
            s
        }
        Err(e) => {
            log!("the settings on the card are not readable ({e}), using the defaults");
            Settings::default()
        }
    }
}

pub fn save_settings(s: &Settings) -> std::io::Result<()> {
    let json = serde_json::to_vec_pretty(s)?;
    // Read by the start script. The values were checked, so they hold nothing but digits and dots.
    let n = &s.network;
    let net = format!("ADDRESS={}\nPREFIX={}\nGATEWAY={}\n", n.address, n.prefix, n.gateway);
    let config = config_with_wifi(s.wifi.enabled);
    let mut files = vec![("roona.json", Some(&json[..])), ("network.conf", n.fixed.then_some(net.as_bytes()))];
    if let Some(c) = &config {
        files.push((CARD_CONFIG, Some(c.as_bytes())));
    }
    store(&files)
}

pub fn save_data(name: &str, bytes: &[u8]) -> std::io::Result<()> {
    store(&[(name, Some(bytes))])
}

pub fn load_data(name: &str) -> Option<Vec<u8>> {
    fs::read(data_dir().join(name)).ok()
}

/// The start settings of the Pi with the Wi-Fi chip switched on or off, if that is a change.
fn config_with_wifi(on: bool) -> Option<String> {
    let old = on_device().then(|| card_config().ok())??;
    let new = switch_wifi(&old, on);
    (new != old).then_some(new)
}

fn switch_wifi(config: &str, on: bool) -> String {
    const OFF: &str = "dtoverlay=disable-wifi";
    // Of the same length, so that only one sector of the card changes
    const NOT_OFF: &str = "#toverlay=disable-wifi";
    let (from, to) = if on { (OFF, NOT_OFF) } else { (NOT_OFF, OFF) };
    config.split_inclusive('\n').map(|l| if l.trim_end() == from { l.replacen(from, to, 1) } else { l.into() }).collect()
}

/// The start settings of the Pi, to be changed and written back.
fn card_config() -> std::io::Result<String> {
    let config = fs::read_to_string(data_dir().join(CARD_CONFIG))?;
    // Without this line the card would not start any more
    if !config.lines().any(|l| l.trim().starts_with("kernel=")) {
        return Err(std::io::Error::other("config.txt is not complete"));
    }
    Ok(config)
}

/// `true` if the Wi-Fi chip has power. Otherwise the start settings are put right for the next start,
/// which is only needed if the power was cut while they were saved.
pub fn wifi_power(s: &Settings) -> bool {
    let right = config_with_wifi(true).is_none();
    if !right {
        let saved = save_settings(s);
        log!("Wi-Fi: works after the next restart {}", saved.map_or_else(|e| format!("({e})"), |()| String::new()));
    }
    right
}

/// Large packets are only for audio, which first tests if they arrive. Everything else, above all the
/// web page, must also work where a part of the network does not carry them.
pub fn small_segments(l: std::net::TcpListener) -> std::net::TcpListener {
    let size: libc::c_int = 1460;
    unsafe { libc::setsockopt(l.as_raw_fd(), libc::IPPROTO_TCP, libc::TCP_MAXSEG, (&size as *const libc::c_int).cast(), 4) };
    l
}

/// 64-bit ARM, or the computer on which the tests run.
const MACHINE: u8 = if cfg!(target_arch = "aarch64") { 0xB7 } else { 62 };
const UPDATE_MAGIC: &[u8] = b"ROONA-UPDATE-1\n\0";

/// Checks an update file and returns the program in it.
pub fn unpack_update(file: &[u8]) -> Result<&[u8], &'static str> {
    let head = UPDATE_MAGIC.len() + 8;
    if file.len() < head + 20 || &file[..UPDATE_MAGIC.len()] != UPDATE_MAGIC {
        return Err("not an update for rooNAA");
    }
    let num = |i: usize| u32::from_le_bytes([file[i], file[i + 1], file[i + 2], file[i + 3]]);
    let program = &file[head..];
    if num(UPDATE_MAGIC.len()) as usize != program.len() || num(UPDATE_MAGIC.len() + 4) != crate::wire::crc32(program) {
        return Err("the file is damaged");
    }
    // An ELF program for this processor
    if &program[..5] != b"\x7fELF\x02" || program[18] != MACHINE {
        return Err("not a program for this device");
    }
    Ok(program)
}

const PROGRAM: &str = "roona.bin";
const OLD_PROGRAM: &str = "roona.old";
const UPDATE_RECORD: &str = "update.json";

/// The record has to be there first: without it, nobody would watch the new version. `None` goes back to
/// the program that came with the card image.
pub fn place_program(program: Option<&[u8]>, record: &[u8]) -> std::io::Result<()> {
    store(&[(UPDATE_RECORD, Some(record)), (PROGRAM, program)])
}

pub fn load_update_record() -> Option<String> {
    fs::read_to_string(data_dir().join(UPDATE_RECORD)).ok()
}

pub fn save_update_record(record: &[u8]) -> std::io::Result<()> {
    store(&[(UPDATE_RECORD, Some(record))])
}

/// Copies the present program, for the case that the next one does not work. `false` if it is the one of
/// the card image, which stays anyway. An error if there is no room for the copy and the next one.
pub fn keep_old_program(next: u64) -> std::io::Result<bool> {
    forget_old_program()?;
    let path = data_dir().join(PROGRAM);
    let present = if path.exists() { Some(fs::read(path)?) } else { None };
    room(present.as_ref().map_or(0, |p| p.len() as u64) + next + (1 << 20))?;
    if present.is_some() {
        store(&[(OLD_PROGRAM, present.as_deref())])?;
    }
    Ok(present.is_some())
}

pub fn forget_old_program() -> std::io::Result<()> {
    if data_dir().join(OLD_PROGRAM).exists() { store(&[(OLD_PROGRAM, None)]) } else { Ok(()) }
}

/// Puts the kept program in its place again, or leaves that to the one of the card image.
pub fn take_back_program(kept: bool) -> std::io::Result<()> {
    let _guard = crate::locked(&ONE_AT_A_TIME);
    let (old, path) = (data_dir().join(OLD_PROGRAM), data_dir().join(PROGRAM));
    remount(Card::InOrder);
    let result = (|| {
        if kept && old.exists() {
            fs::rename(old, path)?;
        } else if path.exists() {
            fs::remove_file(path)?;
        }
        fs::File::open(data_dir())?.sync_all()
    })();
    unsafe { libc::sync() };
    remount(Card::ReadOnly);
    result
}

/// `true` if the program of the card image runs although there is another one, because the start script gave
/// that one up.
pub fn is_fallback() -> bool {
    on_device() && std::env::current_exe().is_ok_and(|p| p.starts_with("/bin")) && data_dir().join(PROGRAM).exists()
}

/// In memory.
pub fn scratch_dir() -> PathBuf {
    if on_device() { PathBuf::from("/run") } else { std::env::temp_dir() }
}

const SOLOIST: &str = "soloist.tgz";
const SOLOIST_KEY: &str = "soloist.key";
const SOLOIST_SESSION: &str = "soloist.dat";

/// The archive as it came from Spotify.
pub fn load_soloist() -> Option<Vec<u8>> {
    fs::read(data_dir().join(SOLOIST)).ok()
}

pub fn save_soloist(archive: Option<&[u8]>) -> std::io::Result<()> {
    if let Some(a) = archive {
        room_for(a.len() as u64)?;
    }
    store(&[(SOLOIST, archive)])
}

pub fn load_soloist_key() -> Option<String> {
    fs::read_to_string(data_dir().join(SOLOIST_KEY)).ok().map(|k| k.trim().to_string()).filter(|k| !k.is_empty())
}

pub fn save_soloist_key(key: Option<&str>) -> std::io::Result<()> {
    store(&[(SOLOIST_KEY, key.map(str::as_bytes))])
}

/// What keeps this device connected to the account.
pub fn load_soloist_session() -> Option<Vec<u8>> {
    fs::read(data_dir().join(SOLOIST_SESSION)).ok()
}

pub fn save_soloist_session(session: Option<&[u8]>) -> std::io::Result<()> {
    store(&[(SOLOIST_SESSION, session)])
}

const HQP_NAA_DEB: &str = "networkaudiod.deb";
const HQP_NAA_VER: &str = "networkaudiod.ver";

/// The official Signalyst `networkaudiod` ARM64 `.deb` downloaded or uploaded by the user.
pub fn load_naa() -> Option<Vec<u8>> {
    fs::read(data_dir().join(HQP_NAA_DEB)).ok()
}

pub fn load_naa_version() -> Option<String> {
    fs::read_to_string(data_dir().join(HQP_NAA_VER)).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

pub fn save_naa(archive: Option<&[u8]>, version: Option<&str>) -> std::io::Result<()> {
    if let Some(a) = archive {
        room_for(a.len() as u64)?;
    }
    store(&[(HQP_NAA_DEB, archive), (HQP_NAA_VER, version.map(str::as_bytes))])
}

const ROON_ARCHIVE: &str = "roonbridge.tar.bz2";
const ROON_VER: &str = "roonbridge.ver";
const ROON_ID: &str = "roonbridge.id";

/// Persisted Roon Bridge unique machine ID (`.rmembid`) so Roon Core recognizes this device across reboots.
pub fn load_roon_id() -> Option<Vec<u8>> {
    fs::read(data_dir().join(ROON_ID)).ok().filter(|b| !b.is_empty())
}

pub fn save_roon_id(id: Option<&[u8]>) -> std::io::Result<()> {
    store(&[(ROON_ID, id)])
}

/// The official Roon Labs `RoonBridge_linuxarmv8.tar.bz2` downloaded or uploaded by the user.
pub fn load_roon() -> Option<Vec<u8>> {
    fs::read(data_dir().join(ROON_ARCHIVE)).ok()
}

pub fn load_roon_version() -> Option<String> {
    fs::read_to_string(data_dir().join(ROON_VER)).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

pub fn save_roon(archive: Option<&[u8]>, version: Option<&str>) -> std::io::Result<()> {
    if let Some(a) = archive {
        room_for(a.len() as u64)?;
    }
    store(&[(ROON_ARCHIVE, archive), (ROON_VER, version.map(str::as_bytes))])
}

/// Leaves enough free for the next update of this device.
fn room_for(bytes: u64) -> std::io::Result<()> {
    const SPARE: u64 = 64 << 20;
    room(bytes + SPARE)
}

fn room(bytes: u64) -> std::io::Result<()> {
    let dir = CString::new(data_dir().to_string_lossy().as_bytes()).map_err(std::io::Error::other)?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(dir.as_ptr(), &mut s) } == 0 && (s.f_bavail as u64 * s.f_frsize as u64) < bytes {
        return Err(std::io::Error::other("there is not enough room"));
    }
    Ok(())
}

/// The Raspberry Pi forgets the time without power. Asks for it on the internet if it is wrong. `false`
/// if there was no answer.
pub fn set_clock() -> bool {
    /// December 2026. The time cannot be before this program was written.
    const LEAST: u64 = 1_796_100_000;
    let now = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    if !on_device() || now() > LEAST {
        return true;
    }
    for _ in 0..5 {
        use_router_for_names();
        for server in ["time.cloudflare.com", "time.google.com"] {
            match ask_time(server) {
                Ok((s, ns)) if s > LEAST => {
                    let t = libc::timespec { tv_sec: s as _, tv_nsec: ns as _ };
                    if unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &t) } == 0 {
                        log!("the clock was set by {server}");
                        return true;
                    }
                }
                Ok(_) => {}
                Err(e) => log!("no time from {server}: {e}"),
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
    false
}

/// Seconds since 1970 and nanoseconds, by SNTP.
fn ask_time(server: &str) -> std::io::Result<(u64, u32)> {
    use std::net::ToSocketAddrs;
    let to = (server, 123).to_socket_addrs()?.find(|a| a.is_ipv4()).ok_or(std::io::ErrorKind::NotFound)?;
    let s = std::net::UdpSocket::bind("0.0.0.0:0")?;
    s.set_read_timeout(Some(std::time::Duration::from_secs(2)))?;
    s.connect(to)?;
    // Version 4, client. The number comes back, so that an answer to something else is not taken
    let mut ask = [0u8; 48];
    ask[0] = 0x23;
    let own = crate::control::random().to_be_bytes();
    ask[40..].copy_from_slice(&own);
    let began = std::time::Instant::now();
    s.send(&ask)?;
    let mut b = [0u8; 48];
    let n = s.recv(&mut b)?;
    read_time(&b[..n], &own, began.elapsed()).ok_or_else(|| std::io::Error::other("not a valid answer"))
}

fn read_time(b: &[u8], own: &[u8], took: std::time::Duration) -> Option<(u64, u32)> {
    /// From 1900 to 1970.
    const BEFORE: u64 = 2_208_988_800;
    if b.len() < 48 || b[0] & 7 != 4 || b[0] >> 6 == 3 || b[1] == 0 || b[1] > 15 || &b[24..32] != own {
        return None;
    }
    let word = |i: usize| u32::from_be_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]) as u64;
    // The count begins again in 2036
    let s = (word(40) + if word(40) < 1 << 31 { 1 << 32 } else { 0 }).checked_sub(BEFORE)?;
    let t = std::time::Duration::new(s, (word(44) * 1_000_000_000 >> 32) as u32) + took / 2;
    Some((t.as_secs(), t.subsec_nanos()))
}

pub fn make_realtime(priority: i32, cpu: usize) {
    if !on_device() {
        return;
    }
    unsafe {
        let mut p: libc::sched_param = std::mem::zeroed();
        p.sched_priority = priority;
        if libc::syscall(libc::SYS_sched_setscheduler, 0, libc::SCHED_FIFO, &p) < 0 {
            log!("no realtime priority: {}", std::io::Error::last_os_error());
        }
    }
    use_core(cpu);
}

/// Keeps this thread on one processor core. The upper two are free of everything else.
pub fn use_core(cpu: usize) {
    if !on_device() {
        return;
    }
    // Asking for the number of cores first does not work: musl only counts those this thread may use
    // so far, and `isolcpus` leaves out the upper two
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_SET(cpu, &mut set);
        if libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set) < 0 {
            log!("core {cpu} cannot be used: {}", std::io::Error::last_os_error());
        }
    }
}

/// Behind everything else, for work that nobody waits for.
pub fn stay_behind() {
    if on_device() {
        unsafe { libc::setpriority(libc::PRIO_PROCESS, libc::gettid() as _, 19) };
    }
}

/// `true` if the firmware can read the description of a screen on one of the two sockets. The one it
/// draws on comes first.
pub fn screen_answers() -> bool {
    const PROPERTY: u32 = 0xC008_6400;
    let Ok(file) = fs::File::open("/dev/vcio") else { return false };
    (0..2).any(|display| {
        // Size, request, tag, room for its values, request, block, display, 128 bytes, end
        let mut m = [0u32; 40];
        m[..7].copy_from_slice(&[160, 0, 0x0003_0023, 136, 0, 0, display]);
        let done = unsafe { libc::ioctl(file.as_raw_fd(), PROPERTY as _, m.as_mut_ptr()) };
        done >= 0 && m[1] == 0x8000_0000 && m[7] == 0xFFFF_FF00 && m[8] == 0x00FF_FFFF
    })
}

/// Ahead of the threads without a deadline, behind the realtime ones.
pub fn prefer() {
    if on_device() {
        unsafe { libc::setpriority(libc::PRIO_PROCESS, libc::gettid() as _, -10) };
    }
}

/// In memory, so it is there after a restart of the program and gone after one of the device.
const KEPT: &str = "/run/roona.log";
const MOST_KEPT: u64 = 256 << 10;

pub fn keep_line(line: &str) {
    if !on_device() {
        return;
    }
    if let Ok(mut f) = fs::File::options().append(true).create(true).open(KEPT) {
        if f.metadata().is_ok_and(|m| m.len() < MOST_KEPT) {
            let _ = f.write_all(format!("{line}\n").as_bytes());
        }
    }
}

/// What the program wrote before it was started again.
pub fn kept_lines() -> Option<String> {
    let old = on_device().then(|| fs::read(KEPT).ok())??;
    let _ = fs::remove_file(KEPT);
    Some(String::from_utf8_lossy(&old).into_owned())
}

pub fn lock_memory() {
    if on_device() {
        unsafe { libc::mlockall(libc::MCL_CURRENT | libc::MCL_FUTURE) };
    }
}

pub fn apply_leds(off: bool) {
    if !on_device() {
        return;
    }
    for (led, trigger) in [("PWR", "default-on"), ("ACT", "heartbeat")] {
        let dir = format!("/sys/class/leds/{led}");
        let _ = fs::write(format!("{dir}/trigger"), if off { "none" } else { trigger });
        if off {
            let _ = fs::write(format!("{dir}/brightness"), "0");
        }
    }
}

/// Loads or unloads the Linux `snd-dummy` virtual ALSA sound card (for testing without a physical DAC).
pub fn apply_dummy_dac(enabled: bool) {
    if !on_device() {
        return;
    }
    let args: &[&str] = if enabled { &["snd-dummy"] } else { &["-r", "snd-dummy"] };
    match std::process::Command::new("modprobe").args(args).output() {
        Ok(o) if o.status.success() => log!("virtual DAC (snd-dummy): {}", if enabled { "loaded" } else { "unloaded" }),
        Ok(o) if enabled => {
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            log!("virtual DAC (snd-dummy) failed to load: {err}");
        }
        Err(e) if enabled => log!("virtual DAC (snd-dummy) failed: {e}"),
        _ => {}
    }
}

pub fn restart(power_off: bool) {
    log!("{}", if power_off { "power off" } else { "restart" });
    if on_device() {
        std::thread::sleep(std::time::Duration::from_millis(500));
        unsafe {
            libc::sync();
            libc::reboot(if power_off { libc::RB_POWER_OFF } else { libc::RB_AUTOBOOT });
        }
    }
}

fn first_line(path: &str) -> String {
    fs::read_to_string(path).unwrap_or_default().trim_end_matches('\0').trim().to_string()
}

pub fn model() -> String {
    // For tests on a computer
    if let Ok(m) = std::env::var("ROONA_MODEL") {
        return m;
    }
    Some(first_line("/proc/device-tree/model")).filter(|m| !m.is_empty()).unwrap_or_else(|| "computer".into())
}

pub fn temperature() -> Option<f32> {
    first_line("/sys/class/thermal/thermal_zone0/temp").parse::<f32>().ok().map(|t| t / 1000.0)
}

/// What the firmware reports: bit 0 weak supply, 1 clock limited, 2 slowed down, 3 warm, and the same
/// from bit 16 on for anything since the start.
fn throttle_bits() -> u32 {
    let file = first_line("/sys/devices/platform/soc/soc:firmware/get_throttled");
    u32::from_str_radix(file.trim_start_matches("0x"), 16).ok().or_else(|| firmware([0x0003_0046, 0, 0]).map(|v| v[0])).unwrap_or(0)
}

/// `true` while the Raspberry Pi runs slower because it is too hot or its supply is too weak.
pub fn throttled() -> bool {
    throttle_bits() & 15 != 0
}

/// `true` if the supply was too weak at any time since the start.
pub fn weak_supply() -> bool {
    throttle_bits() & 0x1_0001 != 0
}

/// Asks the firmware of the Raspberry Pi: a tag with up to two values. Returns the values of the answer.
fn firmware(ask: [u32; 3]) -> Option<[u32; 2]> {
    /// `_IOWR(100, 0, char *)`
    const PROPERTY: u32 = 0xC008_6400;
    if !on_device() {
        return None;
    }
    let file = fs::File::open("/dev/vcio").ok()?;
    let [tag, a, b] = ask;
    // Size, request, tag, room for its values, request, the values (three for the clock), end
    let mut m = [36u32, 0, tag, 12, 0, a, b, 0, 0];
    let done = unsafe { libc::ioctl(file.as_raw_fd(), PROPERTY as _, m.as_mut_ptr()) };
    (done >= 0 && m[1] == 0x8000_0000).then_some([m[5], m[6]])
}

/// How fast the processor really runs: it takes one cycle for each of a chain of additions.
pub fn clock_mhz() -> Option<u32> {
    #[cfg(target_arch = "aarch64")]
    {
        const ROUNDS: u64 = 1000;
        let once = || {
            let began = std::time::Instant::now();
            // SAFETY: only counts in registers
            unsafe {
                std::arch::asm!("2:", ".rept 100", "add {x}, {x}, #1", ".endr", "subs {n}, {n}, #1", "b.ne 2b",
                    x = inout(reg) 0u64 => _, n = inout(reg) ROUNDS => _, options(nomem, nostack));
            }
            began.elapsed().as_nanos().max(1) as u64
        };
        // The others were interrupted
        let ns = (0..5).map(|_| once()).min()?;
        Some((ROUNDS * 100 * 1000 / ns) as u32)
    }
    #[cfg(not(target_arch = "aarch64"))]
    None
}

const ARM_CLOCK: u32 = 3;

fn most_mhz() -> u32 {
    firmware([0x0003_0004, ARM_CLOCK, 0]).map_or(0, |v| v[1] / 1_000_000)
}

/// Lets the processor run at its full clock and reports what came of it.
pub fn full_clock() {
    if !on_device() {
        return;
    }
    let policies: Vec<_> = fs::read_dir("/sys/devices/system/cpu/cpufreq").into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.join("scaling_governor").exists()).collect();
    for p in &policies {
        let get = |f: &str| first_line(&p.join(f).to_string_lossy());
        let before = [get("scaling_governor"), get("scaling_max_freq"), get("scaling_cur_freq")];
        let _ = fs::write(p.join("scaling_max_freq"), get("cpuinfo_max_freq"));
        let _ = fs::write(p.join("scaling_governor"), "performance");
        log!("clock: {before:?} before, {:?} now", [get("scaling_governor"), get("scaling_max_freq"), get("scaling_cur_freq")]);
    }
    std::thread::sleep(std::time::Duration::from_millis(20));
    let most = most_mhz();
    let mut runs = clock_mhz().unwrap_or(0);
    log!("clock: {runs} MHz measured, {most} MHz possible, {} steered by the kernel, status {:#x}", policies.len(), throttle_bits());
    if runs * 10 < most * 9 && !throttled() {
        // The kernel does not do it, so the firmware is asked directly
        let answer = firmware([0x0003_8002, ARM_CLOCK, most * 1_000_000]);
        std::thread::sleep(std::time::Duration::from_millis(20));
        runs = clock_mhz().unwrap_or(0);
        log!("clock: {runs} MHz after asking the firmware ({answer:?})");
    }
}

/// The wired network connection: MAC address, name, speed in Mbit/s.
pub fn network_card() -> (String, String, i32) {
    let names = fs::read_dir("/sys/class/net").into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned());
    let mut names: Vec<_> = names.filter(|n| n != "lo" && fs::metadata(format!("/sys/class/net/{n}/device")).is_ok()).collect();
    names.sort();
    let name = names.first().cloned().unwrap_or_else(|| "lo".into());
    let get = |f: &str| first_line(&format!("/sys/class/net/{name}/{f}"));
    (Some(get("address")).filter(|a| a.len() == 17).unwrap_or_else(|| "02:00:00:00:00:00".into()), name.clone(), get("speed").parse().unwrap_or(0))
}

/// The start script knows no server for names. A router at home answers them.
pub fn use_router_for_names() {
    if !on_device() || fs::metadata("/etc/resolv.conf").is_ok() {
        return;
    }
    let routes = fs::read_to_string("/proc/net/route").unwrap_or_default();
    let router = routes.lines().skip(1).find_map(|l| {
        let mut f = l.split_whitespace().skip(1);
        let (to, via) = (f.next()?, f.next()?);
        (to == "00000000" && via != "00000000").then(|| u32::from_str_radix(via, 16).ok())?
    });
    if let Some(r) = router {
        let _ = fs::write("/etc/resolv.conf", format!("nameserver {}\n", std::net::Ipv4Addr::from(r.to_ne_bytes())));
    }
}

fn mtu_request(name: &str, request: libc::c_ulong, mtu: i32) -> Option<i32> {
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        let mut r: libc::ifreq = std::mem::zeroed();
        for (d, s) in r.ifr_name.iter_mut().zip(name.bytes().take(15)) {
            *d = s as libc::c_char;
        }
        r.ifr_ifru.ifru_mtu = mtu;
        let ok = libc::ioctl(fd, request as _, &mut r) >= 0;
        libc::close(fd);
        ok.then(|| r.ifr_ifru.ifru_mtu)
    }
}

/// Lets the network card take the largest packets it can, and returns their size.
pub fn raise_mtu(large: bool) -> u16 {
    if let Some(mtu) = std::env::var("ROONA_MTU").ok().and_then(|m| m.parse().ok()) {
        return mtu;
    }
    let name = network_card().1;
    if on_device() && large {
        for mtu in [9000, 4000, 2000] {
            if mtu_request(&name, 0x8922, mtu).is_some() {
                break;
            }
        }
    }
    mtu_request(&name, 0x8921, 0).unwrap_or(1500).clamp(576, 9000) as u16
}

/// Linux `struct ethtool_coalesce` ABI (`include/uapi/linux/ethtool.h`).
#[repr(C)]
#[derive(Clone, Copy)]
struct EthtoolCoalesce {
    cmd: u32,
    rx_coalesce_usecs: u32,
    rx_max_coalesced_frames: u32,
    rx_coalesce_usecs_irq: u32,
    rx_max_coalesced_frames_irq: u32,
    tx_coalesce_usecs: u32,
    tx_max_coalesced_frames: u32,
    tx_coalesce_usecs_irq: u32,
    tx_max_coalesced_frames_irq: u32,
    stats_block_coalesce_usecs: u32,
    use_adaptive_rx_coalesce: u32,
    use_adaptive_tx_coalesce: u32,
    rest: [u32; 11],
}

static ORIGINAL_COALESCE: std::sync::Mutex<Option<EthtoolCoalesce>> = std::sync::Mutex::new(None);

fn ethtool_coalesce_ioctl(name: &str, coal: &mut EthtoolCoalesce) -> bool {
    const SIOCETHTOOL: libc::c_ulong = 0x8946;
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return false;
        }
        let mut r: libc::ifreq = std::mem::zeroed();
        for (d, s) in r.ifr_name.iter_mut().zip(name.bytes().take(15)) {
            *d = s as libc::c_char;
        }
        r.ifr_ifru.ifru_data = (coal as *mut EthtoolCoalesce).cast();
        let ok = libc::ioctl(fd, SIOCETHTOOL as _, &mut r) >= 0;
        libc::close(fd);
        ok
    }
}

/// Configures the wired Ethernet NIC for true 1-packet-per-IRQ immediate wake (`rx_max_coalesced_frames = 1`,
/// `rx_coalesce_usecs = 0`, adaptive coalescing off) when micro-packet Cycle Time mode is active,
/// and restores the driver's original coalescing profile when disabled.
pub fn set_rx_immediate(immediate: bool) {
    const ETHTOOL_GCOALESCE: u32 = 0x0000_000e;
    const ETHTOOL_SCOALESCE: u32 = 0x0000_000f;
    if !on_device() {
        return;
    }
    let name = network_card().1;
    if name.is_empty() {
        return;
    }
    let mut saved = crate::locked(&ORIGINAL_COALESCE);
    if immediate {
        let mut coal: EthtoolCoalesce = unsafe { std::mem::zeroed() };
        coal.cmd = ETHTOOL_GCOALESCE;
        if !ethtool_coalesce_ioctl(&name, &mut coal) {
            return;
        }
        if saved.is_none() {
            *saved = Some(coal);
        }
        coal.cmd = ETHTOOL_SCOALESCE;
        coal.use_adaptive_rx_coalesce = 0;
        coal.rx_coalesce_usecs = 0;
        coal.rx_max_coalesced_frames = 1;
        if ethtool_coalesce_ioctl(&name, &mut coal) {
            log!("eth({name}): 1-packet-per-IRQ enabled (micro-packet Cycle Time mode)");
        }
    } else if let Some(mut orig) = saved.take() {
        orig.cmd = ETHTOOL_SCOALESCE;
        if ethtool_coalesce_ioctl(&name, &mut orig) {
            log!("eth({name}): restored default RX interrupt coalescing");
        }
    }
}

/// Sets Linux `SO_BUSY_POLL` (microseconds) on the UDP audio receive socket for low-jitter wakeups.
pub fn set_udp_busy_poll(fd: i32, usecs: i32) {
    const SO_BUSY_POLL: libc::c_int = 46;
    unsafe {
        libc::setsockopt(fd, libc::SOL_SOCKET, SO_BUSY_POLL, (&usecs as *const libc::c_int).cast(), 4);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wifi_chip_is_switched_without_touching_other_lines() {
        let off = "arm_64bit=1\ndtoverlay=disable-wifi\ndtoverlay=disable-bt\n";
        let on = switch_wifi(off, true);
        assert_eq!(on, "arm_64bit=1\n#toverlay=disable-wifi\ndtoverlay=disable-bt\n");
        assert_eq!((switch_wifi(&on, true), switch_wifi(&on, false)), (on.clone(), off.to_string()));
        assert_eq!(switch_wifi(&off.replace('\n', "\r\n"), false), off.replace('\n', "\r\n"));
    }

    #[test]
    fn the_boost_changes_nothing_else_on_the_card() {
        let card = include_str!("../image/config.txt");
        assert!(!is_boosted(card));
        let on = with_boost(card, true);
        assert!(is_boosted(&on));
        assert_eq!(on, format!("arm_boost=1\n{card}"));
        assert_eq!(with_boost(&on, true), on);
        assert_eq!(with_boost(&on, false), card);
        // Edited by hand, on Windows
        assert_eq!(with_boost("kernel=a\r\narm_boost=0\r\n[pi5]\r\nx=1", true), "arm_boost=1\nkernel=a\r\n[pi5]\r\nx=1");
        assert!(!is_boosted("#arm_boost=1\n"));
    }

    #[test]
    fn only_later_boards_can_be_boosted() {
        assert!(can_boost("Raspberry Pi 4 Model B Rev 1.5") && can_boost("Raspberry Pi 4 Model B Rev 1.4"));
        for other in ["Raspberry Pi 4 Model B Rev 1.2", "Raspberry Pi 400 Rev 1.0", "Raspberry Pi 5 Model B Rev 1.0", "computer"] {
            assert!(!can_boost(other), "{other}");
        }
    }

    #[test]
    fn the_time_is_only_taken_from_a_proper_answer() {
        let mut b = [0u8; 48];
        (b[0], b[1]) = (0x24, 1);
        b[24..32].copy_from_slice(&[7; 8]);
        b[40..44].copy_from_slice(&(1_798_000_000u32.wrapping_add(2_208_988_800)).to_be_bytes());
        b[44] = 0x80;
        let took = std::time::Duration::from_millis(200);
        assert_eq!(read_time(&b, &[7; 8], took), Some((1_798_000_000, 600_000_000)));
        assert_eq!(read_time(&b, &[8; 8], took), None);
        b[1] = 0;
        assert_eq!(read_time(&b, &[7; 8], took), None);
    }

    #[test]
    fn the_former_default_name_is_replaced_and_everything_else_kept() {
        let s = parse_settings(r#"{"name":"rooNA","leds_off":true,"transport":{"buffer_ms":2000}}"#);
        assert_eq!((s.name.as_str(), s.leds_off, s.transport.buffer_ms), ("rooNAA", true, 2000));
        assert_eq!(parse_settings(r#"{"name":"rooNA 客廳"}"#).name, "rooNA 客廳");
    }

    #[test]
    fn only_complete_updates_for_this_device_are_accepted() {
        let mut program = b"\x7fELF\x02".to_vec();
        program.resize(100, 0);
        program[18] = MACHINE;
        let pack = |p: &[u8]| [UPDATE_MAGIC, &(p.len() as u32).to_le_bytes(), &crate::wire::crc32(p).to_le_bytes(), p].concat();
        let good = pack(&program);
        assert_eq!(unpack_update(&good), Ok(&program[..]));
        let mut bad = good.clone();
        *bad.last_mut().unwrap() = 1;
        assert!(unpack_update(&bad).is_err() && unpack_update(&good[..60]).is_err() && unpack_update(b"").is_err());
        program[18] = 3;
        assert!(unpack_update(&pack(&program)).is_err());
    }
}

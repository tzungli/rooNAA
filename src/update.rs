//! Finds new versions on GitHub, makes sure that they come from the maker, and installs them. A new
//! version is on trial until it has shown that it works; otherwise the one before it comes back.

use std::cmp::Ordering as Order;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::settings::UpdateMode;
use crate::{https, locked, log, system, wire, App};

const RELEASES: &str = "https://github.com/tzungli/rooNAA/releases";
/// Made by the signing tool (tools/sign) and part of every release.
const DESCRIPTION: &str = "rooNAA-update.txt";
const MOST_FILE: u64 = 64 << 20;

/// The program carries both, so that the signing tool and the version before can read them.
const VERSION_MARK: &str = concat!("ROONAA-VERSION=", env!("CARGO_PKG_VERSION"), ";");
/// Half of a pair. The other half is only on the computer of the maker.
const KEY_MARK: &str = include_str!("../release-key.txt");

const DAY: Duration = Duration::from_secs(24 * 3600);
const HOUR: Duration = Duration::from_secs(3600);
/// Silence before anything happens that nobody has asked for.
const QUIET: Duration = Duration::from_secs(15 * 60);
/// The same while something is paused, whose place would be lost.
const QUIET_PAUSED: Duration = Duration::from_secs(3 * 3600);

/// For tests on a computer. A device never looks at these.
fn test_value(name: &str) -> Option<String> {
    if system::on_device() { None } else { std::env::var(name).ok() }
}

/// For tests on a computer, where nobody waits for a quarter of an hour.
fn wait(d: Duration) -> Duration {
    test_value("ROONA_UPDATE_HASTE").and_then(|n| n.parse::<u32>().ok()).map_or(d, |n| d / n.max(1))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(u32, u32, u32);

impl Version {
    fn parse(text: &str) -> Option<Self> {
        let mut n = text.split('.').map(|p| p.bytes().all(|b| b.is_ascii_digit()).then(|| p.parse().ok()).flatten());
        let v = Self(n.next()??, n.next()??, n.next()??);
        (n.next().is_none() && v.to_string() == text).then_some(v)
    }

    fn own() -> Self {
        Self::parse(crate::VERSION).expect("three numbers")
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

impl Serialize for Version {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'a> Deserialize<'a> for Version {
    fn deserialize<D: serde::Deserializer<'a>>(d: D) -> Result<Self, D::Error> {
        Self::parse(&String::deserialize(d)?).ok_or_else(|| serde::de::Error::custom("version"))
    }
}

fn hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let mut b = [0; N];
    if text.len() != 2 * N || !text.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    for (i, b) in b.iter_mut().enumerate() {
        *b = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(b)
}

/// What stands between `ROONAA-...=` and `;` at any place of a program.
fn marks<'a>(program: &'a [u8], name: &'a str) -> impl Iterator<Item = &'a str> {
    let name = name.as_bytes();
    program.windows(name.len()).enumerate().filter(move |w| w.1 == name).filter_map(move |(at, _)| {
        let rest = &program[at + name.len()..];
        std::str::from_utf8(&rest[..rest.iter().take(80).position(|b| *b == b';')?]).ok()
    })
}

/// `None` for versions before this feature.
fn version_in(program: &[u8]) -> Option<Version> {
    marks(program, "ROONAA-VERSION=").find_map(Version::parse)
}

fn key() -> Option<[u8; 32]> {
    let own = test_value("ROONA_UPDATE_KEY").unwrap_or_else(|| KEY_MARK.into());
    let key = marks(own.as_bytes(), "ROONAA-KEY=").find_map(hex);
    key
}

/// The newest version, as its maker has signed it.
#[derive(Debug, Clone, PartialEq)]
struct Release {
    version: Version,
    size: u64,
    sha256: [u8; 32],
}

/// Nothing of the text counts before the signature is right.
fn read_release(text: &[u8], key: &[u8]) -> Option<Release> {
    let text = std::str::from_utf8(text).ok()?;
    let (signed, signature) = text.split_once("signature ")?;
    let signature: [u8; 64] = hex(signature.strip_suffix('\n')?)?;
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key).verify(signed.as_bytes(), &signature).ok()?;
    let mut lines = signed.lines();
    if lines.next()? != "ROONAA-RELEASE-1" {
        return None;
    }
    let mut part = |name: &str| lines.next()?.strip_prefix(name)?.strip_prefix(' ');
    let r = Release { version: Version::parse(part("version")?)?, size: part("size")?.parse().ok()?, sha256: hex(part("sha256")?)? };
    (r.size <= MOST_FILE).then_some(r)
}

/// What the card says about a version that has not shown yet that it works.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Trial {
    version: Version,
    starts: u8,
    /// Whether the version before it is kept on the card. Otherwise it is the one of the card image.
    kept: bool,
    reverting: bool,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
struct Record {
    trial: Option<Trial>,
    /// Did not work, and was taken back.
    failed: Option<Version>,
    /// Not installed by itself, nor is any version before it: it did not work, or it was replaced by hand.
    skip: Option<Version>,
}

fn load_record() -> Record {
    system::load_update_record().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

impl Record {
    fn bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("only numbers and texts")
    }

    fn save(&self) -> std::io::Result<()> {
        system::save_update_record(&self.bytes())
    }

    fn after_failure(version: Version, before: &Record) -> Self {
        Self { trial: None, failed: Some(version), skip: before.skip.max(Some(version)) }
    }
}

#[derive(Debug, PartialEq)]
enum Step {
    Nothing,
    /// The version on trial starts once more.
    Count,
    /// It does not work: back to the one before.
    Revert,
    /// The one before is running again.
    Failed,
    /// The power was cut before the new version was in its place.
    NeverInstalled,
}

const MOST_STARTS: u8 = 3;

/// `fallback`: the start script runs the program of the card image although there is another one, because
/// that one stopped three times.
fn decide(trial: Option<&Trial>, own: Version, fallback: bool) -> Step {
    match trial {
        None => Step::Nothing,
        Some(t) if t.version != own && fallback => Step::Revert,
        Some(t) if t.version == own && (t.reverting || t.starts >= MOST_STARTS) => Step::Revert,
        Some(t) if t.version == own => Step::Count,
        Some(t) if t.reverting => Step::Failed,
        Some(_) => Step::NeverInstalled,
    }
}

/// Before anything else that could go wrong in a new version.
pub fn settle() {
    let mut record = load_record();
    let Some(t) = record.trial.clone() else { return };
    let saved = match decide(Some(&t), Version::own(), system::is_fallback()) {
        Step::Nothing => return,
        Step::Count => {
            log!("update: version {} is on trial, start {}", t.version, t.starts + 1);
            record.trial = Some(Trial { starts: t.starts + 1, ..t });
            record.save()
        }
        Step::Revert => return revert(record),
        Step::Failed => {
            log!("update: version {} did not work, back to {}", t.version, crate::VERSION);
            Record::after_failure(t.version, &record).save()
        }
        Step::NeverInstalled => {
            log!("update: version {} was not installed completely", t.version);
            record.trial = None;
            record.save().and_then(|()| system::forget_old_program())
        }
    };
    if let Err(e) = saved {
        log!("update: card: {e}");
    }
}

/// Does not return on a device, unless the card cannot be written. Then a restart would change nothing.
fn revert(mut record: Record) {
    let Some(t) = record.trial.as_mut() else { return };
    log!("update: version {} does not work, going back", t.version);
    t.reverting = true;
    let kept = t.kept;
    match record.save().and_then(|()| system::take_back_program(kept)) {
        Ok(()) => system::restart(false),
        Err(e) => log!("update: card: {e}"),
    }
}

/// `roona --check`: a new version shows, before it is installed, that this device can run it. It uses the
/// parts that depend on the processor: 0.5.0 only stopped when it unpacked or decrypted something.
pub fn self_check() -> bool {
    let sample: Vec<u8> = (0..200_000u32).map(|i| (i.wrapping_mul(i) >> 7) as u8).collect();
    let mut packed = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let packed = packed.write_all(&sample).and_then(|()| packed.finish()).unwrap_or_default();
    let mut back = Vec::new();
    let gzip = flate2::read::GzDecoder::new(&packed[..]).read_to_end(&mut back).is_ok() && wire::crc32(&back) == wire::crc32(&sample);
    let picture = image::load_from_memory(include_bytes!("../assets/icon-screen.png")).is_ok();
    let settings = serde_json::to_string(&crate::settings::Settings::default()).is_ok_and(|s| serde_json::from_str::<crate::settings::Settings>(&s).is_ok());
    let ok = gzip && picture && settings && ciphers(&sample) && https::is_ready();
    if ok {
        println!("{VERSION_MARK}");
    }
    ok
}

fn ciphers(sample: &[u8]) -> bool {
    use ring::{aead, digest, signature};
    let sealed = [&aead::AES_128_GCM, &aead::AES_256_GCM, &aead::CHACHA20_POLY1305].iter().all(|a| {
        let Ok(k) = aead::UnboundKey::new(a, &sample[..a.key_len()]) else { return false };
        let (k, nonce) = (aead::LessSafeKey::new(k), || aead::Nonce::assume_unique_for_key([7; 12]));
        let mut data = sample.to_vec();
        k.seal_in_place_append_tag(nonce(), aead::Aad::empty(), &mut data).is_ok() && k.open_in_place(nonce(), aead::Aad::empty(), &mut data).is_ok_and(|d| *d == *sample)
    });
    let sum = digest::digest(&digest::SHA256, b"abc");
    // The answer does not matter, only that there is one
    let _ = signature::UnparsedPublicKey::new(&signature::ED25519, [9; 32]).verify(sample, &[1; 64]);
    sealed && sum.as_ref()[..4] == [0xBA, 0x78, 0x16, 0xBF]
}

/// Lets a new version check itself on this device.
fn try_out(program: &[u8], version: Version) -> Result<(), &'static str> {
    let path = system::scratch_dir().join("roona.next");
    let run = || -> std::io::Result<bool> {
        std::fs::write(&path, program)?;
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
        let mut child = loop {
            let c = std::process::Command::new(&path).arg("--check").env_clear().stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).spawn();
            match c {
                // Something else was started while the file was written and still holds it
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => std::thread::sleep(Duration::from_millis(50)),
                c => break c?,
            }
        };
        let until = Instant::now() + Duration::from_secs(30);
        let end = loop {
            if let Some(s) = child.try_wait()? {
                break s;
            }
            if Instant::now() > until {
                let _ = child.kill();
                break child.wait()?;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let mut said = String::new();
        child.stdout.take().expect("piped").take(1000).read_to_string(&mut said)?;
        log!("update: the check of version {version} ended with {end}");
        Ok(end.success() && marks(said.as_bytes(), "ROONAA-VERSION=").find_map(Version::parse) == Some(version))
    };
    let r = run();
    let _ = std::fs::remove_file(&path);
    match r {
        Ok(true) => Ok(()),
        Ok(false) => Err("does_not_run"),
        Err(e) => {
            log!("update: the new version cannot be checked: {e}");
            Err("does_not_run")
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Phase {
    Idle,
    Checking,
    Downloading,
    Installing,
    /// Everything is on the card, but something plays.
    Waiting,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Ask {
    Check,
    Install,
}

struct Inner {
    phase: Phase,
    ask: Option<Ask>,
    newest: Option<Release>,
    progress: f32,
    checked: Option<Instant>,
    error: Option<&'static str>,
    failed: Option<Version>,
    on_trial: bool,
}

pub struct Update {
    inner: Mutex<Inner>,
    wake: Condvar,
    /// One installation at a time.
    installing: AtomicBool,
}

impl Default for Update {
    fn default() -> Self {
        let r = load_record();
        let inner = Inner { phase: Phase::Idle, ask: None, newest: None, progress: 0.0, checked: None, error: None, failed: r.failed, on_trial: r.trial.is_some() };
        Self { inner: Mutex::new(inner), wake: Condvar::new(), installing: AtomicBool::new(false) }
    }
}

impl Update {
    pub fn status(&self) -> Value {
        let i = locked(&self.inner);
        json!({
            "phase": i.phase, "progress": i.progress, "available": i.newest.as_ref().map(|r| r.version), "error": i.error,
            "checked_s": i.checked.map(|t| t.elapsed().as_secs()), "failed": i.failed, "possible": key().is_some(),
        })
    }

    fn set(&self, f: impl FnOnce(&mut Inner)) {
        f(&mut locked(&self.inner));
    }

    fn ask(&self, what: Ask) -> Result<Value, String> {
        let mut i = locked(&self.inner);
        if key().is_none() {
            return Err("no_key".into());
        }
        if i.phase == Phase::Idle {
            (i.ask, i.error) = (Some(what), None);
            // Shown at once
            i.phase = if what == Ask::Check { Phase::Checking } else { Phase::Downloading };
            i.progress = 0.0;
            self.wake.notify_all();
        }
        Ok(json!({ "ok": true }))
    }
}

impl App {
    /// `true` while something is heard or about to be.
    fn is_sounding(&self) -> bool {
        self.speed_test.progress() != Value::Null || locked(&self.stream).as_ref().is_some_and(|a| matches!(a.stream.state(), wire::State::Buffering | wire::State::Playing))
    }

    fn is_paused(&self) -> bool {
        locked(&self.stream).as_ref().is_some_and(|a| a.stream.state() == wire::State::Paused)
    }

    pub fn update_check(&self) -> Result<Value, String> {
        self.update.ask(Ask::Check)
    }

    pub fn update_install(&self) -> Result<Value, String> {
        if self.is_sounding() {
            return Err("playing".into());
        }
        if locked(&self.update.inner).newest.is_none() {
            return Err("nothing".into());
        }
        self.update.ask(Ask::Install)
    }

    /// Puts a version in place, for the next start. By hand it may also be an older one.
    pub fn place_version(&self, program: &[u8], by_hand: bool) -> Result<(), String> {
        if self.update.installing.swap(true, Ordering::SeqCst) {
            return Err("busy".into());
        }
        let r = place(program, by_hand);
        self.update.installing.store(false, Ordering::SeqCst);
        r
    }

    /// The program that came with the card image.
    pub fn place_original(&self) -> Result<(), String> {
        let record = Record { skip: Some(Version::own()), ..Record::default() };
        system::place_program(None, &record.bytes()).and_then(|()| system::forget_old_program()).map_err(|e| format!("card: {e}"))
    }
}

fn place(program: &[u8], by_hand: bool) -> Result<(), String> {
    let version = version_in(program);
    if let Some(v) = version {
        try_out(program, v)?;
    }
    let mut record = Record { trial: None, failed: None, skip: load_record().skip };
    if by_hand && version < Some(Version::own()) {
        record.skip = record.skip.max(Some(Version::own()));
    }
    // Versions before this feature do not know a trial
    if let Some(version) = version {
        match system::keep_old_program(program.len() as u64) {
            Ok(kept) => record.trial = Some(Trial { version, starts: 0, kept, reverting: false }),
            // As it always was with a file from hand
            Err(e) if by_hand => log!("update: installed without keeping the version before: {e}"),
            Err(e) => {
                log!("update: {e}");
                return Err("room".into());
            }
        }
    }
    system::place_program(Some(program), &record.bytes()).map_err(|e| format!("card: {e}"))?;
    log!("update: {} was installed", version.map_or("an older version".into(), |v| format!("version {v}")));
    Ok(())
}

fn releases() -> String {
    test_value("ROONA_UPDATE_URL").unwrap_or_else(|| RELEASES.into())
}

fn is_github(host: &str) -> bool {
    host == "github.com" || host.ends_with(".githubusercontent.com")
}

/// `None` if there is nothing newer.
fn look(key: &[u8]) -> Result<Option<Release>, &'static str> {
    if !system::set_clock() {
        return Err("clock");
    }
    let mut text = Vec::new();
    let answer = https::open(&format!("{}/latest/download/{DESCRIPTION}", releases()), is_github).and_then(|(_, r)| r.take(4096).read_to_end(&mut text));
    if let Err(e) = answer {
        log!("update: {e}");
        // Also while there is no release yet
        return Err(if e.kind() == std::io::ErrorKind::NotFound && e.to_string().contains("404") { "no_release" } else { "network" });
    }
    let r = read_release(&text, key).ok_or("signature")?;
    Ok((r.version.cmp(&Version::own()) == Order::Greater).then_some(r))
}

fn download(app: &App, r: &Release) -> Result<Vec<u8>, &'static str> {
    let lost = |e: std::io::Error| {
        log!("update: {e}");
        "network"
    };
    let v = r.version;
    let (length, mut from) = https::open(&format!("{}/download/v{v}/rooNAA-{v}.roona", releases()), is_github).map_err(lost)?;
    if length != r.size {
        return Err("signature");
    }
    let mut file = Vec::with_capacity(r.size as usize);
    let mut part = vec![0; 64 << 10];
    let until = Instant::now() + Duration::from_secs(30 * 60);
    loop {
        let n = from.read(&mut part).map_err(lost)?;
        if n == 0 {
            break;
        }
        if file.len() + n > r.size as usize || Instant::now() > until {
            return Err("network");
        }
        file.extend_from_slice(&part[..n]);
        app.update.set(|i| i.progress = file.len() as f32 / r.size as f32);
        if app.is_sounding() {
            return Err("interrupted");
        }
    }
    if ring::digest::digest(&ring::digest::SHA256, &file).as_ref() != r.sha256 {
        return Err("signature");
    }
    Ok(file)
}

fn fetch_and_place(app: &App, r: &Release) -> Result<(), String> {
    log!("update: version {} is being downloaded", r.version);
    app.update.set(|i| (i.phase, i.progress, i.error) = (Phase::Downloading, 0.0, None));
    let file = download(app, r)?;
    app.update.set(|i| i.phase = Phase::Installing);
    let program = system::unpack_update(&file)?;
    if version_in(program) != Some(r.version) {
        return Err("signature".into());
    }
    app.place_version(program, false)
}

/// Whether the page of this device answers, which needs most of the program.
fn page_answers(port: u16) -> bool {
    let ask = || -> std::io::Result<bool> {
        let mut s = std::net::TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(5))?;
        s.set_read_timeout(Some(Duration::from_secs(10)))?;
        s.write_all(b"GET /api/status HTTP/1.1\r\nHost: localhost\r\n\r\n")?;
        let mut b = [0; 15];
        s.read_exact(&mut b)?;
        Ok(&b == b"HTTP/1.1 200 OK")
    };
    ask().unwrap_or(false)
}

/// Ends the trial of this version, one way or the other.
fn judge(app: &App, web_port: u16) {
    let up = Duration::from_micros(crate::now_us());
    if up < wait(Duration::from_secs(60)) {
        return;
    }
    let record = load_record();
    if page_answers(web_port) {
        let Some(t) = &record.trial else { return app.update.set(|i| i.on_trial = false) };
        log!("update: version {} works", t.version);
        if let Err(e) = (Record { trial: None, failed: None, ..record }).save().and_then(|()| system::forget_old_program()) {
            log!("update: card: {e}");
        }
        app.update.set(|i| i.on_trial = false);
    } else if up > wait(Duration::from_secs(180)) {
        revert(record);
        app.update.set(|i| i.on_trial = false);
    }
}

pub fn run(app: Arc<App>, web_port: u16) {
    system::stay_behind();
    let u = &app.update;
    // Not all devices at the same moment
    let spread = |d: Duration| wait(d + d.mul_f64((crate::control::random() % 1000) as f64 / 4000.0));
    let mut next_check = Instant::now() + spread(Duration::from_secs(180));
    let (mut quiet_since, mut misses) = (Instant::now(), 0);
    // Not again and again if it does not work
    let mut may_install = true;
    loop {
        let (ask, on_trial) = {
            let i = locked(&u.inner);
            let pause = wait(Duration::from_secs(if i.on_trial { 5 } else { 30 }));
            let mut i = u.wake.wait_timeout_while(i, pause, |i| i.ask.is_none()).unwrap_or_else(|e| e.into_inner()).0;
            (i.ask.take(), i.on_trial)
        };
        if on_trial {
            judge(&app, web_port);
        }
        if app.is_sounding() {
            quiet_since = Instant::now();
        }
        let mode = locked(&app.settings).update;
        let quiet = quiet_since.elapsed();
        let Some(key) = key() else { continue };
        if ask == Some(Ask::Check) || mode != UpdateMode::Off && Instant::now() >= next_check && !app.is_sounding() {
            u.set(|i| i.phase = Phase::Checking);
            let r = look(&key);
            misses = if matches!(r, Err("clock" | "network")) { misses + 1 } else { 0 };
            next_check = Instant::now() + spread(match misses { 1 => HOUR, 2 => 4 * HOUR, _ => DAY });
            may_install = true;
            u.set(|i| {
                i.phase = Phase::Idle;
                match r {
                    Ok(newest) => {
                        if let Some(n) = newest.as_ref().filter(|n| Some(*n) != i.newest.as_ref()) {
                            log!("update: version {} is available", n.version);
                        }
                        (i.newest, i.error, i.checked) = (newest, None, Some(Instant::now()));
                    }
                    Err(e) => i.error = Some(e),
                }
            });
        }
        let newest = locked(&u.inner).newest.clone();
        let by_itself = mode == UpdateMode::Auto && may_install && !on_trial && quiet >= wait(if app.is_paused() { QUIET_PAUSED } else { QUIET });
        let wanted = newest.filter(|n| ask == Some(Ask::Install) || by_itself && Some(n.version) > load_record().skip);
        let Some(release) = wanted else {
            if ask == Some(Ask::Install) {
                u.set(|i| i.phase = Phase::Idle);
            }
            continue;
        };
        match fetch_and_place(&app, &release) {
            Ok(()) => {
                while app.is_sounding() {
                    u.set(|i| i.phase = Phase::Waiting);
                    std::thread::sleep(wait(Duration::from_secs(20)));
                }
                app.spotify_leave();
                system::restart(false);
                // Only on a computer
                u.set(|i| (i.phase, i.newest) = (Phase::Idle, None));
            }
            Err(e) => {
                log!("update: version {} was not installed: {e}", release.version);
                // Playback came first: it is tried again after the next silence
                may_install = e == "interrupted";
                quiet_since = Instant::now();
                let known = ["network", "signature", "interrupted", "does_not_run", "room", "busy"];
                u.set(|i| (i.phase, i.error) = (Phase::Idle, Some(known.into_iter().find(|k| *k == e).unwrap_or("card"))));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{Ed25519KeyPair, KeyPair};

    fn v(t: &str) -> Version {
        Version::parse(t).unwrap()
    }

    #[test]
    fn versions_are_compared_as_numbers() {
        assert!(v("0.10.0") > v("0.9.9") && v("1.0.0") > v("0.99.0"));
        for bad in ["", "1.2", "1.2.3.4", "1.2.x", "01.2.3", "+1.2.3", "1.2.3 ", "99999999999.0.0"] {
            assert_eq!(Version::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn only_what_the_maker_signed_counts() {
        let pair = Ed25519KeyPair::from_seed_unchecked(&[5; 32]).unwrap();
        let key = pair.public_key().as_ref();
        let sum = "ab".repeat(32);
        let sign = |text: &str| format!("{text}signature {}\n", pair.sign(text.as_bytes()).as_ref().iter().map(|b| format!("{b:02x}")).collect::<String>());
        let good = sign(&format!("ROONAA-RELEASE-1\nversion 0.6.0\nsize 1000\nsha256 {sum}\n"));
        assert_eq!(read_release(good.as_bytes(), key), Some(Release { version: v("0.6.0"), size: 1000, sha256: [0xAB; 32] }));
        let other = Ed25519KeyPair::from_seed_unchecked(&[6; 32]).unwrap();
        assert_eq!(read_release(good.as_bytes(), other.public_key().as_ref()), None);
        for (from, to) in [("0.6.0", "0.7.0"), ("1000", "1001"), ("sha256 ab", "sha256 ac"), ("signature ", "signature 0"), ("signature ", "x signature ")] {
            assert_eq!(read_release(good.replacen(from, to, 1).as_bytes(), key), None, "{to}");
        }
        for n in 0..good.len() {
            assert_eq!(read_release(&good.as_bytes()[..n], key), None);
        }
        assert_eq!(read_release(sign(&format!("ROONAA-RELEASE-1\nversion 0.6.0\nsize 99999999999\nsha256 {sum}\n")).as_bytes(), key), None);
        assert_eq!(read_release(sign("something else\n").as_bytes(), key), None);
    }

    #[test]
    fn the_version_is_found_in_the_program() {
        let p = [b"..ROONAA-VERSION=\0..ROONAA-VERSION={};", VERSION_MARK.as_bytes(), b"\0"].concat();
        assert_eq!(version_in(&p), Some(Version::own()));
        assert_eq!(version_in(b"ROONAA-VERSION="), None);
        assert!(self_check());
    }

    #[test]
    fn a_version_that_does_not_work_goes_back() {
        let t = |starts, reverting| Trial { version: v("0.6.0"), starts, kept: true, reverting };
        let (new, old) = (v("0.6.0"), v("0.5.9"));
        assert_eq!(decide(None, new, false), Step::Nothing);
        assert_eq!(decide(Some(&t(0, false)), new, false), Step::Count);
        assert_eq!(decide(Some(&t(3, false)), new, false), Step::Revert);
        // The start script gave up and runs the program of the card image
        assert_eq!(decide(Some(&t(3, false)), old, true), Step::Revert);
        // The power was cut on the way back
        assert_eq!(decide(Some(&t(3, true)), new, false), Step::Revert);
        assert_eq!(decide(Some(&t(3, true)), old, false), Step::Failed);
        assert_eq!(decide(Some(&t(0, false)), old, false), Step::NeverInstalled);
        let r = Record::after_failure(new, &Record::default());
        assert!(r.skip >= Some(new) && r.skip < Some(v("0.6.1")));
        assert_eq!(serde_json::from_slice::<Record>(&r.bytes()).unwrap(), r);
    }

    #[test]
    fn only_github_is_asked() {
        assert!(is_github("github.com") && is_github("release-assets.githubusercontent.com"));
        assert!(!is_github("evilgithub.com") && !is_github("githubusercontent.com.evil.example") && !is_github("127.0.0.1"));
    }

    /// Needs the internet: `cargo test real -- --ignored`
    #[test]
    #[ignore]
    fn a_real_release_is_fetched_from_github() {
        let mut b = Vec::new();
        let (n, r) = https::open("https://github.com/cli/cli/releases/download/v2.40.0/gh_2.40.0_checksums.txt", is_github).unwrap();
        r.take(1 << 20).read_to_end(&mut b).unwrap();
        assert!(n > 500 && b.len() as u64 == n);
        let e = https::open("https://github.com/cli/cli/releases/latest/download/nothing.txt", is_github).err().unwrap();
        assert!(e.to_string().contains("404"), "{e}");
    }
}

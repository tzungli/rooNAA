//! Spotify Connect with Spotify's own program Soloist. The person downloads it and gives it to this
//! device on the web page; it is not part of rooNAA. Soloist plays to `pulse.rs` like to any sound
//! system. Everything after that, volume and upsampling, works on what it has put out. While this is
//! switched off, nothing of it is in memory.

pub mod program;
mod pulse;
mod ws;

use std::io::{BufRead, BufReader, Read};
use std::os::unix::net::UnixListener;
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use self::program::{Info, Place};
use self::pulse::{Activity, Sink};
use self::ws::WebSocket;
use crate::now::{clean, Art, Heard, Phase, Song};
use crate::remote::Action;
use crate::settings::{Normalization, Settings, SpotifySettings, VolumeMode};
use crate::{dlna, locked, log, system, App};

const TICK: Duration = Duration::from_millis(10);
/// How long nothing plays before Soloist is started again for a new account.
const IDLE: Duration = Duration::from_secs(30);
/// A new connection to the account is saved after this, when Soloist has written all of it.
const SETTLE: Duration = Duration::from_secs(8);
/// Later changes are only saved this often, to spare the card. They are also saved when it ends.
const SAVE_AGAIN: Duration = Duration::from_secs(24 * 3600);
/// Playback without any audio for this long has got stuck.
const STUCK: Duration = Duration::from_millis(2500);
/// A volume that appears this soon after the first start did not come from a person.
const TOO_SOON: Duration = Duration::from_millis(1500);
const JUMP: u8 = 15;

#[derive(Debug, Clone, Default)]
struct Remote {
    logged_in: bool,
    active: bool,
    status: String,
    volume: Option<u8>,
    item: Value,
    tier: String,
    bits: Option<u64>,
    /// Milliseconds, when that was, and how fast it moves.
    position: (f64, Option<Instant>, f64),
    /// "available_actions", if Soloist tells them.
    possible: Option<Vec<String>>,
}

impl Remote {
    fn position_ms(&self) -> f64 {
        let (ms, at, speed) = self.position;
        ms + at.map_or(0.0, |a| a.elapsed().as_secs_f64() * 1000.0 * speed)
    }

    fn set_position(&mut self, p: &Value) {
        let Some(ms) = p["position_ms"].as_f64() else { return };
        // The message may have been on its way for a moment. Both programs use the same clock
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64() * 1000.0;
        let age = p["timestamp_ms"].as_f64().map(|t| now - t).filter(|a| (0.0..5000.0).contains(a)).unwrap_or(0.0);
        let at = Instant::now().checked_sub(Duration::from_secs_f64(age / 1000.0)).unwrap_or_else(Instant::now);
        self.position = (ms, Some(at), p["speed"].as_f64().unwrap_or(0.0));
    }

    fn is_actively_playing(&self) -> bool {
        self.active && self.status == "playing"
    }

    fn is_active_playback(&self) -> bool {
        self.active && matches!(self.status.as_str(), "playing" | "buffering")
    }

    fn actions(&self) -> Vec<Action> {
        let on = match self.status.as_str() {
            _ if !self.active || self.item["uri"].as_str().unwrap_or("").is_empty() => return Vec::new(),
            "playing" | "buffering" => Action::Pause,
            "paused" => Action::Play,
            _ => return Vec::new(),
        };
        let can = |name: &str| self.possible.as_ref().is_none_or(|p| p.iter().any(|a| a == name));
        // Playing and pausing always work. The list may be from before the last change of the two
        [(Action::Previous, can("skip_prev")), (on, true), (Action::Next, can("skip_next"))].into_iter().filter(|a| a.1).map(|a| a.0).collect()
    }

    /// Returns `true` if the track is another one.
    fn hear(&mut self, m: &Value) -> bool {
        let before = self.item["uri"].clone();
        let get = |k: &str| m[k].as_str().map(String::from);
        match m["type"].as_str().unwrap_or("") {
            "auth_state" => {
                self.logged_in = m["logged_in"].as_bool().unwrap_or(false);
                self.active = m["is_active"].as_bool().unwrap_or(false);
                if !self.logged_in {
                    *self = Self { volume: self.volume, ..Self::default() };
                }
            }
            "device_changed" => self.active = m["is_active"].as_bool().unwrap_or(self.active),
            "playback_state" => {
                self.logged_in = true;
                self.active = m["is_active"].as_bool().unwrap_or(self.active);
                self.status = get("status").unwrap_or_default();
                self.item = m["item"].clone();
                self.possible = m["available_actions"].as_object().map(|a| a.keys().cloned().collect());
                self.tier = m["audio_quality"]["tier"].as_str().unwrap_or("").into();
                self.bits = m["audio_quality"]["source_bit_depth"].as_u64();
                self.set_position(&m["position"]);
                self.hear_volume(m);
            }
            "track_changed" => self.item = m["item"].clone(),
            "playback_changed" => self.status = get("status").unwrap_or_default(),
            "position_sync" => self.set_position(&m["position"]),
            "volume_changed" => self.hear_volume(m),
            _ => {}
        }
        before != self.item["uri"]
    }

    fn hear_volume(&mut self, m: &Value) {
        if let Some(v) = m["volume"].as_f64() {
            self.volume = Some(v.round().clamp(0.0, 100.0) as u8);
        }
    }
}

/// Only pictures from Spotify itself.
fn is_cover_address(url: &str) -> bool {
    let host = url.strip_prefix("https://").and_then(|r| r.split(['/', '?', '#']).next()).unwrap_or("");
    [".scdn.co", ".spotifycdn.com"].iter().any(|end| host.ends_with(end)) && host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

fn cover_of(entity: &Value) -> Option<String> {
    let all = entity["decorations"]["visual_identity"]["cover"].as_array()?;
    let rank = |c: &&Value| ["small", "default", "large", "xlarge"].iter().position(|s| c["size"] == *s).map_or(0, |i| i + 1);
    all.iter().filter(|c| c["url"].as_str().is_some_and(is_cover_address)).max_by_key(rank)?["url"].as_str().map(String::from)
}

fn song_of(r: &Remote, rate: Option<u32>) -> Song {
    let d = &r.item["decorations"];
    let name = |e: &Value| clean(e["decorations"]["identity"]["name"].as_str().unwrap_or(""));
    let parent = &d["parent"]["entity"];
    let artists: Vec<String> = d["creators"].as_array().into_iter().flatten().map(|c| name(&c["entity"])).filter(|n| !n.is_empty()).collect();
    let quality = match (r.tier.as_str(), r.bits, rate) {
        ("lossless", Some(b), Some(rate)) => format!(" · Lossless {b} bit / {} kHz", rate as f64 / 1000.0),
        ("lossless", ..) => " · Lossless".into(),
        (tier, _, Some(rate)) => {
            let name = match tier {
                "very_high" => " · Very high",
                "high" => " · High",
                "normal" => " · Normal",
                "low" => " · Low",
                _ => "",
            };
            format!("{name} · {} kHz", rate as f64 / 1000.0)
        }
        _ => String::new(),
    };
    Song {
        title: name(&r.item),
        artist: clean(&artists.join(", ")),
        album: name(parent),
        format: format!("Spotify{quality}"),
        duration: d["playback"]["duration_ms"].as_f64().filter(|d| *d > 0.0).map(|d| d / 1000.0),
        art: cover_of(&r.item).or_else(|| cover_of(parent)).map(Art::Url).into_iter().collect(),
    }
}

/// The page of the song at Spotify.
fn link_of(item: &Value) -> Option<String> {
    let mut parts = item["uri"].as_str()?.strip_prefix("spotify:")?.split(':');
    let (kind, id) = (parts.next()?, parts.next()?);
    let plain = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric());
    (plain(kind) && plain(id) && parts.next().is_none()).then(|| format!("https://open.spotify.com/{kind}/{id}"))
}

#[derive(Default)]
struct Shared {
    /// "off", "no_program", "no_key", "starting", "waiting" for an account, "ready", "expired",
    /// "too_old" or "failed".
    state: &'static str,
    detail: String,
    version: String,
    info: Option<Info>,
    has_key: bool,
    remote: Remote,
    /// It runs, but the Spotify app cannot find it.
    hidden: bool,
    /// Buttons that were pressed on the web page.
    pressed: Vec<Action>,
}

#[derive(Default)]
pub struct Spotify {
    pub sink: Sink,
    shared: Mutex<Shared>,
    /// The program or the key was changed.
    changed: AtomicBool,
    /// The connection to the account is to be forgotten.
    forget: AtomicBool,
    /// This device is about to restart.
    leaving: AtomicBool,
    running: AtomicBool,
    session: Mutex<()>,
}

impl App {
    fn spotify_set(&self, state: &'static str, detail: String) {
        let mut s = locked(&self.spotify.shared);
        if (s.state, &s.detail) != (state, &detail) {
            log!("Spotify: {}{}{detail}", state.replace('_', " "), if detail.is_empty() { "" } else { ": " });
            (s.state, s.detail) = (state, detail);
        }
    }

    /// `None` if nothing plays.
    pub fn spotify_song(&self) -> Option<Heard> {
        let s = locked(&self.spotify.shared);
        let r = &s.remote;
        let phase = match r.status.as_str() {
            _ if !r.active || r.item["uri"].as_str().unwrap_or("").is_empty() => return None,
            "playing" => Phase::Playing,
            "paused" => Phase::Paused,
            "buffering" => Phase::Between,
            _ => return None,
        };
        let position = r.position_ms().max(0.0) / 1000.0;
        let r = r.clone();
        drop(s);
        let rate = locked(&self.stream).as_ref().filter(|a| a.from == crate::Origin::Spotify).map(|a| a.stream.format.rate);
        Some(Heard { song: song_of(&r, rate), phase, position, next: None })
    }

    /// What the buttons on the web page can do.
    pub fn spotify_actions(&self) -> Vec<Action> {
        let s = locked(&self.spotify.shared);
        if s.state == "ready" { s.remote.actions() } else { Vec::new() }
    }

    pub fn spotify_control(&self, action: Action) {
        let mut s = locked(&self.spotify.shared);
        if s.pressed.len() < 8 {
            s.pressed.push(action);
        }
    }

    pub fn spotify_status(&self) -> Value {
        let s = locked(&self.spotify.shared);
        json!({
            "state": s.state, "detail": s.detail, "version": s.version, "program": s.info, "days_left": s.info.and_then(|i| i.days_left()),
            "key": s.has_key, "logged_in": s.remote.logged_in, "active": s.remote.active, "volume": s.remote.volume,
            "link": link_of(&s.remote.item), "error": *locked(&self.spotify.sink.failure), "hidden": s.hidden,
            "tier": if matches!(s.remote.status.as_str(), "playing" | "paused" | "buffering") { s.remote.tier.as_str() } else { "" }, "bits": s.remote.bits,
        })
    }

    pub fn spotify_install(&self, archive: Option<&[u8]>) -> Result<Value, String> {
        let info = archive.map(|a| program::find(a, &mut std::io::sink())).transpose().inspect_err(|e| log!("Spotify: the uploaded file was refused ({e})"))?;
        system::save_soloist(archive).map_err(|e| format!("card: {e}")).inspect_err(|e| log!("Spotify: the uploaded file was not saved, {e}"))?;
        locked(&self.spotify.shared).info = info;
        self.spotify.changed.store(true, Ordering::SeqCst);
        Ok(json!({ "ok": true }))
    }

    pub fn spotify_set_key(&self, body: &[u8]) -> Result<Value, String> {
        let v: Value = serde_json::from_slice(body).map_err(|_| "key")?;
        let key = v["key"].as_str().unwrap_or("").trim();
        if key.len() > 4096 || !key.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("key".into());
        }
        system::save_soloist_key((!key.is_empty()).then_some(key)).map_err(|e| format!("card: {e}"))?;
        locked(&self.spotify.shared).has_key = !key.is_empty();
        self.spotify.changed.store(true, Ordering::SeqCst);
        Ok(json!({ "ok": true }))
    }

    /// Leaves the account.
    pub fn spotify_forget(&self) -> Result<Value, String> {
        let _guard = locked(&self.spotify.session);
        system::save_soloist_session(None).map_err(|e| format!("card: {e}"))?;
        self.spotify.forget.store(true, Ordering::SeqCst);
        log!("Spotify: the connection to the account was removed");
        Ok(json!({ "ok": true }))
    }

    /// Before a restart: lets Soloist finish and saves its connection to the account.
    pub fn spotify_leave(&self) {
        self.spotify.leaving.store(true, Ordering::SeqCst);
        let until = Instant::now() + Duration::from_secs(7);
        while self.spotify.running.load(Ordering::SeqCst) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Why a run of Soloist is over.
enum Over {
    /// Something was changed on the web page.
    Wanted,
    /// It has to wait until something is changed.
    Useless,
    Failed(String),
}

/// What makes Soloist start again when it is changed.
fn start_settings(s: &Settings) -> (String, Normalization) {
    (s.name.clone(), s.spotify.normalization)
}

fn wanted(app: &App) -> bool {
    locked(&app.settings).spotify.enabled && !app.spotify.leaving.load(Ordering::SeqCst)
}

/// Starts and ends Soloist as the settings ask for.
pub fn supervise(app: Arc<App>) {
    {
        let mut s = locked(&app.spotify.shared);
        s.state = "off";
        s.has_key = system::load_soloist_key().is_some();
        if let Some(a) = system::load_soloist() {
            s.info = program::find(&a, &mut std::io::sink()).ok();
        }
    }
    let mut failures = 0u32;
    let changed = || app.spotify.changed.load(Ordering::SeqCst);
    let pause = |time: Duration| {
        let until = Instant::now() + time;
        while wanted(&app) && !changed() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    loop {
        if !wanted(&app) {
            app.spotify_set("off", String::new());
            app.spotify.forget.store(false, Ordering::SeqCst);
            failures = 0;
            std::thread::sleep(Duration::from_millis(300));
            continue;
        }
        app.spotify.changed.store(false, Ordering::SeqCst);
        app.spotify.running.store(true, Ordering::SeqCst);
        let began = Instant::now();
        let over = run(&app);
        locked(&app.spotify.shared).remote = Remote::default();
        locked(&app.spotify.shared).pressed.clear();
        locked(&app.spotify.shared).hidden = false;
        app.spotify.running.store(false, Ordering::SeqCst);
        match over {
            Ok(Over::Wanted) => failures = 0,
            Ok(Over::Useless) => pause(Duration::from_secs(1 << 30)),
            Ok(Over::Failed(e)) => {
                failures = if began.elapsed() > Duration::from_secs(120) { 1 } else { failures + 1 };
                app.spotify_set("failed", e);
                pause(Duration::from_secs(1 << failures.min(6)));
            }
            Err(e) => {
                failures += 1;
                app.spotify_set("failed", e.to_string());
                pause(Duration::from_secs(1 << failures.min(6)));
            }
        }
    }
}

/// Copies what the program writes, without the key. Only the last lines are kept, for the case that it
/// ends.
fn follow_output(child: &mut Child, key: String) -> Arc<Mutex<Vec<String>>> {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let outputs: [Option<Box<dyn Read + Send>>; 2] = [child.stdout.take().map(|s| Box::new(s) as _), child.stderr.take().map(|s| Box::new(s) as _)];
    for o in outputs.into_iter().flatten() {
        let (lines, key) = (lines.clone(), key.clone());
        std::thread::spawn(move || {
            let mut o = BufReader::new(o);
            let (mut line, mut told) = (Vec::new(), 0);
            while (&mut o).take(8192).read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
                let text = String::from_utf8_lossy(&line).trim_end().replace(&key, "***");
                line.clear();
                // What it complains about helps to find mistakes, for example a wrong key
                let low = text.to_lowercase();
                if told < 20 && ["warn", "error", "fail"].iter().any(|w| low.contains(w)) {
                    told += 1;
                    log!("Soloist: {}", text.chars().take(300).collect::<String>());
                }
                let mut l = locked(&lines);
                if l.len() >= 40 {
                    l.remove(0);
                }
                l.push(text);
            }
        });
    }
    lines
}

fn run(app: &Arc<App>) -> std::io::Result<Over> {
    let Some(archive) = system::load_soloist() else {
        app.spotify_set("no_program", String::new());
        return Ok(Over::Useless);
    };
    let Some(key) = system::load_soloist_key() else {
        app.spotify_set("no_key", String::new());
        return Ok(Over::Useless);
    };
    app.spotify_set("starting", String::new());
    // Encrypted connections need the right date, and the Raspberry Pi has no clock of its own
    if !system::set_clock() {
        return Ok(Over::Failed("clock".into()));
    }
    let (place, info) = Place::prepare(&archive)?;
    drop(archive);
    locked(&app.spotify.shared).info = Some(info);
    let expired = |e: &std::io::Error| e.kind() == std::io::ErrorKind::TimedOut;
    let help = match place.ask("--help") {
        Ok(h) => h,
        Err(e) if expired(&e) => {
            app.spotify_set("expired", String::new());
            return Ok(Over::Useless);
        }
        Err(e) => return Err(e),
    };
    if !["--volume-passthrough", "--volume-normalization", "setup-api-key"].iter().all(|o| help.contains(o)) {
        app.spotify_set("too_old", String::new());
        return Ok(Over::Useless);
    }
    let version = place.ask("--version").map(|v| program::last_line(&v)).unwrap_or_default();
    locked(&app.spotify.shared).version = version;
    if let Some(s) = system::load_soloist_session() {
        place.write_session(&s)?;
    }
    if let Err(e) = place.set_key(&key) {
        if expired(&e) {
            app.spotify_set("expired", String::new());
            return Ok(Over::Useless);
        }
        return Err(e);
    }

    match place.ask_for_lossless() {
        Ok(true) => log!("Spotify: lossless was asked for"),
        Ok(false) => {}
        Err(e) => log!("Spotify: lossless cannot be asked for: {e}"),
    }

    let sink = &app.spotify.sink;
    sink.stop.store(false, Ordering::SeqCst);
    sink.gain.store(0, Ordering::SeqCst);
    let listener = UnixListener::bind(place.audio_socket())?;
    listener.set_nonblocking(true)?;
    place.hand_over(&place.audio_socket())?;
    let settings = locked(&app.settings).clone();
    let started_with = start_settings(&settings);
    let first_volume = start_volume(&settings.spotify);
    let mut child = place.start(&settings.name, first_volume, settings.spotify.normalization.name())?;
    let lines = follow_output(&mut child, key);

    let mut run = Run {
        app: app.clone(),
        socket: None,
        gain: 0.0,
        at: Instant::now(),
        volume: first_volume,
        first_play: None,
        starved: None,
        nudges: 0,
        lost_at: None,
        was_blocked: false,
        saved: system::load_soloist_session(),
        login: None,
        save_at: Instant::now() + SAVE_AGAIN,
        look_at: Some(Instant::now() + Duration::from_secs(10)),
        idle: Instant::now(),
        tier: String::new(),
    };
    let (began, mut tried) = (Instant::now(), Instant::now());
    let mut threads: Vec<std::thread::JoinHandle<()>> = Vec::new();
    let over = loop {
        std::thread::sleep(TICK);
        if app.spotify.forget.load(Ordering::SeqCst) || app.spotify.changed.load(Ordering::SeqCst) || !wanted(app) {
            break Over::Wanted;
        }
        if start_settings(&locked(&app.settings)) != started_with {
            break Over::Wanted;
        }
        if let Some(status) = child.try_wait()? {
            if status.code() == Some(program::EXPIRED) {
                app.spotify_set("expired", String::new());
                break Over::Useless;
            }
            std::thread::sleep(Duration::from_millis(100));
            let lines = locked(&lines);
            for l in lines.iter() {
                log!("Soloist: {l}");
            }
            let last = program::last_line(&lines.join("\n"));
            break Over::Failed(if last.is_empty() { status.to_string() } else { last });
        }
        while let Ok((socket, _)) = listener.accept() {
            threads.retain(|t| !t.is_finished());
            if threads.len() < 8 && socket.set_nonblocking(false).is_ok() {
                let app = app.clone();
                threads.push(std::thread::Builder::new().name("spotify-audio".into()).spawn(move || pulse::serve(&app, socket))?);
            }
        }
        sink.tick(app);
        if run.socket.is_none() && tried.elapsed() > Duration::from_millis(200) {
            tried = Instant::now();
            run.socket = place.port().and_then(|p| WebSocket::connect(p).ok());
            if run.socket.is_none() && began.elapsed() > Duration::from_secs(40) {
                break Over::Failed("no answer".into());
            }
        }
        run.tick(&place);
        if run.wants_restart(&place) {
            log!("Spotify: starting again, so that the new account gets lossless");
            break Over::Wanted;
        }
    };
    // While it still runs, so that the end is soft
    sink.stop.store(true, Ordering::SeqCst);
    for t in threads {
        let _ = t.join();
    }
    program::stop(&mut child);
    if app.spotify.forget.swap(false, Ordering::SeqCst) {
        // Nothing of it may come back
        return Ok(Over::Wanted);
    }
    if locked(&app.spotify.shared).remote.logged_in {
        run.save(&place);
    }
    Ok(over)
}

fn start_volume(s: &SpotifySettings) -> u8 {
    if s.volume == VolumeMode::Fixed { 100 } else { s.start_volume }
}

/// What happens while Soloist runs.
struct Run {
    app: Arc<App>,
    socket: Option<WebSocket>,
    gain: f64,
    /// When the volume was last moved.
    at: Instant,
    volume: u8,
    /// When the first audio came.
    first_play: Option<Instant>,
    /// Since when audio is missing although it plays, and how often it was helped along.
    starved: Option<Instant>,
    nudges: u32,
    /// Track and place where something else took over the DAC.
    lost_at: Option<(Value, f64)>,
    was_blocked: bool,
    saved: Option<Vec<u8>>,
    login: Option<Instant>,
    save_at: Instant,
    /// When to look if the Spotify app can find this device.
    look_at: Option<Instant>,
    /// Since when nothing plays.
    idle: Instant,
    /// The quality that the log knows.
    tier: String,
}

impl Run {
    fn command(&mut self, name: &str, more: Value) {
        let mut m = json!({ "type": "command", "command": name });
        if let (Value::Object(m), Value::Object(more)) = (&mut m, more) {
            m.extend(more);
        }
        if let Some(s) = &mut self.socket {
            if s.send(&m.to_string()).is_err() {
                self.socket = None;
            }
        }
    }

    fn tick(&mut self, place: &Place) {
        self.listen();
        let pressed = std::mem::take(&mut locked(&self.app.spotify.shared).pressed);
        for a in pressed {
            let name = match a {
                Action::Previous => "skip_prev",
                Action::Play => "play",
                Action::Pause => "pause",
                Action::Next => "skip_next",
            };
            self.command(name, json!({}));
        }
        let activity = self.app.spotify.sink.activity(&self.app);
        self.set_volume(&activity);
        self.yield_dac(&activity);
        self.help_along(&activity);
        self.keep_session(place);
        if self.look_at.take_if(|t| Instant::now() > *t).is_some() {
            let found = program::can_be_found();
            locked(&self.app.spotify.shared).hidden = found == Some(false);
            match found {
                Some(true) => log!("Spotify: the app can find this device in the network"),
                Some(false) => log!("Spotify: Soloist does not listen for the app, so the app cannot find this device"),
                None => {}
            }
        }
    }

    /// Soloist only reads its settings at the start. That can wait until nobody listens.
    fn wants_restart(&mut self, place: &Place) -> bool {
        let (playing, tier, logged_in) = {
            let s = locked(&self.app.spotify.shared);
            let r = &s.remote;
            (r.is_active_playback(), r.tier.clone(), r.logged_in)
        };
        if playing && !tier.is_empty() && tier != "unknown" && tier != self.tier {
            log!("Spotify: the quality is {tier}");
            self.tier = tier;
        }
        if playing || !logged_in || self.login.is_some() {
            self.idle = Instant::now();
        }
        if self.idle.elapsed() < IDLE {
            return false;
        }
        self.idle = Instant::now();
        place.is_lossless_open()
    }

    fn listen(&mut self) {
        // One after the other, so that the audio is not kept waiting
        for _ in 0..20 {
            let Some(s) = &mut self.socket else { return };
            let text = match s.receive() {
                Ok(Some(t)) => t,
                Ok(None) => break,
                Err(e) => {
                    log!("Spotify: control connection: {e}");
                    self.socket = None;
                    return;
                }
            };
            let Ok(m) = serde_json::from_slice::<Value>(&text) else { continue };
            let logged_in = {
                let mut s = locked(&self.app.spotify.shared);
                let before = s.remote.logged_in;
                if s.remote.hear(&m) {
                    self.nudges = 0;
                }
                (before, s.remote.logged_in)
            };
            if logged_in == (false, true) {
                self.login = Some(Instant::now());
            }
            if m["type"] == "error" {
                log!("Soloist: {}", clean(m["message"].as_str().unwrap_or("")));
            }
        }
        if self.socket.is_some() {
            let logged_in = locked(&self.app.spotify.shared).remote.logged_in;
            self.app.spotify_set(if logged_in { "ready" } else { "waiting" }, String::new());
        }
    }

    fn set_volume(&mut self, activity: &Activity) {
        let settings = locked(&self.app.settings).spotify.clone();
        if activity.fed && self.first_play.is_none() {
            self.first_play = Some(Instant::now());
        }
        let (active, told) = {
            let s = locked(&self.app.spotify.shared);
            (s.remote.active, s.remote.volume)
        };
        if active {
            if settings.volume == VolumeMode::Fixed {
                if told.is_some_and(|v| v != 100) {
                    locked(&self.app.spotify.shared).remote.volume = Some(100);
                    self.command("set_volume", json!({ "volume": 100 }));
                }
                self.volume = 100;
            } else if let Some(v) = told.filter(|v| *v != self.volume) {
                // Some versions of Soloist jump to full volume at the first start by themselves
                if v > self.volume.saturating_add(JUMP) && self.first_play.is_none_or(|t| t.elapsed() < TOO_SOON) {
                    log!("Spotify: volume {v} was not accepted at the start, it stays at {}", self.volume);
                    locked(&self.app.spotify.shared).remote.volume = Some(self.volume);
                    self.command("set_volume", json!({ "volume": self.volume }));
                } else {
                    self.volume = v;
                }
            }
        } else if settings.volume == VolumeMode::Fixed {
            self.volume = 100;
        }
        let target = dlna::gain_of(self.volume, false) as f64 * activity.gain;
        // A louder setting arrives slowly, so that there is time to react
        let time = std::mem::replace(&mut self.at, Instant::now()).elapsed().as_secs_f64();
        let step = 10f64.powf(dlna::RISE_DB_PER_S as f64 * time.min(0.1) / 20.0);
        self.gain = if target <= self.gain || !activity.fed { target } else { (self.gain.max(60.0) * step).min(target) };
        self.app.spotify.sink.gain.store(self.gain.round() as u32, Ordering::Relaxed);
    }

    /// Something else plays: the Spotify app shows a pause, and playing again goes on at the same place.
    fn yield_dac(&mut self, activity: &Activity) {
        if self.app.spotify.sink.blocked.swap(false, Ordering::Relaxed) {
            let r = locked(&self.app.spotify.shared).remote.clone();
            self.lost_at = Some((r.item["uri"].clone(), r.position_ms()));
            self.command("pause", json!({}));
        }
        if self.was_blocked && !activity.blocked && activity.open {
            if let Some((uri, ms)) = self.lost_at.take() {
                if locked(&self.app.spotify.shared).remote.item["uri"] == uri && ms > 0.0 {
                    self.command("seek", json!({ "position_ms": ms.round() as u64 }));
                }
            }
        }
        self.was_blocked = activity.blocked;
    }

    /// Soloist may leave the next track silent after one came to its end, although it says that it
    /// plays. Starting that track again helps, but only when this device is the active receiver —
    /// otherwise another Spotify Connect device on the same account would get spurious pause/seek
    /// commands over the cloud.
    fn help_along(&mut self, activity: &Activity) {
        let playing = locked(&self.app.spotify.shared).remote.is_actively_playing();
        if !playing || activity.fed || activity.blocked || self.lost_at.is_some() {
            self.starved = None;
            return;
        }
        if self.starved.get_or_insert_with(Instant::now).elapsed() < STUCK || self.nudges >= 3 {
            return;
        }
        self.starved = None;
        self.nudges += 1;
        log!("Spotify: no audio arrives, starting the track again ({})", self.nudges);
        if self.nudges == 1 {
            self.command("pause", json!({}));
            self.command("play", json!({}));
        } else {
            self.command("seek", json!({ "position_ms": 0 }));
        }
    }

    fn keep_session(&mut self, place: &Place) {
        let settled = self.login.is_some_and(|t| t.elapsed() > SETTLE);
        if settled || Instant::now() > self.save_at {
            self.login = None;
            self.save_at = Instant::now() + SAVE_AGAIN;
            if locked(&self.app.spotify.shared).remote.logged_in {
                self.save(place);
            }
        }
    }

    fn save(&mut self, place: &Place) {
        let _guard = locked(&self.app.spotify.session);
        if self.app.spotify.forget.load(Ordering::SeqCst) {
            return;
        }
        let Some(now) = place.read_session() else {
            log!("Spotify: the connection to the account is too large to be saved");
            return;
        };
        if self.saved.as_ref() == Some(&now) {
            return;
        }
        match system::save_soloist_session(Some(&now)) {
            Ok(()) => {
                log!("Spotify: the connection to the account was saved, {} bytes", now.len());
                self.saved = Some(now);
            }
            Err(e) => log!("Spotify: the connection to the account cannot be saved: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> Value {
        // The example in Spotify's documentation, with more of its parts filled in
        json!({
            "type": "playback_state", "status": "playing", "audio_quality": { "tier": "lossless", "source_bit_depth": 24 },
            "item": {
                "uri": "spotify:track:2JRo0gjbX4GrCqBYdRohoo", "entity_type": "track",
                "decorations": {
                    "identity": { "name": "My Song" },
                    "visual_identity": { "cover": [
                        { "url": "https://i.scdn.co/image/small", "size": "small" }, { "url": "https://i.scdn.co/image/large", "size": "large" },
                        { "url": "https://example.com/image/xlarge", "size": "xlarge" } ] },
                    "parent": { "entity": { "decorations": { "identity": { "name": "Album Name" } } } },
                    "creators": [ { "entity": { "decorations": { "identity": { "name": "One" } } } }, { "entity": { "decorations": { "identity": { "name": "Two" } } } } ],
                    "playback": { "duration_ms": 210000 }
                }
            },
            "position": { "position_ms": 45000, "timestamp_ms": 1, "speed": 0.0 }, "volume": 65, "is_active": true
        })
    }

    #[test]
    fn what_soloist_reports_is_shown() {
        let mut r = Remote::default();
        assert!(r.hear(&state()) && !r.hear(&state()));
        let s = song_of(&r, Some(44_100));
        assert_eq!((s.title.as_str(), s.artist.as_str(), s.album.as_str(), s.duration), ("My Song", "One, Two", "Album Name", Some(210.0)));
        assert_eq!((s.format.as_str(), s.art.clone()), ("Spotify · Lossless 24 bit / 44.1 kHz", vec![Art::Url("https://i.scdn.co/image/large".into())]));
        assert_eq!((r.volume, r.position_ms(), r.active, r.logged_in), (Some(65), 45000.0, true, true));
        assert_eq!(link_of(&r.item).unwrap(), "https://open.spotify.com/track/2JRo0gjbX4GrCqBYdRohoo");
        r.hear(&json!({ "type": "auth_state", "logged_in": false, "is_active": false }));
        assert_eq!((r.logged_in, r.item.is_null(), r.volume), (false, true, Some(65)));
        // Nothing of this may end the program
        for m in [json!(null), json!({ "type": "playback_state" }), json!({ "type": "position_sync", "position": { "position_ms": "x" } })] {
            r.hear(&m);
            song_of(&r, None);
        }
    }

    #[test]
    fn buttons_follow_what_soloist_allows() {
        let mut r = Remote::default();
        assert!(r.actions().is_empty());
        r.hear(&state());
        assert_eq!(r.actions(), [Action::Previous, Action::Pause, Action::Next]);
        let mut m = state();
        m["status"] = json!("paused");
        m["available_actions"] = json!({ "play": {}, "seek": {}, "skip_next": {} });
        r.hear(&m);
        assert_eq!(r.actions(), [Action::Play, Action::Next]);
        r.hear(&json!({ "type": "device_changed", "is_active": false }));
        assert!(r.actions().is_empty());
    }

    #[test]
    fn inactive_device_is_not_treated_as_actively_playing() {
        let mut r = Remote::default();
        let mut m = state();
        m["is_active"] = json!(false);
        r.hear(&m);
        assert_eq!(r.status, "playing");
        assert!(!r.active);
        assert!(!r.is_actively_playing());
        assert!(!r.is_active_playback());

        r.hear(&json!({ "type": "device_changed", "is_active": true }));
        assert!(r.is_actively_playing());
        assert!(r.is_active_playback());

        r.hear(&json!({ "type": "playback_changed", "status": "buffering" }));
        assert!(!r.is_actively_playing());
        assert!(r.is_active_playback());
    }

    #[test]
    fn only_addresses_of_spotify_are_opened() {
        assert!(is_cover_address("https://i.scdn.co/image/ab") && is_cover_address("https://image-cdn-ak.spotifycdn.com/image/ab"));
        for u in ["http://i.scdn.co/a", "https://evil.example/.scdn.co", "https://a@evil.example?.scdn.co", "https://192.168.1.1/a", "https://x:1.scdn.co/"] {
            assert!(!is_cover_address(u), "{u}");
        }
        assert_eq!(link_of(&json!({ "uri": "spotify:track:a/../b" })), None);
    }
}

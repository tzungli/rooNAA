//! Plays what control apps on the network ask for (UPnP AV / DLNA). In contrast to Roo Bridge, this
//! device fetches and decodes the files itself, and puts the audio into the same kind of stream.

pub(crate) mod decode;
pub(crate) mod dsd;
pub mod http;
pub mod upnp;
mod xml;

use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{json, Value};

use self::decode::{Failure, Info, Source};
use crate::now::{self, Art, Heard, Phase, Song, Tags};
use crate::remote::Action;
use crate::settings::VolumeMode;
use crate::stream::{Encoding, Format, Stream};
use crate::wire::State;
use crate::{locked, log, Active, App, Origin};

const FULL: u32 = 65536;
/// Decoded audio that is kept ready.
const BUFFER_S: u64 = 8;
const START_MS: u64 = 500;
const FRAME: usize = 8;
const CHUNK: usize = 32 * 1024;
const TICK: Duration = Duration::from_millis(20);
/// A louder setting arrives this slowly, so that there is time to react.
pub const RISE_DB_PER_S: f32 = 30.0;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Media {
    pub uri: String,
    pub metadata: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// As announced, in seconds.
    pub duration: Option<f64>,
    pub cover: Option<String>,
    /// rooPlayer asked for it. Its audio is finished and only has to get to the DAC.
    pub rooplayer: bool,
}

impl Media {
    pub fn new(uri: String, metadata: String, rooplayer: bool) -> Self {
        let get = |n: &str| xml::text(&metadata, n).unwrap_or_default();
        let duration = xml::attribute(&metadata, "res", "duration").and_then(|d| upnp::parse_time(&d)).filter(|d| *d > 0.0);
        let artist = Some(get("artist")).filter(|a| !a.is_empty()).unwrap_or_else(|| get("creator"));
        Self { title: get("title"), artist, album: get("album"), duration, cover: cover_of(&metadata), uri, metadata, rooplayer }
    }
}

/// The address of the largest cover. Servers may offer several, of which the profile tells the size.
fn cover_of(metadata: &str) -> Option<String> {
    let rank = |profile: &str| match profile.rsplit('_').next() {
        Some("LRG") => 5,
        Some("MED") => 3,
        Some("SM") => 2,
        Some("TN") => 1,
        _ => 4,
    };
    let all = xml::texts(metadata, "albumArtURI", "profileID");
    all.into_iter().filter(|(url, _)| http::Url::parse(url).is_some()).rev().max_by_key(|(_, profile)| rank(profile)).map(|(url, _)| url)
}

/// Texts and picture of a file, read separately from its audio.
pub fn read_tags(url: &str, at: u64) -> std::io::Result<Tags> {
    let file = http::HttpFile::open(url, Default::default())?;
    decode::read_id3(file, at).map_err(|e| std::io::Error::other(e.to_string()))
}

/// The metadata of the control app come first, then those of the file.
fn song_of(media: &Media, info: Option<&Info>) -> Song {
    let mut song = Song { title: now::clean(&media.title), artist: now::clean(&media.artist), album: now::clean(&media.album), duration: media.duration, ..Default::default() };
    song.art.extend(media.cover.clone().map(Art::Url));
    let Some(i) = info else { return song };
    song.duration = i.duration.or(media.duration);
    song.format = match i.codec {
        "DSF" | "DFF" | "DoP" => format!("{} {}", i.codec, now::dsd_name(i.rate)),
        "flac" | "alac" | "PCM" | "LPCM" => format!("{} {}", i.codec.to_uppercase(), now::format_name(false, i.rate, i.bits)),
        other => format!("{} {} kHz", other.to_uppercase(), i.rate as f64 / 1000.0),
    };
    if let Some(t) = &i.tags {
        t.complete(&mut song);
        song.art.extend(t.picture.clone().map(Art::Data));
    }
    if let Some(at) = i.tags_at {
        song.art.push(Art::Tags { url: media.uri.clone(), at, texts: song.title.is_empty() || song.artist.is_empty() });
    }
    song
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    NoMedia,
    Stopped,
    Playing,
    Paused,
    Transitioning,
}

/// One track inside a stream.
struct Segment {
    stream: u32,
    first: u64,
    frame_rate: u32,
    /// Where in the track it begins, in seconds.
    offset: f64,
    /// Which announcement of the next track this was, 0 for a track that was started directly.
    version: u64,
    media: Media,
    info: Info,
}

struct Job {
    id: u64,
    stop: Arc<AtomicBool>,
    stream: Option<u32>,
    /// The first one is what is heard now.
    segments: Vec<Segment>,
}

pub struct Renderer {
    current: Option<Media>,
    next: Option<Media>,
    /// Counts the announcements of a next track.
    next_version: u64,
    state: Transport,
    position: f64,
    duration: f64,
    /// Where the next start begins.
    start_at: f64,
    paused: bool,
    info: Option<Info>,
    job: Option<Job>,
    count: u32,
    volume: u8,
    mute: bool,
    error: Option<(&'static str, String)>,
    controller: Option<IpAddr>,
}

pub struct Dlna {
    renderer: Mutex<Renderer>,
    /// 16.16 fixed point, what is applied now.
    pub gain: AtomicU32,
    /// Why the DAC refused the stream.
    pub failure: Mutex<Option<&'static str>>,
    pub events: upnp::Events,
}

/// What control apps want to know.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub state: Transport,
    pub failed: bool,
    pub current: Option<Media>,
    pub next: Option<Media>,
    pub position: f64,
    pub duration: f64,
    pub volume: u8,
    pub mute: bool,
}

/// UPnP error number and text.
pub type Refusal = (u16, &'static str);
pub const NO_TRANSITION: Refusal = (701, "Transition not available");
pub const BUSY: Refusal = (705, "Transport is locked");
pub const BAD_POSITION: Refusal = (711, "Illegal seek target");
pub const NOT_FOUND: Refusal = (716, "Resource not found");

/// Quieter in even steps for the ear. Only 100 leaves the samples untouched.
pub fn gain_of(volume: u8, mute: bool) -> u32 {
    if mute || volume == 0 {
        return 0;
    }
    ((volume.min(100) as f64 / 100.0).powi(3) * FULL as f64).round().max(1.0) as u32
}

impl Dlna {
    pub fn new(volume: u8) -> Self {
        Self {
            renderer: Mutex::new(Renderer {
                current: None,
                next: None,
                next_version: 0,
                state: Transport::NoMedia,
                position: 0.0,
                duration: 0.0,
                start_at: 0.0,
                paused: false,
                info: None,
                job: None,
                count: 0,
                volume,
                mute: false,
                error: None,
                controller: None,
            }),
            gain: AtomicU32::new(0),
            failure: Mutex::new(None),
            events: Default::default(),
        }
    }
}

impl Renderer {
    /// Ends the thread that decodes, and what it plays.
    fn drop_job(&mut self, app: &App) {
        if let Some(j) = self.job.take() {
            j.stop.store(true, Ordering::SeqCst);
            let mut s = locked(&app.stream);
            if s.as_ref().is_some_and(|a| a.from == Origin::Dlna) {
                app.replace_stream(&mut s, None);
            }
        }
    }

    fn halt(&mut self, app: &App) {
        self.drop_job(app);
        self.state = if self.current.is_some() { Transport::Stopped } else { Transport::NoMedia };
        self.paused = false;
        (self.position, self.start_at) = (0.0, 0.0);
    }

    fn start(&mut self, app: &Arc<App>, at: f64) {
        let Some(media) = self.current.clone() else { return };
        self.drop_job(app);
        self.count += 1;
        let (id, stop) = (self.count as u64, Arc::new(AtomicBool::new(false)));
        self.job = Some(Job { id, stop: stop.clone(), stream: None, segments: Vec::new() });
        self.state = if self.paused { Transport::Paused } else { Transport::Transitioning };
        (self.position, self.start_at) = (at, 0.0);
        self.duration = self.info.as_ref().filter(|_| at > 0.0).and_then(|i| i.duration).or(media.duration).unwrap_or(0.0);
        self.error = None;
        let worker = Worker { app: app.clone(), id, stop };
        // The name tells the panic hook that a damaged file must not end the whole program
        let started = std::thread::Builder::new().name("dlna-decode".into()).spawn(move || worker.run(media, at));
        if let Err(e) = started {
            log!("DLNA: {e}");
            self.halt(app);
        }
    }

    fn segment(&self) -> Option<&Segment> {
        self.job.as_ref()?.segments.first()
    }
}

impl App {
    fn dlna_fixed(&self) -> bool {
        locked(&self.settings).dlna.volume == VolumeMode::Fixed
    }

    /// The gain that the volume asks for.
    fn dlna_gain(&self, r: &Renderer) -> u32 {
        gain_of(if self.dlna_fixed() { 100 } else { r.volume }, r.mute)
    }

    pub fn dlna_snapshot(&self) -> Snapshot {
        let fixed = self.dlna_fixed();
        let r = locked(&self.dlna.renderer);
        Snapshot {
            state: r.state,
            failed: r.error.is_some(),
            current: r.current.clone(),
            next: r.next.clone(),
            position: r.position,
            duration: r.duration,
            volume: if fixed { 100 } else { r.volume },
            mute: r.mute,
        }
    }

    /// `None` if nothing plays.
    pub fn dlna_song(&self) -> Option<Heard> {
        let r = locked(&self.dlna.renderer);
        let phase = match r.state {
            Transport::Playing => Phase::Playing,
            Transport::Paused => Phase::Paused,
            Transport::Transitioning => Phase::Between,
            Transport::NoMedia | Transport::Stopped => return None,
        };
        let song = match r.segment() {
            Some(s) => song_of(&s.media, Some(&s.info)),
            None => song_of(r.current.as_ref()?, r.info.as_ref()),
        };
        let next = r.job.as_ref().and_then(|j| j.segments.get(1)).map(|s| song_of(&s.media, Some(&s.info)));
        Some(Heard { song, phase, position: r.position, next })
    }

    /// What the buttons on the web page can do.
    pub fn dlna_actions(&self) -> Vec<Action> {
        let r = locked(&self.dlna.renderer);
        let on = match r.state {
            _ if r.current.is_none() => return Vec::new(),
            Transport::NoMedia => return Vec::new(),
            Transport::Stopped => return vec![Action::Play],
            Transport::Paused => Action::Play,
            Transport::Playing | Transport::Transitioning => Action::Pause,
        };
        // Radio has no beginning
        let mut all = if r.duration > 0.0 { vec![Action::Previous, on] } else { vec![on] };
        if r.next.is_some() {
            all.push(Action::Next);
        }
        all
    }

    pub fn dlna_status(&self) -> Value {
        let s = self.dlna_snapshot();
        let r = locked(&self.dlna.renderer);
        let m = s.current.unwrap_or_default();
        json!({
            "state": format!("{:?}", s.state).to_lowercase(), "title": m.title, "artist": m.artist, "album": m.album,
            "position_s": s.position, "duration_s": s.duration, "volume": s.volume, "mute": s.mute,
            "codec": r.info.as_ref().map(|i| i.codec), "source_dsd": r.info.as_ref().is_some_and(|i| i.dsd),
            "source_rate": r.info.as_ref().map(|i| i.rate),
            "error": r.error.as_ref().map(|e| json!({ "code": e.0, "detail": e.1 })),
            "controller": r.controller.map(|c| c.to_string()),
        })
    }

    pub fn dlna_set_uri(self: &Arc<Self>, media: Media, from: IpAddr) -> Result<(), Refusal> {
        let mut r = locked(&self.dlna.renderer);
        if !media.uri.is_empty() && http::Url::parse(&media.uri).is_none() {
            log!("DLNA: address not supported: {}", media.uri.chars().take(80).collect::<String>());
            return Err(NOT_FOUND);
        }
        r.controller = Some(from);
        let goes_on = matches!(r.state, Transport::Playing | Transport::Transitioning);
        r.next = None;
        r.next_version += 1;
        r.info = None;
        r.error = None;
        r.duration = media.duration.unwrap_or(0.0);
        r.current = (!media.uri.is_empty()).then_some(media);
        r.halt(self);
        if goes_on && r.current.is_some() {
            r.start(self, 0.0);
        }
        Ok(())
    }

    pub fn dlna_set_next(&self, media: Media) -> Result<(), Refusal> {
        if !media.uri.is_empty() && http::Url::parse(&media.uri).is_none() {
            return Err(NOT_FOUND);
        }
        let mut r = locked(&self.dlna.renderer);
        r.next = (!media.uri.is_empty()).then_some(media);
        r.next_version += 1;
        Ok(())
    }

    pub fn dlna_play(self: &Arc<Self>) -> Result<(), Refusal> {
        let mut r = locked(&self.dlna.renderer);
        if locked(&self.stream).as_ref().is_some_and(Active::is_bridge_playing) {
            log!("DLNA: refused, rooPlayer is playing");
            r.error = Some(("busy", String::new()));
            return Err(BUSY);
        }
        if r.current.is_none() {
            return Err(NO_TRANSITION);
        }
        if r.job.is_none() {
            r.paused = false;
            let at = r.start_at;
            r.start(self, at);
        } else {
            self.dlna_hold(&mut r, false);
        }
        Ok(())
    }

    fn dlna_hold(&self, r: &mut Renderer, paused: bool) {
        r.paused = paused;
        if let Some(a) = locked(&self.stream).as_mut().filter(|a| a.from == Origin::Dlna) {
            a.stream.paused = paused;
        }
    }

    pub fn dlna_pause(&self) -> Result<(), Refusal> {
        let mut r = locked(&self.dlna.renderer);
        if r.job.is_none() {
            return Err(NO_TRANSITION);
        }
        self.dlna_hold(&mut r, true);
        r.state = Transport::Paused;
        Ok(())
    }

    pub fn dlna_stop(&self) {
        locked(&self.dlna.renderer).halt(self);
    }

    pub fn dlna_seek(self: &Arc<Self>, to: f64) -> Result<(), Refusal> {
        let mut r = locked(&self.dlna.renderer);
        if r.current.is_none() {
            return Err(NO_TRANSITION);
        }
        if !to.is_finite() || to < 0.0 || (r.duration > 0.0 && to > r.duration + 1.0) {
            return Err(BAD_POSITION);
        }
        if r.job.is_some() {
            r.start(self, to);
        } else {
            (r.start_at, r.position) = (to, to);
        }
        Ok(())
    }

    /// To the track that was announced.
    pub fn dlna_next(self: &Arc<Self>) -> Result<(), Refusal> {
        let mut r = locked(&self.dlna.renderer);
        let next = r.next.take().ok_or(BAD_POSITION)?;
        let was_on = r.job.is_some();
        r.next_version += 1;
        r.info = None;
        r.current = Some(next);
        if was_on {
            r.start(self, 0.0);
        } else {
            r.halt(self);
        }
        Ok(())
    }

    pub fn dlna_set_volume(&self, volume: u8) {
        if !self.dlna_fixed() {
            locked(&self.dlna.renderer).volume = volume.min(100);
        }
    }

    pub fn dlna_set_mute(&self, mute: bool) {
        locked(&self.dlna.renderer).mute = mute;
    }

    /// After the way the volume is set was changed on the web page.
    pub fn dlna_volume_mode_changed(&self, start: u8) {
        locked(&self.dlna.renderer).volume = start;
    }
}

/// Follows what is heard, and moves the volume.
pub fn supervise(app: Arc<App>) {
    loop {
        std::thread::sleep(TICK);
        let enabled = locked(&app.settings).dlna.enabled;
        let mut r = locked(&app.dlna.renderer);
        if !enabled {
            if r.current.is_some() {
                r.current = None;
                r.next = None;
                r.halt(&app);
            }
            continue;
        }
        let target = app.dlna_gain(&r);
        let now = app.dlna.gain.load(Ordering::Relaxed);
        let sounding = r.job.as_ref().is_some_and(|j| j.stream.is_some());
        let step = 10f32.powf(RISE_DB_PER_S * TICK.as_secs_f32() / 20.0);
        let gain = if target > now && sounding { ((now.max(60) as f32 * step) as u32).min(target) } else { target };
        app.dlna.gain.store(gain, Ordering::Relaxed);
        follow(&app, &mut r, target);
    }
}

fn follow(app: &Arc<App>, r: &mut Renderer, gain: u32) {
    let Some(id) = r.job.as_ref().and_then(|j| j.stream) else { return };
    let heard = locked(&app.stream).as_ref().filter(|a| a.from == Origin::Dlna && a.stream.id == id).map(|a| {
        (a.stream.state(), a.stream.played, a.stream.format.encoding.is_dsd())
    });
    let Some((state, played, native)) = heard else {
        let at = r.position;
        r.halt(app);
        match locked(&app.dlna.failure).take() {
            Some(code) => r.error = Some((code, String::new())),
            None => log!("DLNA: stopped, something else plays now"),
        }
        // Playing again goes on here
        (r.position, r.start_at) = (at, at);
        return;
    };
    let job = r.job.as_mut().expect("checked above");
    let at = job.segments.iter().rposition(|s| s.stream == id && s.first <= played).unwrap_or(0);
    if at > 0 {
        job.segments.drain(..at);
        let s = &job.segments[0];
        let (media, version) = (s.media.clone(), s.version);
        log!("DLNA: now {}", if media.title.is_empty() { &media.uri } else { &media.title });
        r.current = Some(media);
        if r.next_version == version {
            r.next = None;
        }
    }
    let Some(s) = r.segment() else { return };
    let position = s.offset + played.saturating_sub(s.first) as f64 / s.frame_rate as f64;
    let (info, duration) = (s.info.clone(), s.info.duration.or(s.media.duration).unwrap_or(0.0));
    r.position = if duration > 0.0 { position.min(duration) } else { position };
    r.duration = duration;
    r.info = Some(info);
    r.state = match state {
        _ if r.paused => Transport::Paused,
        State::Buffering => Transport::Transitioning,
        _ => Transport::Playing,
    };
    // DSD has no volume. The same place is played again as PCM
    if native && gain != FULL && gain != 0 {
        log!("DLNA: volume below 100, DSD goes on as PCM");
        let at = r.position;
        r.start(app, at);
    }
}

enum Outcome {
    Done,
    /// Something else plays, or playing was stopped.
    Gone,
    /// Another next track was announced.
    Changed,
}

/// The stream that the thread fills.
struct Open {
    id: u32,
    format: Format,
    rooplayer: bool,
    written: u64,
}

struct Worker {
    app: Arc<App>,
    id: u64,
    stop: Arc<AtomicBool>,
}

impl Worker {
    fn run(self, media: Media, at: f64) {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.play(media, at)))
            .unwrap_or_else(|_| Err(Failure::Format("damaged".into())));
        let Some(mut r) = self.renderer() else { return };
        let end = r.duration.max(r.position);
        let failed = match result {
            Ok(()) => None,
            Err(e) => {
                log!("DLNA: {e}");
                Some((e.code(), e.to_string()))
            }
        };
        let at = r.position;
        r.halt(&self.app);
        // Control apps tell a finished track from a stopped one by the position
        r.position = if failed.is_some() { at } else { end };
        r.error = failed;
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// `None` if this thread is not wanted any more.
    fn renderer(&self) -> Option<MutexGuard<'_, Renderer>> {
        let r = locked(&self.app.dlna.renderer);
        (!self.stopped() && r.job.as_ref().is_some_and(|j| j.id == self.id)).then_some(r)
    }

    fn with_stream<T>(&self, id: u32, f: impl FnOnce(&mut Stream) -> T) -> Option<T> {
        if self.stopped() {
            return None;
        }
        locked(&self.app.stream).as_mut().filter(|a| a.from == Origin::Dlna && a.stream.id == id).map(|a| f(&mut a.stream))
    }

    /// Opens the file, in a form that the DAC takes.
    fn prepare(&self, media: &Media, at: f64) -> Result<(Box<dyn Source>, f64, Info), Failure> {
        let file = http::HttpFile::open(&media.uri, self.stop.clone())?;
        let mut source = decode::open(file, &http::Url::parse(&media.uri).map_or(String::new(), |u| u.path))?;
        let original = source.info().clone();
        let (dsd, device) = (locked(&self.app.settings).dsd, locked(&self.app.device).clone());
        let device = device.ok_or(Failure::Device("no_device"))?;
        let takes = |encoding, rate| device.plan(&Format { encoding, rate, channels: 2 }, 32, dsd).is_some();
        if original.dsd {
            let full = self.app.dlna_gain(&locked(&self.app.dlna.renderer));
            // Muted is possible with DSD as well
            if !takes(Encoding::DsdU32Be, original.rate) || !matches!(full, FULL | 0) {
                let rate = dsd::ToPcm::rates(original.rate).into_iter().find(|r| takes(Encoding::S32Le, *r)).ok_or(Failure::Rate(original.rate))?;
                source = Box::new(dsd::ToPcm::new(source, rate));
            }
        } else if !takes(Encoding::S32Le, original.rate) {
            return Err(Failure::Rate(original.rate));
        }
        let at = if at > 0.0 { source.seek(at)? } else { 0.0 };
        Ok((source, at, original))
    }

    fn play(&self, mut media: Media, mut at: f64) -> Result<(), Failure> {
        let mut open: Option<Open> = None;
        let mut version = 0;
        let mut buf = Vec::new();
        loop {
            // A track that cannot be opened must not cut off the one before
            let ready = self.prepare(&media, at).map(|(s, at, original)| {
                let i = s.info().clone();
                (s, at, original, Format { encoding: if i.dsd { Encoding::DsdU32Be } else { Encoding::S32Le }, rate: i.rate, channels: 2 }, i.bits)
            });
            let fits = matches!((&ready, &open), (Ok(r), Some(o)) if r.3 == o.format && media.rooplayer == o.rooplayer && self.with_stream(o.id, |s| !s.is_closed()).unwrap_or(true));
            if let (Some(o), false) = (open.as_mut(), fits) {
                match self.finish(o, version) {
                    Outcome::Done => {}
                    Outcome::Gone => return Ok(()),
                    Outcome::Changed => match self.choose(o, &mut version) {
                        Some(m) => {
                            (media, at) = (m, 0.0);
                            continue;
                        }
                        None => return Ok(()),
                    },
                }
            }
            let (mut source, offset, info, format, bits) = ready?;
            if format.encoding.is_dsd() && !matches!(self.app.dlna_gain(&locked(&self.app.dlna.renderer)), FULL | 0) {
                // The volume was changed while the track before was playing
                continue;
            }
            let Some(mut r) = self.renderer() else { return Ok(()) };
            // Goes on in the same stream, unless that ended while the file was being opened
            let goes_on = |o: &Open| {
                fits && self.with_stream(o.id, |s| s.reopen()).unwrap_or(false)
            };
            let o = match open.take().filter(goes_on) {
                Some(o) => o,
                None => {
                    r.count += 1;
                    let id = r.count;
                    drop(r);
                    let mut stream = self.stream(id, format);
                    if offset > 0.0 {
                        stream.begin_softly();
                    }
                    let Some(again) = self.renderer() else { return Ok(()) };
                    r = again;
                    self.install(stream, bits, media.rooplayer, &r)?;
                    Open { id, format, rooplayer: media.rooplayer, written: 0 }
                }
            };
            log!("DLNA: {} {} Hz {}, {} Hz to the DAC", info.codec, info.rate, if info.dsd { "DSD".into() } else { format!("{} bit", info.bits) }, format.rate);
            if let Some(j) = r.job.as_mut() {
                j.stream = Some(o.id);
                j.segments.push(Segment { stream: o.id, first: o.written, frame_rate: format.frame_rate(), offset, version, media: media.clone(), info });
            }
            drop(r);
            let first = o.written;
            let o = open.insert(o);
            let mut changed = false;
            while source.next(&mut buf)? {
                match self.write(o, &buf, version) {
                    Outcome::Done => {}
                    Outcome::Gone => return Ok(()),
                    Outcome::Changed => {
                        changed = true;
                        break;
                    }
                }
            }
            drop(source);
            if changed {
                // What was written of the wrong track is taken back
                o.written = first;
            }
            match self.choose(o, &mut version) {
                Some(m) => (media, at) = (m, 0.0),
                None => return Ok(()),
            }
        }
    }

    fn stream(&self, id: u32, format: Format) -> Stream {
        let rate = format.frame_rate() as u64;
        Stream::new(id, format, rate * BUFFER_S, rate * START_MS / 1000)
    }

    fn install(&self, mut stream: Stream, bits: u16, rooplayer: bool, r: &Renderer) -> Result<(), Failure> {
        stream.paused = r.paused;
        let (gain, rate) = (self.app.dlna_gain(r), stream.format.rate);
        self.app.begin(Origin::Dlna, stream, bits, rooplayer, |other_before| {
            if other_before {
                self.app.dlna.gain.store(gain, Ordering::Relaxed);
            }
            *locked(&self.app.dlna.failure) = None;
        }).map_err(|e| if e == "format" { Failure::Rate(rate) } else { Failure::Device(e) })
    }

    /// `true` if another next track was announced while the one from `version` is not heard yet.
    /// Takes that one back.
    fn withdrawn(&self, stream: u32, version: u64) -> bool {
        let Some(mut r) = self.renderer() else { return false };
        if version == 0 || r.next_version == version {
            return false;
        }
        let Some(j) = r.job.as_mut().filter(|j| j.segments.len() > 1) else { return false };
        let first = j.segments.last().map_or(0, |s| s.first);
        let taken = self.with_stream(stream, |s| s.truncate(first)).unwrap_or(false);
        if taken {
            j.segments.pop();
        }
        taken
    }

    fn write(&self, o: &mut Open, data: &[u8], version: u64) -> Outcome {
        for part in data.chunks(CHUNK) {
            loop {
                let room = self.with_stream(o.id, |s| {
                    let fits = s.room() >= (part.len() / FRAME) as u64;
                    if fits {
                        s.insert(o.written, part);
                    }
                    fits
                });
                match room {
                    None => return Outcome::Gone,
                    Some(true) => break,
                    Some(false) => std::thread::sleep(Duration::from_millis(10)),
                }
                if self.withdrawn(o.id, version) {
                    return Outcome::Changed;
                }
            }
            o.written += (part.len() / FRAME) as u64;
        }
        if self.withdrawn(o.id, version) { Outcome::Changed } else { Outcome::Done }
    }

    /// Lets the stream play to its end.
    fn finish(&self, o: &Open, version: u64) -> Outcome {
        loop {
            let ended = {
                if self.stopped() {
                    return Outcome::Gone;
                }
                let mut s = locked(&self.app.stream);
                let Some(a) = s.as_mut().filter(|a| a.from == Origin::Dlna && a.stream.id == o.id) else { return Outcome::Gone };
                a.stream.end = Some(o.written);
                a.reported_end
            };
            if ended {
                return Outcome::Done;
            }
            if self.renderer().is_some_and(|r| r.next_version != version) {
                return Outcome::Changed;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Waits for the announcement of the next track as long as there is audio left. `None` if the
    /// stream came to its end without one.
    fn choose(&self, o: &mut Open, version: &mut u64) -> Option<Media> {
        loop {
            if self.withdrawn(o.id, *version) {
                o.written = self.with_stream(o.id, |s| s.contiguous())?;
            }
            {
                let r = self.renderer()?;
                if r.next_version != *version {
                    *version = r.next_version;
                    if let Some(m) = &r.next {
                        return Some(m.clone());
                    }
                }
            }
            let low = self.with_stream(o.id, |s| {
                let low = s.buffered() < o.format.frame_rate() as u64 / 4 || s.state() == State::Buffering;
                if low {
                    s.end = Some(o.written);
                }
                low
            })?;
            if low {
                let ended = locked(&self.app.stream).as_ref().is_none_or(|a| a.from != Origin::Dlna || a.stream.id != o.id || a.reported_end);
                if ended {
                    return None;
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_is_quiet_at_the_start_and_untouched_at_the_end() {
        assert_eq!((gain_of(100, false), gain_of(0, false), gain_of(100, true)), (FULL, 0, 0));
        assert!((1..100).all(|v| gain_of(v, false) <= gain_of(v + 1, false) && gain_of(v, false) > 0));
        // -31 dB
        assert_eq!(gain_of(30, false), 1769);
    }
}

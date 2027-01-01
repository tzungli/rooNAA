//! What is heard now: title, artist, album and cover, from Roo Bridge, DLNA or Spotify. The web page and the
//! screen show it. Covers are only kept in memory.

use std::collections::VecDeque;
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::net::IpAddr;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};

use crate::dlna::{self, http::HttpFile};
use crate::wire::State;
use crate::{locked, log, App, Origin};

const TICK: Duration = Duration::from_millis(100);
/// Between two songs there may be no stream for a moment.
const KEEP: Duration = Duration::from_millis(2500);
const MAX_COVER: u64 = 16 << 20;
const LONGEST_TEXT: usize = 300;
const TRIES: u32 = 3;
/// Songs that a sender may announce ahead.
const MAX_AHEAD: usize = 8;

/// Where a cover can come from.
#[derive(Debug, Clone)]
pub enum Art {
    Url(String),
    /// From the file that plays.
    Data(Arc<[u8]>),
    /// ID3 tags that begin here or in one of the chunks after it. They are read only if needed.
    /// `texts` says that texts are missing, not only a cover.
    Tags { url: String, at: u64, texts: bool },
}

impl PartialEq for Art {
    fn eq(&self, o: &Self) -> bool {
        match (self, o) {
            (Self::Url(a), Self::Url(b)) => a == b,
            (Self::Data(a), Self::Data(b)) => Arc::ptr_eq(a, b),
            (Self::Tags { url: a, .. }, Self::Tags { url: b, .. }) => a == b,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Song {
    pub title: String,
    pub artist: String,
    pub album: String,
    /// What the source is, for example "FLAC 44.1 kHz / 16 bit". Empty if the sender does not say.
    pub format: String,
    /// In seconds, `None` for live sources.
    pub duration: Option<f64>,
    /// The first one that works is shown.
    pub art: Vec<Art>,
}

/// A song in a stream of Roo Bridge.
#[derive(Debug, Clone)]
pub struct Placed {
    /// First frame of the stream that belongs to it.
    pub from: u64,
    /// Where in the song that frame is. Negative if there is silence before the song.
    position: f64,
    speed: f64,
    pub song: Arc<Song>,
}

/// The message `now_playing`.
#[derive(Deserialize)]
pub struct Announcement {
    pub stream: u32,
    /// Without a number it is valid at once.
    #[serde(default)]
    from: Option<u64>,
    #[serde(default)]
    position_ms: i64,
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default)]
    speed: Option<f64>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    artist: String,
    #[serde(default)]
    album: String,
    #[serde(default)]
    format: String,
    #[serde(default)]
    cover: Option<String>,
}

pub fn clean(s: &str) -> String {
    let text: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).take(LONGEST_TEXT).collect();
    text.trim().to_string()
}

/// Covers for Roo Bridge come from the own network only.
fn is_local_address(url: &str) -> bool {
    dlna::http::Url::parse(url).and_then(|u| u.host.parse::<IpAddr>().ok()).is_some_and(crate::net::is_local)
}

impl Announcement {
    /// The stream begins in the middle of the song.
    pub fn begins_inside(&self) -> bool {
        self.from == Some(0) && self.position_ms > 0
    }

    /// Adds it to what was announced for the stream. It replaces everything from its position on.
    pub fn place(self, played: u64, songs: &mut VecDeque<Placed>) {
        let song = Song {
            title: clean(&self.title),
            artist: clean(&self.artist),
            album: clean(&self.album),
            format: clean(&self.format),
            duration: self.duration_ms.filter(|d| *d > 0).map(|d| d as f64 / 1000.0),
            art: self.cover.filter(|c| c.len() < 2000 && is_local_address(c)).map(Art::Url).into_iter().collect(),
        };
        let from = self.from.unwrap_or(played);
        // Those that are over
        while songs.get(1).is_some_and(|s| s.from <= played) {
            songs.pop_front();
        }
        songs.retain(|s| s.from < from);
        if songs.len() < MAX_AHEAD {
            let speed = self.speed.filter(|s| (0.1..=10.0).contains(s)).unwrap_or(1.0);
            songs.push_back(Placed { from, position: self.position_ms as f64 / 1000.0, speed, song: Arc::new(song) });
        }
    }
}

fn khz(rate: u32) -> String {
    format!("{} kHz", rate as f64 / 1000.0)
}

pub fn dsd_name(rate: u32) -> String {
    let base = if rate % 44_100 == 0 { 44_100 } else { 48_000 };
    format!("DSD{}{}", rate / base, if base == 48_000 { " (48k)" } else { "" })
}

pub fn format_name(dsd: bool, rate: u32, bits: u16) -> String {
    if dsd { dsd_name(rate) } else { format!("{} / {bits} bit", khz(rate)) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Playing,
    Paused,
    /// It is over, or something new begins.
    Between,
}

/// What a source of this device says about itself.
pub struct Heard {
    pub song: Song,
    pub phase: Phase,
    pub position: f64,
    pub next: Option<Song>,
}

/// What the web page and the screen show.
#[derive(Debug, Clone)]
pub struct Shown {
    pub origin: Origin,
    pub song: Arc<Song>,
    /// What comes out of the DAC, if that differs from the source.
    pub output: String,
    pub phase: Phase,
    pub position: f64,
    pub cover: Option<Arc<Cover>>,
    /// The cover is still being fetched.
    pub waiting: bool,
}

#[derive(Debug, PartialEq)]
pub struct Cover {
    pub id: String,
    pub mime: &'static str,
    pub data: Arc<[u8]>,
}

#[derive(Default)]
struct Shelf {
    /// The cover of the song that is heard, then that of the next one.
    wanted: Vec<Vec<Art>>,
    have: Vec<Entry>,
}

struct Entry {
    art: Vec<Art>,
    cover: Option<Arc<Cover>>,
    tags: Tags,
    tries: u32,
    last: Instant,
}

impl Entry {
    fn is_final(&self) -> bool {
        self.cover.is_some() || self.tries >= TRIES
    }
}

#[derive(Default)]
pub struct Now {
    shown: Mutex<Option<Shown>>,
    shelf: Mutex<Shelf>,
    work: Condvar,
}

/// Texts and picture from a file.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Tags {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub picture: Option<Arc<[u8]>>,
}

impl Tags {
    /// The texts fill what the song lacks.
    pub fn complete(&self, song: &mut Song) {
        for (have, tag) in [(&mut song.title, &self.title), (&mut song.artist, &self.artist), (&mut song.album, &self.album)] {
            if have.is_empty() {
                have.clone_from(tag);
            }
        }
    }
}

/// The kind of picture according to its first bytes. Only what is known here is passed on to browsers.
pub fn picture_type(d: &[u8]) -> Option<&'static str> {
    match d {
        [0xff, 0xd8, 0xff, ..] => Some("image/jpeg"),
        [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', ..] => Some("image/png"),
        [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("image/webp"),
        [b'B', b'M', _, _, _, _, 0, 0, 0, 0, ..] => Some("image/bmp"),
        _ => None,
    }
}

fn cover(data: Arc<[u8]>) -> Option<Arc<Cover>> {
    let mime = picture_type(&data)?;
    let mut h = std::hash::DefaultHasher::new();
    data.hash(&mut h);
    Some(Arc::new(Cover { id: format!("{:016x}", h.finish()), mime, data }))
}

fn fetch(url: &str) -> std::io::Result<Vec<u8>> {
    let mut file = HttpFile::open_as(url, Arc::new(AtomicBool::new(false)), "Interactive")?;
    let mut data = Vec::new();
    // No picture is that slow to come, but a server may be
    let until = Instant::now() + Duration::from_secs(30);
    let mut part = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut part)?;
        if n == 0 {
            return Ok(data);
        }
        data.extend_from_slice(&part[..n]);
        if data.len() as u64 > MAX_COVER || Instant::now() > until {
            return Err(std::io::Error::other("the picture is too large"));
        }
    }
}

/// Tries one source after the other. The texts are those of tags that were read on the way.
fn find(art: &[Art]) -> (Option<Arc<Cover>>, Tags) {
    let mut tags = Tags::default();
    let mut found = None;
    for a in art {
        if found.is_some() && !matches!(a, Art::Tags { texts: true, .. }) {
            continue;
        }
        match a {
            Art::Data(d) => found = cover(d.clone()),
            Art::Url(u) => match if u.starts_with("https://") { crate::https::get(u, MAX_COVER) } else { fetch(u) } {
                Ok(d) => found = cover(d.into()),
                Err(e) => log!("cover: {e}"),
            },
            Art::Tags { url, at, .. } => match dlna::read_tags(url, *at) {
                Ok(t) => {
                    if found.is_none() {
                        found = t.picture.clone().and_then(cover);
                    }
                    tags = Tags { picture: None, ..t };
                }
                Err(e) => log!("tags: {e}"),
            },
        }
    }
    (found, tags)
}

/// Fetches the covers. Nothing here is in a hurry, so it runs behind everything else.
pub fn load(app: Arc<App>) {
    crate::system::stay_behind();
    let now = &app.now;
    loop {
        let art = {
            let mut shelf = locked(&now.shelf);
            loop {
                let Shelf { wanted, have } = &mut *shelf;
                have.retain(|e| wanted.contains(&e.art));
                let due = |art: &&Vec<Art>| match have.iter().find(|e| e.art == **art) {
                    None => true,
                    Some(e) => !e.is_final() && e.last.elapsed() > Duration::from_secs(3),
                };
                if let Some(a) = wanted.iter().find(due) {
                    break a.clone();
                }
                shelf = now.work.wait_timeout(shelf, Duration::from_secs(1)).unwrap_or_else(|e| e.into_inner()).0;
            }
        };
        let (cover, tags) = std::panic::catch_unwind(|| find(&art)).unwrap_or_default();
        let mut shelf = locked(&now.shelf);
        let tries = match shelf.have.iter().position(|e| e.art == art) {
            Some(i) => shelf.have.remove(i).tries + 1,
            None => 1,
        };
        shelf.have.push(Entry { art, cover, tags, tries, last: Instant::now() });
    }
}

impl Now {
    pub fn shown(&self) -> Option<Shown> {
        locked(&self.shown).clone()
    }

    pub fn cover(&self, id: &str) -> Option<Arc<Cover>> {
        locked(&self.shown).as_ref().and_then(|s| s.cover.clone()).filter(|c| c.id == id)
    }

    /// What is on the shelf for this song: the cover, whether to wait for one, and texts from tags.
    fn look_up(&self, song: &mut Arc<Song>) -> (Option<Arc<Cover>>, bool) {
        if song.art.is_empty() {
            return (None, false);
        }
        let shelf = locked(&self.shelf);
        match shelf.have.iter().find(|e| e.art == song.art) {
            Some(e) => {
                if e.tags != Tags::default() {
                    let mut s = Song::clone(song);
                    e.tags.complete(&mut s);
                    *song = Arc::new(s);
                }
                (e.cover.clone(), false)
            }
            None => (None, true),
        }
    }

    pub fn status(&self) -> Value {
        self.shown().map_or(Value::Null, |s| {
            json!({
                "title": s.song.title, "artist": s.song.artist, "album": s.song.album, "format": s.song.format, "output": s.output,
                "position_s": s.position, "duration_s": s.song.duration,
                "cover": s.cover.map(|c| c.id.clone()), "waiting": s.waiting,
            })
        })
    }
}

/// The song that is heard and the one that follows.
struct Found {
    shown: Shown,
    next: Option<Arc<Song>>,
}

fn look(app: &App) -> Option<Found> {
    let stream = locked(&app.stream).as_ref().map(|a| {
        let s = &a.stream;
        let phase = match s.state() {
            State::Playing => Phase::Playing,
            State::Paused => Phase::Paused,
            _ => Phase::Between,
        };
        let at = a.songs.iter().rposition(|p| p.from <= s.played).unwrap_or(0);
        let placed = (a.songs.get(at).cloned(), a.songs.get(at + 1).map(|n| n.song.clone()));
        let source = format_name(s.format.encoding.is_dsd(), s.format.rate, a.bits);
        let up = a.upsampling.as_ref().map(|u| {
            let f = u.0.target.format;
            if f.encoding.is_dsd() { dsd_name(f.rate) } else { khz(f.rate) }
        });
        (a.from, (phase, s.state() == State::Ended), placed, s.played, s.format.frame_rate(), source, up)
    });
    if let Some((Origin::Bridge, (phase, ended), (placed, next), played, rate, source, up)) = stream {
        // It stays open after its end, until the next one comes
        if ended {
            return None;
        }
        let (position, mut song) = match placed {
            Some(p) => (p.position + played.saturating_sub(p.from) as f64 / rate as f64 * p.speed, p.song),
            // An older rooPlayer
            None => (played as f64 / rate as f64, Arc::default()),
        };
        // The player may have changed the format itself
        let output = up.or_else(|| (!song.format.is_empty() && !song.format.contains(&source)).then(|| source.clone())).unwrap_or_default();
        if song.format.is_empty() {
            song = Arc::new(Song { format: source, ..Song::clone(&song) });
        }
        let position = song.duration.map_or(position, |d| position.min(d)).max(0.0);
        return Some(Found { shown: Shown { origin: Origin::Bridge, song, output, phase, position, cover: None, waiting: false }, next });
    }
    // The one that has the DAC, otherwise the one that is about to get it or keeps its place
    let (origin, d) = match stream {
        Some((Origin::Spotify, ..)) => (Origin::Spotify, app.spotify_song()?),
        Some((Origin::Local, ..)) => (Origin::Local, app.local_song()?),
        Some((Origin::Uac2, ..)) => (Origin::Uac2, app.uac2_song()?),
        Some((Origin::Loopback, ..)) => (Origin::Loopback, app.loopback_song()?),
        Some(_) => (Origin::Dlna, app.dlna_song()?),
        None => match app.local_song() {
            Some(d) => (Origin::Local, d),
            None => match app.dlna_song() {
                Some(d) => (Origin::Dlna, d),
                None => (Origin::Spotify, app.spotify_song()?),
            },
        },
    };
    let output = match stream {
        Some((Origin::Spotify, .., up)) => up.unwrap_or_default(),
        Some((_, _, _, _, _, source, up)) => up.or_else(|| (!d.song.format.ends_with(&source)).then_some(source)).unwrap_or_default(),
        None => String::new(),
    };
    Some(Found { shown: Shown { origin, song: Arc::new(d.song), output, phase: d.phase, position: d.position, cover: None, waiting: false }, next: d.next.map(Arc::new) })
}

/// Follows what is heard. This thread has normal priority, because it holds the lock of the stream
/// for a moment, which the audio needs as well.
pub fn follow(app: Arc<App>) {
    let mut seen = Instant::now();
    loop {
        std::thread::sleep(TICK);
        let Some(mut f) = look(&app) else {
            if seen.elapsed() > KEEP {
                locked(&app.now.shown).take();
                set_wanted(&app.now, Vec::new());
            }
            continue;
        };
        seen = Instant::now();
        let wanted = [Some(&f.shown.song), f.next.as_ref()].into_iter().flatten().map(|s| s.art.clone()).filter(|a| !a.is_empty()).collect();
        set_wanted(&app.now, wanted);
        (f.shown.cover, f.shown.waiting) = app.now.look_up(&mut f.shown.song);
        *locked(&app.now.shown) = Some(f.shown);
    }
}

fn set_wanted(now: &Now, wanted: Vec<Vec<Art>>) {
    let mut shelf = locked(&now.shelf);
    if shelf.wanted != wanted {
        shelf.wanted = wanted;
        now.work.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn say(v: Value) -> Announcement {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn a_newer_announcement_replaces_what_would_follow() {
        let mut songs = VecDeque::new();
        let titles = |s: &VecDeque<Placed>| s.iter().map(|p| (p.from, p.song.title.clone())).collect::<Vec<_>>();
        say(json!({ "stream": 1, "from": 0, "title": " A\n", "cover": "http://192.168.1.2:39840/c.jpg", "future": 1 })).place(0, &mut songs);
        say(json!({ "stream": 1, "from": 1000, "title": "B" })).place(500, &mut songs);
        say(json!({ "stream": 1, "from": 1000, "title": "C" })).place(600, &mut songs);
        assert_eq!(titles(&songs), [(0, "A".into()), (1000, "C".into())]);
        assert_eq!(songs[0].song.art.len(), 1);
        // A live source that begins another title
        say(json!({ "stream": 1, "title": "D", "cover": "http://example.com/c.jpg" })).place(1500, &mut songs);
        assert_eq!(titles(&songs), [(1000, "C".into()), (1500, "D".into())]);
        assert!(songs[1].song.art.is_empty(), "only addresses of the own network");
        for n in 0..100u64 {
            say(json!({ "stream": 1, "from": 2000 + n })).place(1500, &mut songs);
        }
        assert!(songs.len() <= MAX_AHEAD);
    }

    #[test]
    fn formats_are_named_as_people_know_them() {
        assert_eq!(format_name(false, 44_100, 16), "44.1 kHz / 16 bit");
        assert_eq!((format_name(true, 22_579_200, 1), dsd_name(3_072_000)), ("DSD512".into(), "DSD64 (48k)".into()));
    }

    #[test]
    fn only_pictures_are_covers() {
        assert_eq!(cover(b"\xff\xd8\xff\xe0abc".to_vec().into()).unwrap().mime, "image/jpeg");
        assert!(cover(b"<svg onload=x>".to_vec().into()).is_none() && cover(Vec::new().into()).is_none());
    }
}

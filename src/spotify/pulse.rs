//! The sound system that Soloist plays to: the part of the PulseAudio protocol that a player needs, for
//! the unchanged client library of PulseAudio. It hands the audio to the same kind of stream as every
//! other input. More is only asked for when the DAC has taken some, so the DAC's clock sets the pace and
//! nothing has to be resampled.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::stream::{Encoding, Format, Stream};
use crate::wire::State;
use crate::{locked, log, App, Origin};

/// The version of the protocol. Newer clients adapt to it.
const VERSION: u32 = 32;
const NONE: u32 = u32::MAX;
/// What is kept here, whatever the client asks for: enough for a busy moment, and soon played.
const LEAST_MS: u64 = 1000;
const MOST_MS: u64 = 2000;
const START_MS: u64 = 300;
const LARGEST_PACKET: usize = 1 << 20;
const SINK: &str = "roonaa";
const FULL_VOLUME: u32 = 0x10000;
/// Bytes of a frame in the stream.
const FRAME: usize = 8;

mod command {
    pub const ERROR: u32 = 0;
    pub const REPLY: u32 = 2;
    pub const CREATE_PLAYBACK_STREAM: u32 = 3;
    pub const DELETE_PLAYBACK_STREAM: u32 = 4;
    pub const AUTH: u32 = 8;
    pub const SET_CLIENT_NAME: u32 = 9;
    pub const LOOKUP_SINK: u32 = 10;
    pub const DRAIN_PLAYBACK_STREAM: u32 = 12;
    pub const STAT: u32 = 13;
    pub const GET_PLAYBACK_LATENCY: u32 = 14;
    pub const GET_SERVER_INFO: u32 = 20;
    pub const GET_SINK_INFO: u32 = 21;
    pub const GET_SINK_INFO_LIST: u32 = 22;
    pub const GET_SOURCE_INFO_LIST: u32 = 24;
    pub const GET_MODULE_INFO_LIST: u32 = 26;
    pub const GET_CLIENT_INFO_LIST: u32 = 28;
    pub const GET_SINK_INPUT_INFO: u32 = 29;
    pub const GET_SINK_INPUT_INFO_LIST: u32 = 30;
    pub const GET_SOURCE_OUTPUT_INFO_LIST: u32 = 32;
    pub const GET_SAMPLE_INFO_LIST: u32 = 34;
    pub const SUBSCRIBE: u32 = 35;
    pub const SET_SINK_INPUT_VOLUME: u32 = 37;
    pub const CORK_PLAYBACK_STREAM: u32 = 41;
    pub const FLUSH_PLAYBACK_STREAM: u32 = 42;
    pub const TRIGGER_PLAYBACK_STREAM: u32 = 43;
    pub const SET_PLAYBACK_STREAM_NAME: u32 = 46;
    pub const PREBUF_PLAYBACK_STREAM: u32 = 60;
    pub const REQUEST: u32 = 61;
    pub const UNDERFLOW: u32 = 63;
    pub const SUBSCRIBE_EVENT: u32 = 66;
    pub const SET_SINK_INPUT_MUTE: u32 = 69;
    pub const SET_PLAYBACK_STREAM_BUFFER_ATTR: u32 = 72;
    pub const UPDATE_PLAYBACK_STREAM_SAMPLE_RATE: u32 = 74;
    pub const UPDATE_PLAYBACK_STREAM_PROPLIST: u32 = 81;
    pub const UPDATE_CLIENT_PROPLIST: u32 = 82;
    pub const REMOVE_PLAYBACK_STREAM_PROPLIST: u32 = 84;
    pub const REMOVE_CLIENT_PROPLIST: u32 = 85;
    pub const STARTED: u32 = 86;
}

mod error {
    pub const INVALID: u32 = 3;
    pub const NO_ENTITY: u32 = 5;
    pub const NOT_SUPPORTED: u32 = 19;
}

/// Values with their types, as the protocol writes them.
#[derive(Default)]
struct Message(Vec<u8>);

impl Message {
    fn new(command: u32, tag: u32) -> Self {
        Self::default().u32(command).u32(tag)
    }

    fn put(mut self, tag: u8, data: &[u8]) -> Self {
        self.0.push(tag);
        self.0.extend_from_slice(data);
        self
    }

    fn u32(self, v: u32) -> Self {
        self.put(b'L', &v.to_be_bytes())
    }

    fn u8(self, v: u8) -> Self {
        self.put(b'B', &[v])
    }

    fn bool(self, v: bool) -> Self {
        self.put(if v { b'1' } else { b'0' }, &[])
    }

    fn u64(self, v: u64) -> Self {
        self.put(b'R', &v.to_be_bytes())
    }

    fn i64(self, v: i64) -> Self {
        self.put(b'r', &v.to_be_bytes())
    }

    fn us(self, v: u64) -> Self {
        self.put(b'U', &v.to_be_bytes())
    }

    fn time(self, t: (u32, u32)) -> Self {
        self.put(b'T', &[t.0.to_be_bytes(), t.1.to_be_bytes()].concat())
    }

    fn text(self, s: &str) -> Self {
        self.put(b't', &[s.as_bytes(), &[0]].concat())
    }

    fn no_text(self) -> Self {
        self.put(b'N', &[])
    }

    fn spec(self, s: &Spec) -> Self {
        self.put(b'a', &[&[s.format, s.channels][..], &s.rate.to_be_bytes()].concat())
    }

    fn map(self, channels: u8) -> Self {
        // Mono, or left and right
        self.put(b'm', if channels == 1 { &[1, 0] } else { &[2, 1, 2] })
    }

    fn volumes(self, channels: u8, v: u32) -> Self {
        let data: Vec<u8> = [channels].into_iter().chain((0..channels).flat_map(|_| v.to_be_bytes())).collect();
        self.put(b'v', &data)
    }

    fn no_properties(self) -> Self {
        self.put(b'P', b"N")
    }

    /// PCM without further properties.
    fn encoding(self) -> Self {
        self.put(b'f', &[b'B', 1]).no_properties()
    }
}

/// Reads such values. Every mistake ends the connection.
struct Reader<'a>(&'a [u8]);

type Read1<T> = Result<T, &'static str>;
const BROKEN: &str = "damaged message";

impl<'a> Reader<'a> {
    fn bytes(&mut self, n: usize) -> Read1<&'a [u8]> {
        if self.0.len() < n {
            return Err(BROKEN);
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }

    fn tag(&mut self, t: u8) -> Read1<()> {
        if self.bytes(1)?[0] == t { Ok(()) } else { Err(BROKEN) }
    }

    fn be(&mut self) -> Read1<u32> {
        Ok(u32::from_be_bytes(self.bytes(4)?.try_into().map_err(|_| BROKEN)?))
    }

    fn u32(&mut self) -> Read1<u32> {
        self.tag(b'L')?;
        self.be()
    }

    fn u8(&mut self) -> Read1<u8> {
        self.tag(b'B')?;
        Ok(self.bytes(1)?[0])
    }

    fn bool(&mut self) -> Read1<bool> {
        match self.bytes(1)?[0] {
            b'1' => Ok(true),
            b'0' => Ok(false),
            _ => Err(BROKEN),
        }
    }

    fn time(&mut self) -> Read1<(u32, u32)> {
        self.tag(b'T')?;
        Ok((self.be()?, self.be()?))
    }

    fn text(&mut self) -> Read1<Option<String>> {
        match self.bytes(1)?[0] {
            b'N' => Ok(None),
            b't' => {
                let n = self.0.iter().position(|b| *b == 0).ok_or(BROKEN)?;
                let s = String::from_utf8_lossy(self.bytes(n)?).into_owned();
                self.bytes(1)?;
                Ok(Some(s))
            }
            _ => Err(BROKEN),
        }
    }

    fn spec(&mut self) -> Read1<Spec> {
        self.tag(b'a')?;
        let b = self.bytes(2)?;
        Ok(Spec { format: b[0], channels: b[1], rate: self.be()? })
    }

    fn map(&mut self) -> Read1<()> {
        self.tag(b'm')?;
        let n = self.bytes(1)?[0];
        self.bytes(n as usize).map(|_| ())
    }

    /// The loudest channel.
    fn volumes(&mut self) -> Read1<u32> {
        self.tag(b'v')?;
        let n = self.bytes(1)?[0];
        (0..n).try_fold(0, |most, _| Ok(self.be()?.max(most)))
    }

    fn properties(&mut self) -> Read1<Vec<(String, Vec<u8>)>> {
        self.tag(b'P')?;
        let mut all = Vec::new();
        while let Some(key) = self.text()? {
            let n = self.u32()?;
            self.tag(b'x')?;
            if self.be()? != n {
                return Err(BROKEN);
            }
            all.push((key, self.bytes(n as usize)?.to_vec()));
        }
        Ok(all)
    }

    /// The samples of an extended description, if it is PCM and complete.
    fn encoding(&mut self) -> Read1<Option<Spec>> {
        self.tag(b'f')?;
        let kind = self.u8()?;
        let all = self.properties()?;
        let get = |name: &str| {
            let v = &all.iter().find(|p| p.0 == name)?.1;
            Some(String::from_utf8_lossy(v).trim_matches(['\0', '"']).to_string())
        };
        let spec = || {
            let format = match get("format.sample_format")?.as_str() {
                "s16le" => 3,
                "float32le" => 5,
                "s32le" => 7,
                "s24le" => 9,
                _ => return None,
            };
            Some(Spec { format, channels: get("format.channels")?.parse().ok()?, rate: get("format.rate")?.parse().ok()? })
        };
        Ok(if kind == 1 { spec() } else { None })
    }
}

/// How the client's samples look.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Spec {
    format: u8,
    channels: u8,
    rate: u32,
}

impl Spec {
    fn sample_bytes(&self) -> usize {
        match self.format {
            3 => 2,
            9 => 3,
            _ => 4,
        }
    }

    fn frame_bytes(&self) -> usize {
        self.sample_bytes() * self.channels as usize
    }

    fn is_supported(&self) -> bool {
        matches!(self.format, 3 | 5 | 7 | 9) && matches!(self.channels, 1 | 2) && (8000..=768_000).contains(&self.rate)
    }

    /// Whole frames as 32-bit stereo. A sample of up to 24 bits keeps its value.
    fn convert(&self, data: &[u8], out: &mut Vec<u8>) {
        let sample = |b: &[u8]| match self.format {
            3 => [0, 0, b[0], b[1]],
            9 => [0, b[0], b[1], b[2]],
            7 => [b[0], b[1], b[2], b[3]],
            // Stops at the largest value by itself, and silences what is no number
            _ => ((f32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64 * 2_147_483_648.0).round() as i32).to_le_bytes(),
        };
        let n = self.sample_bytes();
        for f in data.chunks_exact(self.frame_bytes()) {
            let left = sample(&f[..n]);
            out.extend_from_slice(&left);
            out.extend_from_slice(&if self.channels == 2 { sample(&f[n..]) } else { left });
        }
    }
}

type Socket = Arc<Mutex<UnixStream>>;

fn send(socket: &Socket, m: Message) {
    let mut packet = Vec::with_capacity(20 + m.0.len());
    for v in [m.0.len() as u32, NONE, 0, 0, 0] {
        packet.extend_from_slice(&v.to_be_bytes());
    }
    packet.extend_from_slice(&m.0);
    // A connection that broke is noticed where it is read
    let _ = locked(socket).write_all(&packet);
}

/// One stream of the client. All lengths are in frames.
struct Voice {
    connection: u64,
    index: u32,
    socket: Socket,
    spec: Spec,
    target: u64,
    least: u64,
    /// The beginning of a frame whose rest comes with the next packet.
    rest: Vec<u8>,
    corked: bool,
    /// Asked for and not here yet.
    asked: u64,
    /// Audio that waits for the DAC, as long as there is no stream.
    waiting: Vec<u8>,
    /// What belongs to this voice in `App::stream`.
    stream: Option<u32>,
    /// Frames in that stream, and those of the streams before it.
    written: u64,
    before: u64,
    drain: Option<u32>,
    volume: u32,
    muted: bool,
    /// Something else has the DAC. Only an explicit start may take it back.
    blocked: bool,
    /// The next stream begins in the middle of a song.
    soft: bool,
    underruns: u32,
    playing: bool,
    started: bool,
}

impl Voice {
    fn on_stream<T>(&self, app: &App, f: impl FnOnce(&mut crate::Active) -> T) -> Option<T> {
        let id = self.stream?;
        locked(&app.stream).as_mut().filter(|a| a.from == Origin::Spotify && a.stream.id == id).map(f)
    }

    fn held(&self, app: &App) -> u64 {
        (self.waiting.len() / FRAME) as u64 + self.on_stream(app, |a| a.stream.buffered()).unwrap_or(0)
    }

    /// Begins to play, if nothing more important does.
    fn claim(&mut self, app: &Arc<App>) {
        if self.corked || self.stream.is_some() || self.blocked {
            return;
        }
        let rate = self.spec.rate as u64;
        let id = app.spotify.sink.next.fetch_add(1, Ordering::Relaxed);
        let mut stream = Stream::new(id, Format { encoding: Encoding::S32Le, rate: self.spec.rate, channels: 2 }, rate * (MOST_MS + 1000) / 1000, (rate * START_MS / 1000).min(self.target / 2));
        if self.soft {
            stream.begin_softly();
        }
        stream.insert(0, &self.waiting);
        let written = (self.waiting.len() / FRAME) as u64;
        match app.begin(Origin::Spotify, stream, 32, false, |_| ()) {
            Ok(()) => {
                (self.stream, self.written, self.underruns, self.playing) = (Some(id), written, 0, false);
                (self.soft, self.started) = (false, false);
                self.waiting.clear();
                *locked(&app.spotify.sink.failure) = None;
            }
            Err(code) => {
                log!("Spotify: cannot play: {code}");
                *locked(&app.spotify.sink.failure) = Some(code);
                self.block(app);
            }
        }
    }

    fn block(&mut self, app: &App) {
        self.blocked = true;
        self.soft = true;
        self.waiting.clear();
        self.before += self.written;
        (self.stream, self.written) = (None, 0);
        self.answer_drain();
        app.spotify.sink.blocked.store(true, Ordering::Relaxed);
    }

    /// Takes what is in the stream away. It fades out if it is heard.
    fn leave(&mut self, app: &App) {
        if let Some(id) = self.stream.take() {
            let mut s = locked(&app.stream);
            if let Some(a) = s.as_ref().filter(|a| a.from == Origin::Spotify && a.stream.id == id) {
                self.before += a.stream.read_position();
                app.replace_stream(&mut s, None);
            }
        }
        self.written = 0;
    }

    fn write(&mut self, app: &Arc<App>, data: &[u8]) {
        let whole = std::mem::take(&mut self.rest);
        let joined;
        let data = if whole.is_empty() { data } else { joined = [&whole, data].concat(); &joined };
        let fb = self.spec.frame_bytes();
        let n = data.len() / fb;
        self.rest = data[n * fb..].to_vec();
        self.asked = self.asked.saturating_sub(n as u64);
        if self.blocked {
            return;
        }
        let mut frames = Vec::with_capacity(n * FRAME);
        self.spec.convert(&data[..n * fb], &mut frames);
        // After a drain the stream may be over
        let written = self.written;
        let taken = self.on_stream(app, |a| {
            let open = a.stream.end.is_none() || a.stream.reopen();
            if open {
                a.stream.insert(written, &frames);
            }
            open
        });
        if taken == Some(true) {
            self.written += n as u64;
            // More came after all
            self.answer_drain();
            return;
        }
        if taken == Some(false) {
            self.leave(app);
        }
        let room = (self.spec.rate as u64 * MOST_MS / 1000) as usize * FRAME;
        frames.truncate(room.saturating_sub(self.waiting.len()));
        self.waiting.extend_from_slice(&frames);
        self.claim(app);
    }

    fn cork(&mut self, app: &Arc<App>, on: bool) {
        if self.corked == on {
            return;
        }
        self.corked = on;
        if on {
            self.on_stream(app, |a| a.stream.paused = true);
            return;
        }
        self.blocked = false;
        if self.on_stream(app, |a| a.stream.paused = false).is_none() {
            self.stream = None;
            self.claim(app);
        }
    }

    fn flush(&mut self, app: &Arc<App>) {
        self.waiting.clear();
        self.rest.clear();
        if self.held(app) > 0 || self.on_stream(app, |a| a.stream.is_sounding()) == Some(true) {
            self.leave(app);
            self.soft = true;
        }
        self.answer_drain();
    }

    fn answer_drain(&mut self) {
        if let Some(tag) = self.drain.take() {
            send(&self.socket, Message::new(command::REPLY, tag));
        }
    }

    /// Asks for what fits, and tells what happened.
    fn tick(&mut self, app: &Arc<App>) {
        let index = self.index;
        let say = |command: u32| Message::new(command, NONE).u32(index);
        if self.stream.is_some() {
            let now = self.on_stream(app, |a| (a.stream.state(), a.stream.underruns, a.reported_end));
            let Some((state, underruns, ended)) = now else {
                if locked(&app.spotify.sink.failure).is_none() {
                    log!("Spotify: something else plays now");
                }
                self.block(app);
                return;
            };
            if state == State::Playing && !self.playing {
                self.playing = true;
                if !std::mem::replace(&mut self.started, true) || underruns == self.underruns {
                    send(&self.socket, say(command::STARTED));
                }
            }
            if underruns != self.underruns {
                (self.underruns, self.playing) = (underruns, false);
                send(&self.socket, say(command::UNDERFLOW).i64((self.position(app).0 * self.spec.frame_bytes() as u64) as i64));
            }
            if ended {
                self.before += self.written;
                (self.stream, self.written) = (None, 0);
                self.answer_drain();
            }
        } else if self.waiting.is_empty() {
            self.answer_drain();
        } else {
            self.claim(app);
        }
        if self.blocked || self.drain.is_some() {
            return;
        }
        let missing = self.target.saturating_sub(self.held(app) + self.asked);
        if missing >= self.least {
            self.asked += missing;
            send(&self.socket, say(command::REQUEST).u32((missing as usize * self.spec.frame_bytes()) as u32));
        }
    }

    /// Frames that were taken from here, frames that came in, and how many of those that were taken are
    /// not heard yet.
    fn position(&self, app: &App) -> (u64, u64, u64) {
        let waiting = (self.waiting.len() / FRAME) as u64;
        let (read, played) = self.on_stream(app, |a| (a.stream.read_position(), a.stream.played)).unwrap_or((0, 0));
        (self.before + read, self.before + self.written + waiting, read.saturating_sub(played))
    }

    fn us(&self, frames: u64) -> u64 {
        frames * 1_000_000 / self.spec.rate as u64
    }

    /// The lengths as the client counts them.
    fn attributes(&self, m: Message) -> Message {
        let fb = self.spec.frame_bytes() as u32;
        let target = self.target as u32 * fb;
        m.u32(target * 2).u32(target).u32(target / 2).u32(self.least as u32 * fb)
    }

    /// `u32::MAX` asks for the usual length.
    fn set_lengths(&mut self, target: u32, least: u32) {
        let (rate, fb) = (self.spec.rate as u64, self.spec.frame_bytes() as u64);
        self.target = (if target == NONE { 0 } else { target as u64 / fb }).clamp(rate * LEAST_MS / 1000, rate * MOST_MS / 1000);
        self.least = (if least == NONE { 0 } else { least as u64 / fb }).clamp(rate / 100, self.target / 4);
    }
}

pub struct Sink {
    voices: Mutex<Vec<Voice>>,
    next: AtomicU32,
    connections: AtomicU64,
    /// What is applied now, 16.16 fixed point.
    pub gain: AtomicU32,
    /// Why the DAC did not take the stream.
    pub failure: Mutex<Option<&'static str>>,
    /// Soloist has to be told that it is not heard.
    pub blocked: AtomicBool,
    pub stop: AtomicBool,
}

impl Default for Sink {
    fn default() -> Self {
        Self {
            voices: Default::default(),
            next: AtomicU32::new(1),
            connections: AtomicU64::new(0),
            gain: AtomicU32::new(0),
            failure: Default::default(),
            blocked: AtomicBool::new(false),
            stop: AtomicBool::new(false),
        }
    }
}

/// What the client does right now.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Activity {
    /// A stream is there and not paused.
    pub open: bool,
    pub blocked: bool,
    /// Audio is here.
    pub fed: bool,
    /// Set by the client, 1 leaves the samples as they are.
    pub gain: f64,
}

impl Sink {
    pub fn activity(&self, app: &App) -> Activity {
        let voices = locked(&self.voices);
        let Some(v) = voices.iter().rev().find(|v| !v.corked).or(voices.last()) else { return Activity { gain: 1.0, ..Default::default() } };
        let gain = if v.muted { 0.0 } else { (v.volume.min(FULL_VOLUME) as f64 / FULL_VOLUME as f64).powi(3) };
        Activity { open: !v.corked, blocked: v.blocked, fed: v.held(app) > 0, gain }
    }

    /// To be called every few milliseconds while Soloist runs.
    pub fn tick(&self, app: &Arc<App>) {
        for v in locked(&self.voices).iter_mut() {
            v.tick(app);
        }
    }

    fn close(&self, app: &App, which: impl Fn(&Voice) -> bool) -> bool {
        let mut voices = locked(&self.voices);
        let before = voices.len();
        voices.retain_mut(|v| {
            let gone = which(v);
            if gone {
                v.leave(app);
            }
            !gone
        });
        voices.len() != before
    }
}

/// Talks to one client until it leaves.
pub fn serve(app: &Arc<App>, socket: UnixStream) {
    crate::system::prefer();
    let sink = &app.spotify.sink;
    let connection = sink.connections.fetch_add(1, Ordering::Relaxed);
    let result = (|| -> Result<(), String> {
        socket.set_write_timeout(Some(Duration::from_secs(2))).map_err(|e| e.to_string())?;
        socket.set_read_timeout(Some(Duration::from_millis(500))).map_err(|e| e.to_string())?;
        let out = Arc::new(Mutex::new(socket.try_clone().map_err(|e| e.to_string())?));
        let mut client = Client { app: app.clone(), connection, socket: out, welcome: false, subscribed: false };
        let mut input = Input { socket, buffer: Vec::new() };
        loop {
            let Some(head) = input.take(20, &sink.stop)? else { return Ok(()) };
            let word = |i: usize| u32::from_be_bytes([head[i * 4], head[i * 4 + 1], head[i * 4 + 2], head[i * 4 + 3]]);
            let (length, channel, flags) = (word(0) as usize, word(1), word(4));
            if length > LARGEST_PACKET || flags & 0xF000_0000 != 0 {
                return Err("a packet that was not agreed on".into());
            }
            let Some(data) = input.take(length, &sink.stop)? else { return Ok(()) };
            if channel == NONE {
                client.obey(&data)?;
            } else if let Some(v) = locked(&sink.voices).iter_mut().find(|v| (v.connection, v.index) == (connection, channel)) {
                v.write(app, &data);
            }
        }
    })();
    if let Err(e) = result {
        log!("Spotify: audio connection closed: {e}");
    }
    sink.close(app, |v| v.connection == connection);
}

struct Input {
    socket: UnixStream,
    buffer: Vec<u8>,
}

impl Input {
    /// `None` at the end.
    fn take(&mut self, n: usize, stop: &AtomicBool) -> Result<Option<Vec<u8>>, String> {
        let mut part = [0; 64 * 1024];
        while self.buffer.len() < n {
            if stop.load(Ordering::Relaxed) {
                return Ok(None);
            }
            match self.socket.read(&mut part) {
                Ok(0) => return Ok(None),
                Ok(k) => self.buffer.extend_from_slice(&part[..k]),
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted) => {}
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => return Ok(None),
                Err(e) => return Err(e.to_string()),
            }
        }
        let rest = self.buffer.split_off(n);
        Ok(Some(std::mem::replace(&mut self.buffer, rest)))
    }
}

struct Client {
    app: Arc<App>,
    connection: u64,
    socket: Socket,
    welcome: bool,
    subscribed: bool,
}

/// What the client sees as its sound card.
fn sink_spec(app: &App) -> Spec {
    let rate = locked(&app.playing).as_ref().filter(|p| !p.native_dsd && !p.dop).map_or(44_100, |p| p.rate);
    Spec { format: 7, channels: 2, rate }
}

impl Client {
    fn obey(&mut self, data: &[u8]) -> Result<(), String> {
        let mut r = Reader(data);
        let (command, tag) = (r.u32()?, r.u32()?);
        if !self.welcome && command != command::AUTH {
            return Err("no greeting".into());
        }
        match self.answer(command, tag, &mut r) {
            Ok(Some(m)) => send(&self.socket, m),
            Ok(None) => {}
            Err(Wrong::Broken(e)) => return Err(e.into()),
            Err(Wrong::Refused(code)) => send(&self.socket, Message::new(command::ERROR, tag).u32(code)),
        }
        Ok(())
    }

    fn with_voice<T>(&self, index: u32, f: impl FnOnce(&mut Voice) -> T) -> Result<T, Wrong> {
        let mut voices = locked(&self.app.spotify.sink.voices);
        let v = voices.iter_mut().find(|v| (v.connection, v.index) == (self.connection, index)).ok_or(Wrong::Refused(error::NO_ENTITY))?;
        Ok(f(v))
    }

    fn answer(&mut self, command: u32, tag: u32, r: &mut Reader) -> Result<Option<Message>, Wrong> {
        let app = self.app.clone();
        let ok = Message::new(command::REPLY, tag);
        Ok(Some(match command {
            command::AUTH => {
                if r.u32()? & 0xFFFF < VERSION {
                    return Err(Wrong::Refused(error::NOT_SUPPORTED));
                }
                self.welcome = true;
                // Without the flags for shared memory: all audio comes through the socket
                ok.u32(VERSION)
            }
            command::SET_CLIENT_NAME => ok.u32(self.connection as u32),
            command::GET_SERVER_INFO => ok.text("rooNAA").text(crate::VERSION).text("").text("rooNAA").spec(&sink_spec(&app)).text(SINK).no_text().u32(0).map(2),
            command::LOOKUP_SINK => ok.u32(0),
            command::GET_SINK_INFO | command::GET_SINK_INFO_LIST => self.describe_sink(ok),
            command::GET_SINK_INPUT_INFO => {
                let index = r.u32()?;
                self.with_voice(index, |v| describe_voice(ok, v, self.connection))?
            }
            command::GET_SINK_INPUT_INFO_LIST => locked(&app.spotify.sink.voices).iter().fold(ok, |m, v| describe_voice(m, v, v.connection)),
            command::GET_SOURCE_INFO_LIST | command::GET_MODULE_INFO_LIST | command::GET_CLIENT_INFO_LIST | command::GET_SOURCE_OUTPUT_INFO_LIST | command::GET_SAMPLE_INFO_LIST => ok,
            command::STAT => (0..5).fold(ok, |m, _| m.u32(0)),
            command::SUBSCRIBE => {
                self.subscribed = r.u32()? & 4 != 0;
                ok
            }
            command::SET_PLAYBACK_STREAM_NAME | command::UPDATE_PLAYBACK_STREAM_PROPLIST | command::UPDATE_CLIENT_PROPLIST | command::REMOVE_PLAYBACK_STREAM_PROPLIST | command::REMOVE_CLIENT_PROPLIST => ok,
            command::CREATE_PLAYBACK_STREAM => self.create(ok, r)?,
            command::DELETE_PLAYBACK_STREAM => {
                let index = r.u32()?;
                if !app.spotify.sink.close(&app, |v| (v.connection, v.index) == (self.connection, index)) {
                    return Err(Wrong::Refused(error::NO_ENTITY));
                }
                ok
            }
            command::CORK_PLAYBACK_STREAM => {
                let (index, on) = (r.u32()?, r.bool()?);
                self.with_voice(index, |v| v.cork(&app, on))?;
                ok
            }
            command::FLUSH_PLAYBACK_STREAM => {
                self.with_voice(r.u32()?, |v| v.flush(&app))?;
                ok
            }
            command::TRIGGER_PLAYBACK_STREAM => {
                self.with_voice(r.u32()?, |v| v.on_stream(&app, |a| a.stream.start_frames = 1))?;
                ok
            }
            command::PREBUF_PLAYBACK_STREAM => {
                self.with_voice(r.u32()?, |_| ())?;
                ok
            }
            command::DRAIN_PLAYBACK_STREAM => {
                self.with_voice(r.u32()?, |v| {
                    v.answer_drain();
                    v.drain = Some(tag);
                    let written = v.written;
                    v.on_stream(&app, |a| a.stream.end = Some(written));
                })?;
                return Ok(None);
            }
            command::GET_PLAYBACK_LATENCY => {
                let (index, asked) = (r.u32()?, r.time()?);
                let ((read, written, behind), us, playing, fb) = self.with_voice(index, |v| {
                    let p = v.position(&app);
                    (p, v.us(p.2), v.playing && !v.corked, v.spec.frame_bytes() as u64)
                })?;
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
                ok.us(us).us(0).bool(playing).time(asked).time((now.as_secs() as u32, now.subsec_micros()))
                    .i64((written * fb) as i64).i64((read * fb) as i64).u64(0).u64(if playing { read.saturating_sub(behind) * fb } else { 0 })
            }
            command::SET_PLAYBACK_STREAM_BUFFER_ATTR => {
                let (index, _, target, _, least) = (r.u32()?, r.u32()?, r.u32()?, r.u32()?, r.u32()?);
                self.with_voice(index, |v| {
                    v.set_lengths(target, least);
                    v.attributes(ok)
                })?.us(0)
            }
            command::UPDATE_PLAYBACK_STREAM_SAMPLE_RATE => return Err(Wrong::Refused(error::NOT_SUPPORTED)),
            command::SET_SINK_INPUT_VOLUME => {
                let (index, volume) = (r.u32()?, r.volumes()?);
                self.with_voice(index, |v| v.volume = volume)?;
                self.tell_change(index);
                ok
            }
            command::SET_SINK_INPUT_MUTE => {
                let (index, muted) = (r.u32()?, r.bool()?);
                self.with_voice(index, |v| v.muted = muted)?;
                self.tell_change(index);
                ok
            }
            _ => return Err(Wrong::Refused(error::NOT_SUPPORTED)),
        }))
    }

    /// Programs that set a volume may wait for this.
    fn tell_change(&self, index: u32) {
        if self.subscribed {
            const SINK_INPUT_CHANGED: u32 = 0x12;
            send(&self.socket, Message::new(command::SUBSCRIBE_EVENT, NONE).u32(SINK_INPUT_CHANGED).u32(index));
        }
    }

    fn create(&self, ok: Message, r: &mut Reader) -> Result<Message, Wrong> {
        let mut spec = r.spec()?;
        r.map()?;
        (r.u32()?, r.text()?, r.u32()?);
        let corked = r.bool()?;
        let (target, _, least, _) = (r.u32()?, r.u32()?, r.u32()?, r.u32()?);
        let volume = r.volumes()?;
        for _ in 0..7 {
            r.bool()?;
        }
        let muted = r.bool()?;
        (r.bool()?, r.properties()?);
        let volume_set = r.bool()?;
        r.bool()?;
        let muted_set = r.bool()?;
        for _ in 0..4 {
            r.bool()?;
        }
        for _ in 0..r.u8()? {
            if let Some(s) = r.encoding()? {
                spec = s;
            }
        }
        if !spec.is_supported() {
            log!("Spotify: audio format {} with {} channels and {} Hz is not supported", spec.format, spec.channels, spec.rate);
            return Err(Wrong::Refused(if spec.channels == 0 { error::INVALID } else { error::NOT_SUPPORTED }));
        }
        let sink = &self.app.spotify.sink;
        let index = sink.next.fetch_add(1, Ordering::Relaxed);
        let mut v = Voice {
            connection: self.connection,
            index,
            socket: self.socket.clone(),
            spec,
            target: 0,
            least: 0,
            rest: Vec::new(),
            corked,
            asked: 0,
            waiting: Vec::new(),
            stream: None,
            written: 0,
            before: 0,
            drain: None,
            volume: if volume_set { volume } else { FULL_VOLUME },
            muted: muted_set && muted,
            blocked: false,
            soft: false,
            underruns: 0,
            playing: false,
            started: false,
        };
        v.set_lengths(target, least);
        v.asked = v.target;
        log!("Spotify: audio with {} Hz, format {}, {} ms kept", spec.rate, spec.format, v.target * 1000 / spec.rate as u64);
        let m = ok.u32(index).u32(index).u32((v.asked as usize * spec.frame_bytes()) as u32);
        let m = v.attributes(m).spec(&spec).map(spec.channels).u32(0).text(SINK).bool(false).us(0).encoding();
        locked(&sink.voices).push(v);
        Ok(m)
    }

    fn describe_sink(&self, m: Message) -> Message {
        const RUNNING: u32 = 0;
        const HARDWARE_WITH_LATENCY: u32 = 6;
        m.u32(0).text(SINK).text("rooNAA").spec(&sink_spec(&self.app)).map(2).u32(NONE).volumes(2, FULL_VOLUME).bool(false).u32(NONE).no_text()
            .us(0).text("rooNAA").u32(HARDWARE_WITH_LATENCY).no_properties().us(0)
            .put(b'V', &FULL_VOLUME.to_be_bytes()).u32(RUNNING).u32(FULL_VOLUME + 1).u32(NONE).u32(0).no_text().u8(1).encoding()
    }
}

fn describe_voice(m: Message, v: &Voice, connection: u64) -> Message {
    m.u32(v.index).text("Spotify").u32(NONE).u32(connection as u32).u32(0).spec(&v.spec).map(v.spec.channels).volumes(v.spec.channels, v.volume)
        .us(0).us(0).no_text().text("rooNAA").bool(v.muted).no_properties().bool(v.corked).bool(true).bool(true).encoding()
}

enum Wrong {
    Broken(&'static str),
    Refused(u32),
}

impl From<&'static str> for Wrong {
    fn from(e: &'static str) -> Self {
        Self::Broken(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_keep_their_value() {
        let run = |format, channels, data: &[u8]| {
            let mut out = Vec::new();
            Spec { format, channels, rate: 44_100 }.convert(data, &mut out);
            out.chunks(4).map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect::<Vec<_>>()
        };
        // Every 24-bit value has an exact counterpart in the client's format
        for v in [0, 1, -1, 8_388_607, -8_388_608, 1_234_567] {
            let f = (v as f32 / 8_388_608.0).to_le_bytes();
            assert_eq!(run(5, 2, &[f, f].concat()), [v << 8, v << 8]);
        }
        let f = |v: f32| v.to_le_bytes();
        assert_eq!(run(5, 2, &[f(1.5), f(-7.0), f(f32::NAN), f(1.0)].concat()), [i32::MAX, i32::MIN, 0, i32::MAX]);
        assert_eq!(run(3, 1, &[1, 2]), [0x0201_0000, 0x0201_0000]);
        assert_eq!(run(9, 2, &[1, 2, 3, 4, 5, 6]), [0x0302_0100, 0x0605_0400]);
    }

    #[test]
    fn damaged_messages_are_refused() {
        let m = Message::default().u32(5).text("a").spec(&Spec { format: 5, channels: 2, rate: 48_000 }).0;
        let mut r = Reader(&m);
        assert_eq!((r.u32(), r.text()), (Ok(5), Ok(Some("a".into()))));
        assert_eq!(r.spec().unwrap().rate, 48_000);
        for n in 0..m.len() {
            let mut r = Reader(&m[..n]);
            assert!(r.u32().and_then(|_| r.text()).and_then(|_| r.spec()).is_err());
        }
        assert!(Reader(b"Pt a\0").properties().is_err());
        assert!(Reader(b"v\xff\0\0").volumes().is_err());
    }
}

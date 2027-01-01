//! The TCP side: one JSON object per line. Opens and closes streams.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};

use crate::audio::is_exact;
use crate::link::Level;
use crate::remote::Action;
use crate::settings::Link;
use crate::stream::{Encoding, Format, Stream};
use crate::{locked, log, Active, App, Origin};

const SILENCE: Duration = Duration::from_secs(8);
/// How long a stream waits for a sender that lost its connection.
const RESUME: Duration = Duration::from_secs(15);
const MAX_LINE: u64 = 64 * 1024;
const MAX_BUFFER_BYTES: u64 = 96 << 20;

#[derive(Default)]
pub struct Control {
    session: Mutex<Option<Session>>,
    connections: AtomicUsize,
    next: AtomicU64,
}

struct Session {
    token: u64,
    /// Differs for every connection of the session.
    connection: u64,
    name: String,
    peer: IpAddr,
    socket: Option<TcpStream>,
    lost_at: Option<Instant>,
    /// What the sender can be asked for. Older ones do not tell.
    actions: Option<Vec<Action>>,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    Hello { versions: Vec<u8>, #[serde(default)] name: String, #[serde(default)] resume: Option<String> },
    Open(Open),
    Pause { stream: u32 },
    Resume { stream: u32 },
    /// The stream has this many frames in total. Without a number it goes on after all.
    End { stream: u32, frames: Option<u64> },
    /// Volume for PCM as 16.16 fixed point, 65536 leaves the samples untouched.
    Gain { gain: u32 },
    Close { stream: u32 },
    /// What the display shows from a position of the stream on. There is no answer.
    NowPlaying(crate::now::Announcement),
    /// What the sender would do now if it was asked with `control`. There is no answer.
    Controls { actions: Vec<Value> },
    /// The person changed the buffer in the sender. The new `transport` is the answer.
    SetBuffer { ms: Option<u32>, auto: Option<bool>, max_ms: Option<u32> },
    Ping {},
}

#[derive(Deserialize)]
struct Open {
    stream: u32,
    encoding: String,
    rate: u32,
    channels: u16,
    #[serde(default)]
    bits: u16,
    /// Audio to collect before the first sample is played.
    #[serde(default)]
    start_ms: u32,
    /// What the sender will keep here at most.
    #[serde(default)]
    buffer_ms: u32,
}

pub fn random() -> u64 {
    let mut b = [0u8; 8];
    let _ = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b));
    u64::from_le_bytes(b)
}

impl App {
    fn tell(&self, message: &Value) {
        let socket = locked(&self.control.session).as_ref().and_then(|s| s.socket.as_ref()?.try_clone().ok());
        if let Some(mut s) = socket {
            let _ = s.write_all(format!("{message}\n").as_bytes());
        }
    }

    /// From the playing thread, which must not wait for the network.
    fn tell_later(self: &Arc<Self>, message: Value) {
        let app = self.clone();
        std::thread::spawn(move || app.tell(&message));
    }

    pub fn notify_end(self: &Arc<Self>, stream: u32) {
        self.tell_later(json!({ "op": "ended", "stream": stream }));
    }

    /// The DAC does not take the stream any more.
    pub fn fail_stream(self: &Arc<Self>, code: &'static str) {
        if let Some(a) = locked(&self.stream).take() {
            log!("stream {} failed: {code}", a.stream.id);
            match a.from {
                Origin::Bridge => self.tell_failed(a.stream.id, code),
                Origin::Dlna => *locked(&self.dlna.failure) = Some(code),
                Origin::Spotify => *locked(&self.spotify.sink.failure) = Some(code),
                Origin::Local => *locked(&self.local.failure) = Some(crate::local::LocalError { code, detail: code.into() }),
                Origin::Uac2 => self.uac2.set_failure(code),
                Origin::Loopback => {}
            }
        }
    }

    pub fn tell_failed(self: &Arc<Self>, stream: u32, code: &str) {
        self.tell_later(json!({ "op": "failed", "stream": stream, "code": code }));
    }

    pub fn caps_changed(self: &Arc<Self>) {
        self.tell_later(json!({ "op": "device", "receiver": crate::net::describe(self) }));
    }

    pub fn link(&self) -> Link {
        let wifi = self.wifi.active();
        Link { max_mtu: if wifi { self.max_mtu.min(1500) } else { self.max_mtu }, wifi }
    }

    /// The settings with what they came from, so that the sender can show and change it.
    fn transport_message(&self) -> Value {
        let (link, s) = (self.link(), locked(&self.settings).clone());
        let mut t = serde_json::to_value(s.for_sender(link)).unwrap_or_default();
        t["buffer_set_ms"] = json!(s.transport.buffer_ms);
        t["buffer_now_ms"] = json!(s.buffer_ms(link));
        t
    }

    pub fn transport_changed(&self) {
        let immediate = {
            let s = locked(&self.settings);
            s.transport.single_packet && !self.link().wifi
        };
        crate::system::set_rx_immediate(immediate);
        self.tell(&json!({ "op": "transport", "transport": self.transport_message() }));
        if let Some(a) = locked(&self.stream).as_mut() {
            a.net.forget_intervals();
        }
    }

    pub fn sender(&self) -> Option<(String, String)> {
        locked(&self.control.session).as_ref().filter(|s| s.socket.is_some()).map(|s| (s.name.clone(), s.peer.to_string()))
    }

    /// `None` if the sender does not know the buttons, empty while it is not there.
    pub fn sender_actions(&self) -> Option<Vec<Action>> {
        locked(&self.control.session).as_ref().filter(|s| s.socket.is_some()).map_or(Some(Vec::new()), |s| s.actions.clone())
    }

    pub fn ask_sender(&self, action: Action) {
        self.tell(&json!({ "op": "control", "action": action }));
    }

    fn open_stream(self: &Arc<Self>, session: u64, peer: IpAddr, o: &Open) -> Result<Value, &'static str> {
        let encoding = Encoding::parse(&o.encoding).ok_or("encoding")?;
        let format = Format { encoding, rate: o.rate, channels: o.channels };
        let bits = if encoding.is_dsd() { 1 } else if o.bits == 0 { encoding.sample_bytes() as u16 * 8 } else { o.bits };
        let (plan, upsampling) = self.choose(Origin::Bridge, true, &format, bits)?;
        let exact = upsampling.is_none() && is_exact(&plan, bits);
        let rate = format.frame_rate() as u64;
        let (wanted, most) = {
            let link = self.link();
            let s = locked(&self.settings);
            (s.for_sender(link).buffer_ms, if s.transport.buffer_auto { (s.transport.buffer_max_ms + s.usb_buffer_ms) as u64 } else { 0 })
        };
        // Room for a sender that sends somewhat too much, and for a buffer that grows
        let cap = (rate * (o.buffer_ms.clamp(50, 10_000) as u64 * 2 + 500).max(most * 3 / 2) / 1000).min(MAX_BUFFER_BYTES / format.frame_bytes() as u64);
        let stream = Stream::new(o.stream, format, cap, rate * o.start_ms as u64 / 1000);
        let active = Active {
            from: Origin::Bridge,
            rooplayer: true,
            stream,
            plan,
            upsampling,
            restart: false,
            bits,
            session,
            peer,
            reply_to: None,
            net: Default::default(),
            silence: 0,
            reported_end: false,
            level: Level::of(o.buffer_ms > 0 && o.buffer_ms < wanted),
            songs: Default::default(),
        };
        self.replace_stream(&mut locked(&self.stream), Some(active));
        log!("stream {}: {} {} Hz as {} {}", o.stream, o.encoding, o.rate, plan.format.name(), if plan.dop { "DoP" } else { "" });
        Ok(json!({
            "op": "opened", "stream": o.stream, "device_format": plan.format.name(), "device_rate": plan.rate,
            "dop": plan.dop, "exact": exact, "capacity": cap,
        }))
    }

    fn with_stream(&self, id: u32, f: impl FnOnce(&mut Active)) -> Option<Value> {
        match locked(&self.stream).as_mut().filter(|a| a.from == Origin::Bridge && a.stream.id == id) {
            Some(a) => {
                f(a);
                None
            }
            None => Some(json!({ "op": "error", "stream": id, "code": "no_stream" })),
        }
    }
}

pub fn serve(app: Arc<App>, port: u16) {
    let watched = app.clone();
    std::thread::spawn(move || forget_lost_senders(watched));
    let listener = loop {
        match TcpListener::bind(("0.0.0.0", port)) {
            Ok(l) => break crate::system::small_segments(l),
            Err(e) => log!("TCP {port} is not available: {e}"),
        }
        std::thread::sleep(Duration::from_secs(1));
    };
    for socket in listener.incoming().flatten() {
        let Ok(peer) = socket.peer_addr() else { continue };
        if !crate::net::is_local(peer.ip()) || app.control.connections.fetch_add(1, Ordering::SeqCst) >= 8 {
            app.control.connections.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        let app = app.clone();
        std::thread::spawn(move || {
            let connection = app.control.next.fetch_add(1, Ordering::SeqCst) + 1;
            if let Err(e) = talk(&app, socket, peer.ip(), connection) {
                log!("sender {}: {e}", peer.ip());
            }
            if let Some(s) = locked(&app.control.session).as_mut().filter(|s| s.connection == connection) {
                s.socket = None;
                s.lost_at = Some(Instant::now());
            }
            app.control.connections.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

fn forget_lost_senders(app: Arc<App>) {
    loop {
        std::thread::sleep(Duration::from_millis(500));
        let mut session = locked(&app.control.session);
        let Some(token) = session.as_ref().filter(|s| s.lost_at.is_some_and(|t| t.elapsed() > RESUME)).map(|s| s.token) else { continue };
        *session = None;
        drop(session);
        let mut stream = locked(&app.stream);
        if stream.as_ref().is_some_and(|a| a.from == Origin::Bridge && a.session == token) {
            log!("the sender did not come back");
            app.replace_stream(&mut stream, None);
        }
    }
}

fn greet(app: &App, socket: &TcpStream, peer: IpAddr, connection: u64, r: Request) -> Result<(u64, Value), &'static str> {
    let Request::Hello { versions, name, resume } = r else { return Err("hello_expected") };
    if !versions.contains(&crate::wire::VERSION) {
        return Err("version");
    }
    let mut session = locked(&app.control.session);
    let resume = resume.and_then(|r| u64::from_str_radix(&r, 16).ok());
    let resumed = session.as_ref().is_some_and(|s| Some(s.token) == resume && s.peer == peer);
    if !resumed && session.is_some() && session.as_ref().is_some_and(|s| s.socket.is_some()) && locked(&app.stream).as_ref().is_some_and(|a| a.from == Origin::Bridge) {
        return Err("busy");
    }
    let actions = session.as_ref().filter(|_| resumed).and_then(|s| s.actions.clone());
    let token = if resumed { resume.unwrap_or_default() } else { random() };
    if let Some(old) = session.as_ref().and_then(|s| s.socket.as_ref()) {
        let _ = old.shutdown(std::net::Shutdown::Both);
    }
    if !resumed {
        app.gain.store(65536, Ordering::SeqCst);
        let mut stream = locked(&app.stream);
        if stream.as_ref().is_some_and(|a| a.from == Origin::Bridge) {
            app.replace_stream(&mut stream, None);
        }
    }
    let name: String = name.chars().filter(|c| !c.is_control()).take(60).collect();
    log!("sender {name} ({peer}) {}", if resumed { "is back" } else { "connected" });
    *session = Some(Session { token, connection, name, peer, socket: socket.try_clone().ok(), lost_at: None, actions });
    drop(session);
    let welcome = json!({
        "op": "welcome", "version": crate::wire::VERSION, "session": format!("{token:016x}"), "resumed": resumed,
        "receiver": crate::net::describe(app), "transport": app.transport_message(),
    });
    Ok((token, welcome))
}

fn talk(app: &Arc<App>, socket: TcpStream, peer: IpAddr, connection: u64) -> std::io::Result<()> {
    socket.set_nodelay(true)?;
    socket.set_read_timeout(Some(SILENCE))?;
    socket.set_write_timeout(Some(Duration::from_secs(2)))?;
    let mut writer = socket.try_clone()?;
    let mut reader = BufReader::new(socket.try_clone()?);
    let mut token = None;
    loop {
        let mut line = Vec::new();
        if (&mut reader).take(MAX_LINE).read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        let answer = match (serde_json::from_slice::<Request>(&line), token) {
            (Ok(r), None) => match greet(app, &socket, peer, connection, r) {
                Ok((t, welcome)) => {
                    token = Some(t);
                    Some(welcome)
                }
                Err(code) => {
                    writer.write_all(format!("{}\n", json!({ "op": "error", "code": code })).as_bytes())?;
                    return Ok(());
                }
            },
            // Newer senders may ask for things this version does not know
            (Err(e), _) => Some(json!({ "op": "error", "code": "request", "detail": e.to_string() })),
            (Ok(r), Some(t)) => match r {
                Request::Open(o) => Some(app.open_stream(t, peer, &o).unwrap_or_else(|code| json!({ "op": "error", "stream": o.stream, "code": code }))),
                Request::Pause { stream } => app.with_stream(stream, |a| a.stream.paused = true),
                Request::Resume { stream } => app.with_stream(stream, |a| a.stream.paused = false),
                Request::End { stream, frames } => {
                    let mut ended = false;
                    let missing = app.with_stream(stream, |a| {
                        ended = a.stream.is_closed();
                        if !ended {
                            a.stream.end = frames;
                        }
                    });
                    Some(missing.unwrap_or_else(|| json!({ "op": "end_set", "stream": stream, "frames": frames, "ended": ended })))
                }
                Request::Gain { gain } => {
                    app.gain.store(gain.min(65536), Ordering::SeqCst);
                    None
                }
                Request::NowPlaying(n) => {
                    // The stream may just have been replaced, which is no reason to answer
                    app.with_stream(n.stream, |a| {
                        if n.begins_inside() {
                            a.stream.begin_softly();
                        }
                        n.place(a.stream.played, &mut a.songs)
                    });
                    None
                }
                Request::Close { stream } => {
                    let mut s = locked(&app.stream);
                    if s.as_ref().is_some_and(|a| a.from == Origin::Bridge && a.stream.id == stream) {
                        app.replace_stream(&mut s, None);
                    }
                    None
                }
                Request::Controls { actions } => {
                    // Later versions may know more of them
                    let known = actions.iter().filter_map(|a| Action::parse(a.as_str()?)).collect();
                    if let Some(s) = locked(&app.control.session).as_mut().filter(|s| s.connection == connection) {
                        s.actions = Some(known);
                    }
                    None
                }
                Request::SetBuffer { ms, auto, max_ms } => {
                    let all = [("buffer_ms", json!(ms)), ("buffer_auto", json!(auto)), ("buffer_max_ms", json!(max_ms))];
                    let given: serde_json::Map<_, _> = all.into_iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k.to_string(), v)).collect();
                    match crate::web::change_settings(app, json!({ "transport": given })) {
                        Ok(_) => None,
                        Err(e) => Some(json!({ "op": "error", "code": "request", "detail": e })),
                    }
                }
                Request::Ping {} => {
                    let (lost, resent) = locked(&app.stream).as_ref().filter(|a| a.from == Origin::Bridge).map_or((0, 0), |a| (a.net.lost, a.net.resent));
                    Some(json!({ "op": "pong", "link": app.link_quality(), "lost": lost, "resent": resent }))
                }
                Request::Hello { .. } => Some(json!({ "op": "error", "code": "request" })),
            },
        };
        if let Some(a) = answer {
            writer.write_all(format!("{a}\n").as_bytes())?;
        }
    }
}

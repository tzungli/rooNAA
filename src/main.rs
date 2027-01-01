//! rooNAA: receives audio over the Roo Bridge protocol and gives it to a USB DAC.

mod alsa;
mod audio;
mod control;
mod dlna;
mod dsp;
pub mod forward;
mod https;
mod link;
mod local;
mod mdns;
mod naa;
mod net;
mod network;
mod now;
mod remote;
mod roon;
mod screen;
mod settings;
mod spotify;
mod stream;
mod system;
mod uac2;
mod update;
mod web;
mod wire;

use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Instant;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

static LOG: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());
static STARTED: OnceLock<Instant> = OnceLock::new();

pub fn write_log(text: String) {
    let line = format!("{:>9.3} {text}", now_us() as f64 / 1e6);
    eprintln!("{line}");
    system::keep_line(&line);
    let mut log = locked(&LOG);
    if log.len() >= 500 {
        log.pop_front();
    }
    log.push_back(line);
}

/// If the program had stopped by itself, its last lines tell why.
fn recall_log() {
    if let Some(old) = system::kept_lines() {
        let mut log = locked(&LOG);
        log.push_back("the program had stopped and was started again. Before that:".into());
        log.extend(old.lines().rev().take(80).collect::<Vec<_>>().into_iter().rev().map(|l| format!("  | {l}")));
        log.push_back(String::new());
    }
}

pub fn read_log() -> String {
    locked(&LOG).iter().map(|l| format!("{l}\n")).collect()
}

#[macro_export]
macro_rules! log {
    ($($a:tt)*) => { $crate::write_log(format!($($a)*)) };
}

pub fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn now_us() -> u64 {
    STARTED.get_or_init(Instant::now).elapsed().as_micros() as u64
}

/// Who plays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Bridge,
    Dlna,
    Spotify,
    Local,
    Uac2,
    Loopback,
}

/// An open stream and everything that belongs to it.
pub struct Active {
    pub from: Origin,
    /// The source is rooPlayer, over Roo Bridge or as a DLNA app.
    pub rooplayer: bool,
    pub stream: stream::Stream,
    pub plan: audio::Plan,
    /// `None` if the samples go to the DAC as they are.
    pub upsampling: Option<dsp::Handle>,
    /// The DAC has to begin again, because this stream now comes in another form.
    pub restart: bool,
    /// Significant bits of the source.
    pub bits: u16,
    pub session: u64,
    pub peer: IpAddr,
    /// Where the audio comes from; reports go there.
    pub reply_to: Option<SocketAddr>,
    pub net: net::NetStats,
    /// Silent frames written since the last frame of audio.
    pub silence: u64,
    pub reported_end: bool,
    pub level: link::Level,
    /// Told by rooPlayer, in the order of their places in the stream.
    pub songs: VecDeque<now::Placed>,
}

impl Active {
    /// `true` while rooPlayer plays. Paused or finished, it does not keep the DAC.
    pub fn is_bridge_playing(&self) -> bool {
        self.from == Origin::Bridge && matches!(self.stream.state(), wire::State::Buffering | wire::State::Playing)
    }

    /// What the DAC's thread gets.
    pub fn encoding(&self) -> stream::Encoding {
        self.upsampling.as_ref().map_or(self.stream.format.encoding, |u| u.0.target.format.encoding)
    }
}

pub struct App {
    pub id: String,
    pub model: String,
    pub max_mtu: u16,
    pub settings: Mutex<settings::Settings>,
    pub device: Mutex<Option<audio::Device>>,
    pub stream: Mutex<Option<Active>>,
    /// What was replaced or stopped while it was heard, until it has become silent.
    pub leaving: Mutex<Option<Active>>,
    pub playing: Mutex<Option<audio::Playing>>,
    pub control: control::Control,
    pub rescan: AtomicBool,
    pub release_dac: AtomicBool,
    pub dlna: dlna::Dlna,
    pub spotify: spotify::Spotify,
    pub uac2: uac2::Uac2,
    pub loopback: forward::loopback_in::Loopback,
    pub naa: naa::HqpNaa,
    pub roon: roon::RoonBridge,
    pub local: local::Local,
    pub now: now::Now,
    pub screen: screen::Screen,
    /// How fast this device can calculate, if that was measured.
    pub speeds: Mutex<Option<dsp::speed::Report>>,
    pub speed_test: dsp::speed::Test,
    /// Volume of Roo Bridge, 16.16 fixed point.
    pub gain: AtomicU32,
    pub xruns: AtomicU64,
    pub bad_packets: AtomicU64,
    pub wifi: network::Wifi,
    pub update: update::Update,
}

impl App {
    /// Ends what plays, and begins something else if there is anything. The cut makes no click.
    pub fn replace_stream(&self, now: &mut Option<Active>, new: Option<Active>) {
        if let Some(mut a) = std::mem::replace(now, new) {
            // Native DSD can only be cut
            if a.stream.is_sounding() && (a.upsampling.is_some() || !a.stream.format.encoding.is_dsd()) {
                a.stream.paused = true;
                *locked(&self.leaving) = Some(a);
            }
        }
    }

    /// Immediately stops any active rooNAA stream and releases the USB DAC (bypassing `release_after_s`).
    /// Used for "last-in wins" handoff to HQPlayer NAA or Roon Bridge.
    pub fn yield_dac_now(self: &Arc<Self>) {
        self.local_stop();
        {
            let mut now = locked(&self.stream);
            if let Some(a) = now.as_ref().filter(|a| a.from == Origin::Bridge && a.stream.state() != wire::State::Ended) {
                self.tell_failed(a.stream.id, "taken_over");
            }
            *now = None;
        }
        *locked(&self.leaving) = None;
        self.release_dac.store(true, Ordering::SeqCst);
    }

    /// Gives the DAC to a stream that this device fills itself (last-in wins, including taking over
    /// from an active Roo Bridge stream). `ready` is called just before, with `true` if something else had the DAC.
    pub fn begin(self: &Arc<Self>, from: Origin, stream: stream::Stream, bits: u16, rooplayer: bool, ready: impl FnOnce(bool)) -> Result<(), &'static str> {
        let (plan, upsampling) = self.choose(from, rooplayer, &stream.format, 32)?;
        let mut now = locked(&self.stream);
        if let Some(a) = now.as_ref().filter(|a| a.from == Origin::Bridge && a.stream.state() != wire::State::Ended) {
            log!("{from:?}: takes the DAC from rooPlayer (last-in wins)");
            self.tell_failed(a.stream.id, "taken_over");
        }
        ready(now.as_ref().is_none_or(|a| a.from != from));
        let new = Active {
            from,
            rooplayer,
            stream,
            plan,
            upsampling,
            restart: false,
            bits,
            session: 0,
            peer: IpAddr::from([127, 0, 0, 1]),
            reply_to: None,
            net: Default::default(),
            silence: 0,
            reported_end: false,
            level: Default::default(),
            songs: Default::default(),
        };
        self.replace_stream(&mut now, Some(new));
        Ok(())
    }

    /// The volume that belongs to a source, 16.16 fixed point.
    pub fn volume_of(&self, from: Origin) -> &AtomicU32 {
        match from {
            Origin::Bridge => &self.gain,
            Origin::Dlna => &self.dlna.gain,
            Origin::Spotify => &self.spotify.sink.gain,
            Origin::Local => &self.local.gain,
            Origin::Uac2 => &self.uac2.gain,
            Origin::Loopback => &self.loopback.gain,
        }
    }

    pub fn count_xrun(&self) {
        self.xruns.fetch_add(1, Ordering::Relaxed);
        log!("the DAC ran out of data");
    }

    pub fn caps(&self) -> Option<(String, audio::Caps)> {
        let dsd = locked(&self.settings).dsd;
        locked(&self.device).as_ref().map(|d| (d.name.clone(), d.caps(dsd)))
    }
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--check") {
        std::process::exit(if update::self_check() { 0 } else { 1 });
    }
    now_us();
    recall_log();
    update::settle();
    system::lock_memory();
    system::full_clock();
    // Everything here is needed all the time, so a mistake restarts the program. Only a damaged file
    // or picture may end the thread that decodes it.
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |p| {
        report(p);
        log!("{p}");
        if !matches!(std::thread::current().name(), Some("dlna-decode" | "local-play" | "cover" | "screen")) {
            std::process::abort();
        }
    }));
    let settings = system::load_settings();
    system::apply_leds(settings.leds_off);
    if settings.dummy_dac {
        system::apply_dummy_dac(true);
    }
    if settings.network.jumbo {
        network::load_jumbo_driver();
    }
    let max_mtu = system::raise_mtu(settings.network.jumbo);
    let wifi = settings.wifi.enabled && system::wifi_power(&settings);
    if settings.transport.single_packet && !wifi {
        system::set_rx_immediate(true);
    }
    let model = system::model();
    let app = Arc::new(App {
        id: system::network_card().0,
        speeds: Mutex::new(dsp::speed::load(&model)),
        speed_test: Default::default(),
        model,
        max_mtu,
        dlna: dlna::Dlna::new(settings.dlna.start_volume),
        spotify: Default::default(),
        uac2: Default::default(),
        loopback: Default::default(),
        naa: Default::default(),
        roon: Default::default(),
        local: Default::default(),
        now: Default::default(),
        screen: Default::default(),
        settings: Mutex::new(settings),
        device: Mutex::new(None),
        stream: Mutex::new(None),
        leaving: Mutex::new(None),
        playing: Mutex::new(None),
        control: control::Control::default(),
        rescan: AtomicBool::new(true),
        release_dac: AtomicBool::new(false),
        gain: AtomicU32::new(65536),
        xruns: AtomicU64::new(0),
        bad_packets: AtomicU64::new(0),
        wifi: Default::default(),
        update: Default::default(),
    });
    log!("rooNAA {VERSION} on {}, {}, packets up to {max_mtu} bytes", app.model, app.id);

    let port = std::env::var("ROONA_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(wire::PORT);
    let web_port = std::env::var("ROONA_WEB_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(80);
    let start = |name: &str, f: Box<dyn FnOnce(Arc<App>) + Send>| {
        let app = app.clone();
        std::thread::Builder::new().name(name.into()).spawn(move || f(app)).expect("threads can be started");
    };
    start("dac", Box::new(audio::play));
    start("devices", Box::new(audio::watch_devices));
    start("control", Box::new(move |a| control::serve(a, port)));
    start("web", Box::new(move |a| web::serve(a, web_port)));
    start("dlna", Box::new(dlna::supervise));
    start("dlna-events", Box::new(dlna::upnp::send_events));
    start("dlna-search", Box::new(move |a| dlna::upnp::announce(a, web_port)));
    start("spotify", Box::new(spotify::supervise));
    start("uac2", Box::new(uac2::supervise));
    start("loopback-in", Box::new(forward::loopback_in::supervise));
    start("naa", Box::new(naa::supervise));
    start("roon", Box::new(roon::supervise));
    start("local-play", Box::new(local::supervise));
    start("local-watch", Box::new(local::watch));
    start("now", Box::new(now::follow));
    start("cover", Box::new(now::load));
    start("screen", Box::new(screen::run));
    start("update", Box::new(move |a| update::run(a, web_port)));
    if system::on_device() {
        start("mdns", Box::new(mdns::serve));
        if wifi {
            start("wifi", Box::new(network::supervise));
        }
    }
    net::receive(app, port);
}

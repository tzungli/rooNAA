//! Everything that can be changed on the web page.

use std::net::Ipv4Addr;

use serde::{Deserialize, Serialize};

use crate::dsp::filter::Filter;
use crate::dsp::modulator::Kind;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DsdMode {
    /// Native where the DAC can, otherwise DoP.
    Auto,
    Dop,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Pacing {
    /// One full packet at a time, evenly spread.
    Auto,
    /// A group of packets every `interval_us`.
    Fixed,
    /// Like `Fixed`, with a different interval each time.
    Random,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Timing {
    /// The sender keeps a processor core busy to hit the moment.
    Precise,
    /// The sender sleeps between packets.
    Light,
}

/// How the sender should send. It gets this when it connects and on every change.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Transport {
    pub pacing: Pacing,
    /// When true (with `Pacing::Fixed`, wired only), sends at most one micro-packet per `interval_us`
    /// cycle and switches the wired NIC to 1-packet-per-IRQ immediate mode.
    pub single_packet: bool,
    pub interval_us: u32,
    /// Lower end for `Pacing::Random`.
    pub interval_min_us: u32,
    /// Never send more often than this, but in groups.
    pub limit_us: u32,
    /// Largest IP packet.
    pub mtu: u16,
    pub buffer_ms: u32,
    /// Longer by itself when the audio comes too irregularly, up to `buffer_max_ms`.
    pub buffer_auto: bool,
    pub buffer_max_ms: u32,
    /// The length it has grown to, 0 if it has not.
    pub buffer_grown_ms: u32,
    /// How often this device reports.
    pub info_us: u32,
    /// Additional time before the first packet of a stream.
    pub start_delay_ms: u32,
    pub timing: Timing,
    /// Processor of the sending computer for the sending thread, -1 for any.
    pub sender_cpu: i32,
}

impl Default for Transport {
    fn default() -> Self {
        Self {
            pacing: Pacing::Auto,
            single_packet: false,
            interval_us: 1000,
            interval_min_us: 300,
            limit_us: 200,
            mtu: 1500,
            buffer_ms: 500,
            buffer_auto: true,
            buffer_max_ms: 2000,
            buffer_grown_ms: 0,
            info_us: 20_000,
            start_delay_ms: 0,
            timing: Timing::Precise,
            sender_cpu: -1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Network {
    pub fixed: bool,
    pub address: String,
    pub prefix: u8,
    pub gateway: String,
    /// Packets of up to 9000 bytes on the wired connection.
    pub jumbo: bool,
}

/// Only used while no cable is plugged in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WifiSettings {
    pub enabled: bool,
    /// Decides which channels are allowed.
    pub country: String,
    pub ssid: String,
    /// Made of name and password, empty for an open network. It never leaves this device.
    pub key: String,
}

impl Default for WifiSettings {
    fn default() -> Self {
        Self { enabled: false, country: "TW".into(), ssid: String::new(), key: String::new() }
    }
}

/// The connection to the sender, as far as it changes what the sender is told.
#[derive(Debug, Clone, Copy)]
pub struct Link {
    pub max_mtu: u16,
    pub wifi: bool,
}

/// Wi-Fi stops for longer than a cable does.
const LEAST_BUFFER_WIFI_MS: u32 = 2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VolumeMode {
    /// The control app sets it.
    Variable,
    /// Always full, for a volume that is set at the DAC or amplifier.
    Fixed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Dlna {
    pub enabled: bool,
    pub volume: VolumeMode,
    /// 0 to 100, after this device was switched on.
    pub start_volume: u8,
}

impl Default for Dlna {
    fn default() -> Self {
        Self { enabled: true, volume: VolumeMode::Variable, start_volume: 30 }
    }
}

/// Spotify's own adjustment of quiet and loud songs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Normalization {
    Off,
    Quiet,
    Normal,
    Loud,
}

impl Normalization {
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Quiet => "quiet",
            Self::Normal => "normal",
            Self::Loud => "loud",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpotifySettings {
    pub enabled: bool,
    /// Whether the settings for upsampling also count for Spotify.
    pub upsampling: bool,
    pub volume: VolumeMode,
    /// 0 to 100, whenever Soloist starts.
    pub start_volume: u8,
    pub normalization: Normalization,
}

impl Default for SpotifySettings {
    fn default() -> Self {
        Self { enabled: false, upsampling: false, volume: VolumeMode::Variable, start_volume: 30, normalization: Normalization::Off }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Every sample goes to the DAC as it came.
    Off,
    Pcm,
    Dsd,
}

/// Which DSD is made of a source of 48 kHz.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Family {
    /// Multiples of 48 kHz, if the DAC says that it takes them.
    Own,
    /// Always multiples of 44.1 kHz.
    Cd,
}

/// For PCM of 44.1 and 48 kHz only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Upsampling {
    pub mode: Mode,
    /// Times the source's rate: 2, 4 or 8.
    pub pcm: u32,
    /// 64 to 512.
    pub dsd: u32,
    pub family: Family,
    pub filter: Filter,
    pub modulator: Kind,
    /// How much quieter, so that peaks between the samples still fit.
    pub headroom_db: f32,
}

impl Default for Upsampling {
    fn default() -> Self {
        Self { mode: Mode::Off, pcm: 8, dsd: 256, family: Family::Own, filter: Filter::RooGaussPro, modulator: Kind::Sdm7, headroom_db: -3.0 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    Zh,
    En,
}

/// What happens when there is a new version of this program.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateMode {
    /// Nobody asks for one.
    Off,
    /// The web page shows it.
    Notify,
    /// It is installed after some time without playback.
    Auto,
}

/// A screen at the HDMI socket.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Screen {
    pub enabled: bool,
    pub language: Language,
    /// Minutes without playback until it goes dark, 0 for never.
    pub off_after_min: u32,
}

impl Default for Screen {
    fn default() -> Self {
        Self { enabled: true, language: Language::Zh, off_after_min: 10 }
    }
}

/// A network shared folder (SMB/CIFS) configured by the user.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SmbShare {
    pub id: String,
    pub name: String,
    pub host: String,
    pub share: String,
    pub username: String,
    pub password: String,
    /// Optional SMB protocol version ("3.0", "2.1", or "" for auto).
    pub version: String,
}

/// A folder imported into rooNAA's standalone Album Library.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct MusicFolder {
    /// "usb" or "smb"
    pub source: String,
    pub id: String,
    pub path: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Uac2Settings {
    pub enabled: bool,
    /// Whether the settings on the Upsampling tab also apply to USB Audio Input.
    pub upsampling: bool,
}

impl Default for Uac2Settings {
    fn default() -> Self {
        Self { enabled: false, upsampling: true }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct HqpNaaSettings {
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct RoonBridgeSettings {
    pub enabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputMode {
    /// Local USB DAC via ALSA.
    Usb,
    /// Forward bit-perfect PCM/DSD to a DLNA MediaRenderer (e.g. Eversolo T8).
    Dlna,
    /// Forward bit-perfect PCM/DSD over Roo Bridge v1 to another rooNAA.
    RooBridge,
}

impl Default for OutputMode {
    fn default() -> Self {
        Self::Usb
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DlnaDsdFormat {
    /// DSDIFF (.dff, MSB-first interleaved, best for live streaming).
    Dff,
    /// Sony DSF (.dsf, 4096-byte planar blocks).
    Dsf,
    /// DSD-over-PCM inside 24-bit WAV.
    Dop,
}

impl Default for DlnaDsdFormat {
    fn default() -> Self {
        Self::Dff
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutputSettings {
    pub mode: OutputMode,
    pub dlna_name: String,
    pub dlna_host: String,
    pub dlna_port: u16,
    pub dlna_control_url: String,
    pub dlna_dsd: DlnaDsdFormat,
    pub bridge_name: String,
    pub bridge_host: String,
    pub bridge_port: u16,
}

impl Default for OutputSettings {
    fn default() -> Self {
        Self {
            mode: OutputMode::Usb,
            dlna_name: String::new(),
            dlna_host: String::new(),
            dlna_port: 0,
            dlna_control_url: String::new(),
            dlna_dsd: DlnaDsdFormat::Dff,
            bridge_name: String::new(),
            bridge_host: String::new(),
            bridge_port: crate::wire::PORT,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub name: String,
    /// Output backend: local USB DAC, DLNA MediaRenderer, or another Roo Bridge receiver.
    pub output: OutputSettings,
    /// USB id of the DAC to use, empty for the first one.
    pub device: String,
    pub dsd: DsdMode,
    pub usb_period_us: u32,
    pub usb_buffer_ms: u32,
    /// Silence after the DAC was set to another rate.
    pub relock_mute_ms: u32,
    /// How long the DAC keeps getting silence after a stream.
    pub release_after_s: u32,
    pub leds_off: bool,
    /// Load Linux `snd-dummy` virtual sound card for testing without a physical USB DAC.
    pub dummy_dac: bool,
    pub transport: Transport,
    pub dlna: Dlna,
    pub spotify: SpotifySettings,
    pub uac2: Uac2Settings,
    pub hqp_naa: HqpNaaSettings,
    pub roon_bridge: RoonBridgeSettings,
    pub upsampling: Upsampling,
    pub screen: Screen,
    pub network: Network,
    pub wifi: WifiSettings,
    pub update: UpdateMode,
    /// Saved SMB/CIFS network shared folders.
    pub smb: Vec<SmbShare>,
    /// Imported music folders for the standalone Album Library.
    pub music_folders: Vec<MusicFolder>,
    /// Album IDs marked as favorites in the standalone Album Library.
    pub favorite_albums: Vec<String>,
    /// One-time migration flag: upgrades the old -4.0 dB default headroom to -3.0 dB once.
    #[serde(default)]
    pub headroom_default_v3: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            name: "rooNAA".into(),
            output: OutputSettings::default(),
            device: String::new(),
            dsd: DsdMode::Auto,
            usb_period_us: 5000,
            usb_buffer_ms: 100,
            relock_mute_ms: 300,
            release_after_s: 10,
            leds_off: false,
            dummy_dac: false,
            transport: Transport::default(),
            dlna: Dlna::default(),
            spotify: SpotifySettings::default(),
            uac2: Uac2Settings::default(),
            hqp_naa: HqpNaaSettings::default(),
            roon_bridge: RoonBridgeSettings::default(),
            upsampling: Upsampling::default(),
            screen: Screen::default(),
            network: Network::default(),
            wifi: WifiSettings::default(),
            update: UpdateMode::Notify,
            smb: Vec::new(),
            music_folders: Vec::new(),
            favorite_albums: Vec::new(),
            headroom_default_v3: true,
        }
    }
}

impl Settings {
    /// How much shall be ready here, whether set, grown, or because of Wi-Fi.
    pub fn buffer_ms(&self, link: Link) -> u32 {
        let t = &self.transport;
        t.buffer_ms.max(t.buffer_grown_ms).max(if link.wifi { LEAST_BUFFER_WIFI_MS } else { 0 })
    }

    /// What the sender is told. It counts everything that is not heard yet, so the USB buffer comes
    /// on top of the length that was set, which is then really there against delays of the network.
    pub fn for_sender(&self, link: Link) -> Transport {
        let mtu = self.transport.mtu.min(link.max_mtu);
        let single_packet = self.transport.single_packet && !link.wifi;
        let interval_us = if link.wifi { self.transport.interval_us.max(500) } else { self.transport.interval_us };
        Transport {
            mtu,
            single_packet,
            interval_us,
            buffer_ms: (self.buffer_ms(link) + self.usb_buffer_ms).min(4000),
            ..self.transport.clone()
        }
    }

    /// Brings every value into its range. An address that cannot work is an error.
    pub fn checked(mut self) -> Result<Self, &'static str> {
        self.name = self.name.chars().filter(|c| !c.is_control()).take(40).collect::<String>().trim().to_string();
        if self.name.is_empty() {
            self.name = Self::default().name;
        }
        self.device.truncate(16);
        self.output.dlna_name = self.output.dlna_name.chars().filter(|c| !c.is_control()).take(80).collect();
        self.output.dlna_host = self.output.dlna_host.chars().filter(|c| !c.is_control()).take(80).collect();
        self.output.dlna_control_url = self.output.dlna_control_url.chars().filter(|c| !c.is_control()).take(256).collect();
        self.output.bridge_name = self.output.bridge_name.chars().filter(|c| !c.is_control()).take(80).collect();
        self.output.bridge_host = self.output.bridge_host.chars().filter(|c| !c.is_control()).take(80).collect();
        if self.output.bridge_port == 0 {
            self.output.bridge_port = crate::wire::PORT;
        }
        self.usb_buffer_ms = self.usb_buffer_ms.clamp(20, 500);
        self.usb_period_us = self.usb_period_us.clamp(1000, self.usb_buffer_ms * 500);
        self.relock_mute_ms = self.relock_mute_ms.min(3000);
        self.release_after_s = self.release_after_s.min(3600);
        self.dlna.start_volume = self.dlna.start_volume.min(100);
        self.spotify.start_volume = self.spotify.start_volume.min(100);
        self.screen.off_after_min = self.screen.off_after_min.min(600);
        let u = &mut self.upsampling;
        if ![2, 4, 8].contains(&u.pcm) {
            u.pcm = Upsampling::default().pcm;
        }
        if ![64, 128, 256, 512].contains(&u.dsd) {
            u.dsd = Upsampling::default().dsd;
        }
        u.headroom_db = if u.headroom_db.is_finite() { u.headroom_db.clamp(-12.0, 0.0) } else { Upsampling::default().headroom_db };
        let t = &mut self.transport;
        t.interval_us = t.interval_us.clamp(50, 100_000);
        t.interval_min_us = t.interval_min_us.clamp(50, t.interval_us);
        t.limit_us = t.limit_us.clamp(50, 10_000);
        t.mtu = t.mtu.clamp(128, if self.network.jumbo { 9000 } else { 1500 });
        t.buffer_ms = t.buffer_ms.clamp(50, 4000);
        t.buffer_max_ms = t.buffer_max_ms.clamp(100, 4000);
        t.buffer_grown_ms = t.buffer_grown_ms.min(t.buffer_max_ms);
        if !t.buffer_auto || t.buffer_grown_ms <= t.buffer_ms {
            t.buffer_grown_ms = 0;
        }
        t.info_us = t.info_us.clamp(2000, 500_000);
        t.start_delay_ms = t.start_delay_ms.min(5000);
        t.sender_cpu = t.sender_cpu.clamp(-1, 255);
        let w = &mut self.wifi;
        if w.country.len() != 2 || !w.country.bytes().all(|b| b.is_ascii_uppercase()) {
            w.country = WifiSettings::default().country;
        }
        if w.ssid.len() > 32 || !(w.key.is_empty() || w.key.len() == 64 && w.key.bytes().all(|b| b.is_ascii_hexdigit())) {
            (w.ssid, w.key) = Default::default();
        }
        if self.network.fixed {
            let n = &self.network;
            let ip: Ipv4Addr = n.address.parse().map_err(|_| "address")?;
            let gw: Ipv4Addr = n.gateway.parse().map_err(|_| "gateway")?;
            if !(8..=30).contains(&n.prefix) {
                return Err("prefix");
            }
            let mask = u32::MAX << (32 - n.prefix);
            let host = u32::from(ip) & !mask;
            if !ip.is_private() || host == 0 || host == !mask {
                return Err("address");
            }
            if gw == ip || u32::from(gw) & mask != u32::from(ip) & mask {
                return Err("gateway");
            }
        }
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sender_gets_what_the_connection_can_do() {
        let mut s = Settings { usb_buffer_ms: 100, ..Settings::default() };
        s.network.jumbo = true;
        s.transport.mtu = 9000;
        let s = s.checked().unwrap();
        let t = |max_mtu, wifi| s.for_sender(Link { max_mtu, wifi });
        assert_eq!((t(9000, false).mtu, t(9000, false).buffer_ms), (9000, 600));
        assert_eq!(t(1500, false).mtu, 1500);
        assert_eq!((t(1500, true).mtu, t(1500, true).buffer_ms), (1500, 2100));
        let grown = |auto, grown| {
            let mut s = Settings::default();
            (s.transport.buffer_auto, s.transport.buffer_grown_ms) = (auto, grown);
            s.checked().unwrap().for_sender(Link { max_mtu: 1500, wifi: false }).buffer_ms
        };
        assert_eq!([grown(true, 1000), grown(false, 1000), grown(true, 400), grown(true, 9000)], [1100, 600, 600, 2100]);
    }

    #[test]
    fn values_are_limited_and_wrong_addresses_refused() {
        let mut s: Settings = serde_json::from_str(r#"{"name":"\n","transport":{"interval_us":1,"mtu":9000,"single_packet":true}}"#).unwrap();
        s = s.checked().unwrap();
        assert_eq!((s.name.as_str(), s.transport.interval_us, s.transport.mtu, s.transport.buffer_ms), ("rooNAA", 50, 1500, 500));
        // Wi-Fi automatically disables micro-packet flooding
        assert!(s.for_sender(Link { max_mtu: 1500, wifi: false }).single_packet);
        assert!(!s.for_sender(Link { max_mtu: 1500, wifi: true }).single_packet);
        assert!(s.for_sender(Link { max_mtu: 1500, wifi: true }).interval_us >= 500);
        // Micro-MTU down to 128 bytes is accepted
        let mut s_micro: Settings = serde_json::from_str(r#"{"transport":{"mtu":50}}"#).unwrap();
        s_micro = s_micro.checked().unwrap();
        assert_eq!(s_micro.transport.mtu, 128);
        let net = |a: &str, p, g: &str| {
            let network = Network { fixed: true, address: a.into(), prefix: p, gateway: g.into(), jumbo: false };
            Settings { network, ..Settings::default() }.checked().map(|_| ())
        };
        assert_eq!(net("192.168.1.9", 24, "192.168.1.1"), Ok(()));
        assert_eq!(net("192.168.1.9", 24, "192.168.2.1"), Err("gateway"));
        assert_eq!(net("192.168.1.255", 24, "192.168.1.1"), Err("address"));
        assert_eq!(net("8.8.8.8", 24, "8.8.8.1"), Err("address"));
        assert_eq!(net("1.2;reboot", 24, "8.8.8.1"), Err("address"));
    }
}

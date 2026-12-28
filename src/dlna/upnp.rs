//! What control apps see: the search (SSDP), the descriptions, the commands (SOAP) and the
//! subscriptions to changes (GENA).

use std::fmt::Write as _;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::os::fd::FromRawFd;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::http::Url;
use super::xml::{escape, text};
use super::{Media, Refusal, Snapshot, Transport, BAD_POSITION};
use crate::{locked, log, net, App};

const GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
const PORT: u16 = 1900;
const DEVICE: &str = "urn:schemas-upnp-org:device:MediaRenderer:1";
const SERVICES: [&str; 3] = ["AVTransport", "RenderingControl", "ConnectionManager"];
/// How long the announcement of this device is valid, in seconds.
const VALID: u32 = 1800;
const LONGEST_SUBSCRIPTION: u64 = 1800;
const EVENT_INTERVAL: Duration = Duration::from_millis(200);

/// What the sink takes. The part after the format is what Windows asks for.
const FORMATS: [&str; 28] = [
    "audio/flac:*", "audio/x-flac:*", "audio/wav:*", "audio/x-wav:*", "audio/wave:*", "audio/aiff:*", "audio/x-aiff:*",
    "audio/x-dsf:*", "audio/dsf:*", "audio/x-dff:*", "audio/dff:*", "audio/x-dsd:*", "audio/dsd:*",
    "audio/mp4:*", "audio/x-m4a:*", "audio/m4a:*", "audio/aac:*", "audio/x-aac:*", "audio/vnd.dlna.adts:*",
    "audio/mpeg:DLNA.ORG_PN=MP3", "audio/mpeg:*", "audio/mp3:*", "audio/ogg:*", "application/ogg:*",
    "audio/L16;rate=44100;channels=2:DLNA.ORG_PN=LPCM", "audio/L16;rate=48000;channels=2:DLNA.ORG_PN=LPCM", "audio/L16:*", "audio/L24:*",
];

fn sink() -> String {
    FORMATS.map(|f| format!("http-get:*:{f}")).join(",")
}

fn server() -> String {
    format!("Linux/7.0 UPnP/1.0 rooNAA/{}", crate::VERSION)
}

fn service_type(name: &str) -> String {
    format!("urn:schemas-upnp-org:service:{name}:1")
}

/// Ends in the MAC address, so that rooPlayer can recognise the device it knows from Roo Bridge.
pub fn device_id(mac: &str) -> String {
    format!("uuid:726f6f4e-4100-5000-8000-{}", mac.replace(':', "").to_ascii_lowercase())
}

/// Seconds of `H:MM:SS`, with or without a fraction.
pub fn parse_time(s: &str) -> Option<f64> {
    let parts: Vec<&str> = s.trim().split(':').collect();
    if parts.len() > 3 {
        return None;
    }
    let mut total = 0.0;
    for p in parts {
        let v: f64 = p.parse().ok().filter(|v: &f64| v.is_finite() && *v >= 0.0)?;
        total = total * 60.0 + v;
    }
    Some(total)
}

pub fn format_time(s: f64) -> String {
    let s = s as u64;
    format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

// --- Descriptions -------------------------------------------------------------------------------

/// Name, type, and `!` for values that are told to subscribers.
type Variables = &'static [(&'static str, &'static str, &'static [&'static str])];
/// Name and arguments: `>` goes in, `<` comes out, then the variable that gives the type.
type Actions = &'static [(&'static str, &'static [(&'static str, &'static str)])];

const ID: (&str, &str) = (">InstanceID", "A_ARG_TYPE_InstanceID");
const CHANNEL: (&str, &str) = (">Channel", "A_ARG_TYPE_Channel");

const TRANSPORT_VARIABLES: Variables = &[
    ("TransportState", "string", &["STOPPED", "PLAYING", "PAUSED_PLAYBACK", "TRANSITIONING", "NO_MEDIA_PRESENT"]),
    ("TransportStatus", "string", &["OK", "ERROR_OCCURRED"]),
    ("TransportPlaySpeed", "string", &["1"]),
    ("CurrentPlayMode", "string", &["NORMAL"]),
    ("PlaybackStorageMedium", "string", &["NETWORK", "NONE"]),
    ("RecordStorageMedium", "string", &["NOT_IMPLEMENTED"]),
    ("RecordMediumWriteStatus", "string", &["NOT_IMPLEMENTED"]),
    ("CurrentRecordQualityMode", "string", &["NOT_IMPLEMENTED"]),
    ("PossiblePlaybackStorageMedia", "string", &[]),
    ("PossibleRecordStorageMedia", "string", &[]),
    ("PossibleRecordQualityModes", "string", &[]),
    ("NumberOfTracks", "ui4", &[]),
    ("CurrentTrack", "ui4", &[]),
    ("CurrentTrackDuration", "string", &[]),
    ("CurrentMediaDuration", "string", &[]),
    ("CurrentTrackMetaData", "string", &[]),
    ("CurrentTrackURI", "string", &[]),
    ("AVTransportURI", "string", &[]),
    ("AVTransportURIMetaData", "string", &[]),
    ("NextAVTransportURI", "string", &[]),
    ("NextAVTransportURIMetaData", "string", &[]),
    ("RelativeTimePosition", "string", &[]),
    ("AbsoluteTimePosition", "string", &[]),
    ("RelativeCounterPosition", "i4", &[]),
    ("AbsoluteCounterPosition", "i4", &[]),
    ("CurrentTransportActions", "string", &[]),
    ("LastChange", "string", &["!"]),
    ("A_ARG_TYPE_SeekMode", "string", &["REL_TIME", "ABS_TIME", "TRACK_NR"]),
    ("A_ARG_TYPE_SeekTarget", "string", &[]),
    ("A_ARG_TYPE_InstanceID", "ui4", &[]),
];

const TRANSPORT_ACTIONS: Actions = &[
    ("SetAVTransportURI", &[ID, (">CurrentURI", "AVTransportURI"), (">CurrentURIMetaData", "AVTransportURIMetaData")]),
    ("SetNextAVTransportURI", &[ID, (">NextURI", "NextAVTransportURI"), (">NextURIMetaData", "NextAVTransportURIMetaData")]),
    ("GetMediaInfo", &[ID, ("<NrTracks", "NumberOfTracks"), ("<MediaDuration", "CurrentMediaDuration"), ("<CurrentURI", "AVTransportURI"),
        ("<CurrentURIMetaData", "AVTransportURIMetaData"), ("<NextURI", "NextAVTransportURI"), ("<NextURIMetaData", "NextAVTransportURIMetaData"),
        ("<PlayMedium", "PlaybackStorageMedium"), ("<RecordMedium", "RecordStorageMedium"), ("<WriteStatus", "RecordMediumWriteStatus")]),
    ("GetTransportInfo", &[ID, ("<CurrentTransportState", "TransportState"), ("<CurrentTransportStatus", "TransportStatus"), ("<CurrentSpeed", "TransportPlaySpeed")]),
    ("GetPositionInfo", &[ID, ("<Track", "CurrentTrack"), ("<TrackDuration", "CurrentTrackDuration"), ("<TrackMetaData", "CurrentTrackMetaData"),
        ("<TrackURI", "CurrentTrackURI"), ("<RelTime", "RelativeTimePosition"), ("<AbsTime", "AbsoluteTimePosition"),
        ("<RelCount", "RelativeCounterPosition"), ("<AbsCount", "AbsoluteCounterPosition")]),
    ("GetDeviceCapabilities", &[ID, ("<PlayMedia", "PossiblePlaybackStorageMedia"), ("<RecMedia", "PossibleRecordStorageMedia"), ("<RecQualityModes", "PossibleRecordQualityModes")]),
    ("GetTransportSettings", &[ID, ("<PlayMode", "CurrentPlayMode"), ("<RecQualityMode", "CurrentRecordQualityMode")]),
    ("GetCurrentTransportActions", &[ID, ("<Actions", "CurrentTransportActions")]),
    ("Stop", &[ID]),
    ("Play", &[ID, (">Speed", "TransportPlaySpeed")]),
    ("Pause", &[ID]),
    ("Seek", &[ID, (">Unit", "A_ARG_TYPE_SeekMode"), (">Target", "A_ARG_TYPE_SeekTarget")]),
    ("Next", &[ID]),
    ("Previous", &[ID]),
];

const VOLUME_VARIABLES: Variables = &[
    ("LastChange", "string", &["!"]),
    ("PresetNameList", "string", &[]),
    ("Mute", "boolean", &[]),
    ("Volume", "ui2", &["#"]),
    ("A_ARG_TYPE_Channel", "string", &["Master"]),
    ("A_ARG_TYPE_InstanceID", "ui4", &[]),
    ("A_ARG_TYPE_PresetName", "string", &["FactoryDefaults"]),
];

const VOLUME_ACTIONS: Actions = &[
    ("ListPresets", &[ID, ("<CurrentPresetNameList", "PresetNameList")]),
    ("SelectPreset", &[ID, (">PresetName", "A_ARG_TYPE_PresetName")]),
    ("GetMute", &[ID, CHANNEL, ("<CurrentMute", "Mute")]),
    ("SetMute", &[ID, CHANNEL, (">DesiredMute", "Mute")]),
    ("GetVolume", &[ID, CHANNEL, ("<CurrentVolume", "Volume")]),
    ("SetVolume", &[ID, CHANNEL, (">DesiredVolume", "Volume")]),
];

const CONNECTION_VARIABLES: Variables = &[
    ("SourceProtocolInfo", "string", &["!"]),
    ("SinkProtocolInfo", "string", &["!"]),
    ("CurrentConnectionIDs", "string", &["!"]),
    ("A_ARG_TYPE_ConnectionStatus", "string", &["OK", "Unknown"]),
    ("A_ARG_TYPE_ConnectionManager", "string", &[]),
    ("A_ARG_TYPE_Direction", "string", &["Input", "Output"]),
    ("A_ARG_TYPE_ProtocolInfo", "string", &[]),
    ("A_ARG_TYPE_ConnectionID", "i4", &[]),
    ("A_ARG_TYPE_AVTransportID", "i4", &[]),
    ("A_ARG_TYPE_RcsID", "i4", &[]),
];

const CONNECTION_ACTIONS: Actions = &[
    ("GetProtocolInfo", &[("<Source", "SourceProtocolInfo"), ("<Sink", "SinkProtocolInfo")]),
    ("GetCurrentConnectionIDs", &[("<ConnectionIDs", "CurrentConnectionIDs")]),
    ("GetCurrentConnectionInfo", &[(">ConnectionID", "A_ARG_TYPE_ConnectionID"), ("<RcsID", "A_ARG_TYPE_RcsID"), ("<AVTransportID", "A_ARG_TYPE_AVTransportID"),
        ("<ProtocolInfo", "A_ARG_TYPE_ProtocolInfo"), ("<PeerConnectionManager", "A_ARG_TYPE_ConnectionManager"), ("<PeerConnectionID", "A_ARG_TYPE_ConnectionID"),
        ("<Direction", "A_ARG_TYPE_Direction"), ("<Status", "A_ARG_TYPE_ConnectionStatus")]),
];

fn service(name: &str) -> Option<(Variables, Actions)> {
    Some(match name {
        "AVTransport" => (TRANSPORT_VARIABLES, TRANSPORT_ACTIONS),
        "RenderingControl" => (VOLUME_VARIABLES, VOLUME_ACTIONS),
        "ConnectionManager" => (CONNECTION_VARIABLES, CONNECTION_ACTIONS),
        _ => return None,
    })
}

const XML: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n";

fn describe_service((variables, actions): (Variables, Actions)) -> String {
    let mut x = format!("{XML}<scpd xmlns=\"urn:schemas-upnp-org:service-1-0\"><specVersion><major>1</major><minor>0</minor></specVersion><actionList>");
    for (name, arguments) in actions {
        let _ = write!(x, "<action><name>{name}</name><argumentList>");
        for (a, variable) in *arguments {
            let direction = if a.starts_with('>') { "in" } else { "out" };
            let _ = write!(x, "<argument><name>{}</name><direction>{direction}</direction><relatedStateVariable>{variable}</relatedStateVariable></argument>", &a[1..]);
        }
        x.push_str("</argumentList></action>");
    }
    x.push_str("</actionList><serviceStateTable>");
    for (name, kind, extra) in variables {
        let told = if *extra == ["!"] { "yes" } else { "no" };
        let _ = write!(x, "<stateVariable sendEvents=\"{told}\"><name>{name}</name><dataType>{kind}</dataType>");
        match extra {
            [] | ["!"] => {}
            ["#"] => x.push_str("<allowedValueRange><minimum>0</minimum><maximum>100</maximum><step>1</step></allowedValueRange>"),
            values => {
                let list: String = values.iter().map(|v| format!("<allowedValue>{v}</allowedValue>")).collect();
                let _ = write!(x, "<allowedValueList>{list}</allowedValueList>");
            }
        }
        x.push_str("</stateVariable>");
    }
    x + "</serviceStateTable></scpd>"
}

fn describe_device(app: &App) -> String {
    let name = escape(&locked(&app.settings).name);
    let services: String = SERVICES
        .iter()
        .map(|s| {
            format!(
                "<service><serviceType>{}</serviceType><serviceId>urn:upnp-org:serviceId:{s}</serviceId><SCPDURL>/upnp/{s}.xml</SCPDURL><controlURL>/upnp/control/{s}</controlURL><eventSubURL>/upnp/event/{s}</eventSubURL></service>",
                service_type(s)
            )
        })
        .collect();
    let icons: String = [48, 120, 240].map(|n| format!("<icon><mimetype>image/png</mimetype><width>{n}</width><height>{n}</height><depth>24</depth><url>/upnp/icon-{n}.png</url></icon>")).concat();
    format!(
        "{XML}<root xmlns=\"urn:schemas-upnp-org:device-1-0\" xmlns:dlna=\"urn:schemas-dlna-org:device-1-0\"><specVersion><major>1</major><minor>0</minor></specVersion>\
        <device><deviceType>{DEVICE}</deviceType><friendlyName>{name}</friendlyName><manufacturer>rooNAA</manufacturer><modelName>rooNAA</modelName>\
        <modelDescription>rooPlayer Network Audio Adapter</modelDescription><modelNumber>{}</modelNumber><serialNumber>{}</serialNumber><UDN>{}</UDN>\
        <dlna:X_DLNADOC>DMR-1.50</dlna:X_DLNADOC><iconList>{icons}</iconList><serviceList>{services}</serviceList><presentationURL>/</presentationURL></device></root>",
        crate::VERSION, escape(&app.id), device_id(&app.id)
    )
}

// --- Requests -----------------------------------------------------------------------------------

pub struct Answer {
    pub code: &'static str,
    pub kind: &'static str,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
}

impl Answer {
    fn new(code: &'static str, kind: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self { code, kind, headers: vec![("Server", server()), ("Ext", String::new())], body: body.into() }
    }

    fn empty(code: &'static str) -> Self {
        Self::new(code, "text/plain", "")
    }
}

const XML_TYPE: &str = "text/xml; charset=\"utf-8\"";

/// Requests below `/upnp/`. The network is that of the person, as for the web page.
pub fn answer(app: &Arc<App>, method: &str, path: &str, header: impl Fn(&str) -> Option<String>, body: &[u8], peer: IpAddr) -> Answer {
    let missing = || Answer::empty("404 Not Found");
    if !locked(&app.settings).dlna.enabled {
        return missing();
    }
    match method {
        "GET" | "HEAD" => match path {
            "device.xml" => Answer::new("200 OK", XML_TYPE, describe_device(app)),
            "icon-48.png" => Answer::new("200 OK", "image/png", &include_bytes!("../../web/icon-48.png")[..]),
            "icon-120.png" => Answer::new("200 OK", "image/png", &include_bytes!("../../web/icon-120.png")[..]),
            "icon-240.png" => Answer::new("200 OK", "image/png", &include_bytes!("../../web/icon-240.png")[..]),
            p => p.strip_suffix(".xml").and_then(service).map_or_else(missing, |s| Answer::new("200 OK", XML_TYPE, describe_service(s))),
        },
        "POST" => {
            // A web site cannot set this header without asking first, so it cannot send commands
            let (Some(name), Some(action)) = (path.strip_prefix("control/").filter(|n| service(n).is_some()), header("soapaction")) else { return missing() };
            let action = action.trim_matches('"').rsplit('#').next().unwrap_or("").to_string();
            let body = String::from_utf8_lossy(body);
            // Every version of rooPlayer says so with each command
            let rooplayer = header("user-agent").is_some_and(|a| a.starts_with("rooPlayer/"));
            match command(app, name, &action, &body, peer, rooplayer) {
                Ok(values) => {
                    let values: String = values.iter().map(|(k, v)| format!("<{k}>{}</{k}>", escape(v))).collect();
                    let kind = service_type(name);
                    Answer::new("200 OK", XML_TYPE, format!("{XML}<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body><u:{action}Response xmlns:u=\"{kind}\">{values}</u:{action}Response></s:Body></s:Envelope>"))
                }
                Err((code, text)) => Answer::new("500 Internal Server Error", XML_TYPE, format!("{XML}<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body><s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail><UPnPError xmlns=\"urn:schemas-upnp-org:control-1-0\"><errorCode>{code}</errorCode><errorDescription>{text}</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>")),
            }
        }
        "SUBSCRIBE" | "UNSUBSCRIBE" => {
            let Some(name) = path.strip_prefix("event/").and_then(|n| SERVICES.into_iter().find(|s| *s == n)) else { return missing() };
            app.dlna.events.subscribe(method == "SUBSCRIBE", name, header, peer)
        }
        _ => Answer::empty("405 Method Not Allowed"),
    }
}

fn state_name(t: Transport) -> &'static str {
    match t {
        Transport::NoMedia => "NO_MEDIA_PRESENT",
        Transport::Stopped => "STOPPED",
        Transport::Playing => "PLAYING",
        Transport::Paused => "PAUSED_PLAYBACK",
        Transport::Transitioning => "TRANSITIONING",
    }
}

fn possible(s: &Snapshot) -> String {
    let base = match s.state {
        Transport::NoMedia => return String::new(),
        Transport::Stopped => "Play,Seek",
        Transport::Playing | Transport::Transitioning => "Pause,Stop,Seek",
        Transport::Paused => "Play,Stop,Seek",
    };
    format!("{base}{}", if s.next.is_some() { ",Next" } else { "" })
}

type Values = Vec<(&'static str, String)>;

fn command(app: &Arc<App>, service: &str, action: &str, body: &str, peer: IpAddr, rooplayer: bool) -> Result<Values, Refusal> {
    const MISSING: Refusal = (402, "Invalid Args");
    let get = |n: &str| text(body, n);
    if service != "ConnectionManager" && get("InstanceID").is_some_and(|i| i.trim() != "0") {
        return Err((718, "Invalid InstanceID"));
    }
    let done = |r: Result<(), Refusal>| r.map(|_| Vec::new());
    let media = |uri: &str, data: &str| -> Result<Media, Refusal> { Ok(Media::new(get(uri).ok_or(MISSING)?, get(data).unwrap_or_default(), rooplayer)) };
    let s = app.dlna_snapshot();
    let current = s.current.clone().unwrap_or_default();
    match (service, action) {
        ("AVTransport", "SetAVTransportURI") => done(app.dlna_set_uri(media("CurrentURI", "CurrentURIMetaData")?, peer)),
        ("AVTransport", "SetNextAVTransportURI") => done(app.dlna_set_next(media("NextURI", "NextURIMetaData")?)),
        ("AVTransport", "Play") => done(app.dlna_play()),
        ("AVTransport", "Pause") => done(app.dlna_pause()),
        ("AVTransport", "Stop") => {
            app.dlna_stop();
            Ok(vec![])
        }
        ("AVTransport", "Next") => done(app.dlna_next()),
        ("AVTransport", "Previous") => done(app.dlna_seek(0.0)),
        ("AVTransport", "Seek") => {
            let target = get("Target").ok_or(MISSING)?;
            match get("Unit").ok_or(MISSING)?.trim() {
                "REL_TIME" | "ABS_TIME" => done(app.dlna_seek(parse_time(&target).ok_or(BAD_POSITION)?)),
                "TRACK_NR" if target.trim() == "1" => done(app.dlna_seek(0.0)),
                "TRACK_NR" => Err(BAD_POSITION),
                _ => Err((710, "Seek mode not supported")),
            }
        }
        ("AVTransport", "GetTransportInfo") => Ok(vec![
            ("CurrentTransportState", state_name(s.state).into()),
            ("CurrentTransportStatus", if s.failed { "ERROR_OCCURRED" } else { "OK" }.into()),
            ("CurrentSpeed", "1".into()),
        ]),
        ("AVTransport", "GetPositionInfo") => Ok(vec![
            ("Track", if s.current.is_some() { "1" } else { "0" }.into()),
            ("TrackDuration", format_time(s.duration)),
            ("TrackMetaData", current.metadata),
            ("TrackURI", current.uri),
            ("RelTime", format_time(s.position)),
            ("AbsTime", format_time(s.position)),
            ("RelCount", i32::MAX.to_string()),
            ("AbsCount", i32::MAX.to_string()),
        ]),
        ("AVTransport", "GetMediaInfo") => {
            let next = s.next.clone().unwrap_or_default();
            Ok(vec![
                ("NrTracks", if s.current.is_some() { "1" } else { "0" }.into()),
                ("MediaDuration", format_time(s.duration)),
                ("CurrentURI", current.uri),
                ("CurrentURIMetaData", current.metadata),
                ("NextURI", next.uri),
                ("NextURIMetaData", next.metadata),
                ("PlayMedium", if s.current.is_some() { "NETWORK" } else { "NONE" }.into()),
                ("RecordMedium", "NOT_IMPLEMENTED".into()),
                ("WriteStatus", "NOT_IMPLEMENTED".into()),
            ])
        }
        ("AVTransport", "GetDeviceCapabilities") => {
            Ok(vec![("PlayMedia", "NETWORK".into()), ("RecMedia", "NOT_IMPLEMENTED".into()), ("RecQualityModes", "NOT_IMPLEMENTED".into())])
        }
        ("AVTransport", "GetTransportSettings") => Ok(vec![("PlayMode", "NORMAL".into()), ("RecQualityMode", "NOT_IMPLEMENTED".into())]),
        ("AVTransport", "GetCurrentTransportActions") => Ok(vec![("Actions", possible(&s))]),
        ("RenderingControl", "ListPresets") => Ok(vec![("CurrentPresetNameList", "FactoryDefaults".into())]),
        // Nothing to reset. The volume stays, because it would be a surprise
        ("RenderingControl", "SelectPreset") => Ok(vec![]),
        ("RenderingControl", "GetMute") => Ok(vec![("CurrentMute", (s.mute as u8).to_string())]),
        ("RenderingControl", "GetVolume") => Ok(vec![("CurrentVolume", s.volume.to_string())]),
        ("RenderingControl", "SetMute") => {
            let v = get("DesiredMute").ok_or(MISSING)?;
            app.dlna_set_mute(matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
            Ok(vec![])
        }
        ("RenderingControl", "SetVolume") => {
            let v: u32 = get("DesiredVolume").and_then(|v| v.trim().parse().ok()).ok_or(MISSING)?;
            app.dlna_set_volume(v.min(100) as u8);
            Ok(vec![])
        }
        ("ConnectionManager", "GetProtocolInfo") => Ok(vec![("Source", String::new()), ("Sink", sink())]),
        ("ConnectionManager", "GetCurrentConnectionIDs") => Ok(vec![("ConnectionIDs", "0".into())]),
        ("ConnectionManager", "GetCurrentConnectionInfo") => Ok(vec![
            ("RcsID", "0".into()),
            ("AVTransportID", "0".into()),
            ("ProtocolInfo", String::new()),
            ("PeerConnectionManager", String::new()),
            ("PeerConnectionID", "-1".into()),
            ("Direction", "Input".into()),
            ("Status", "OK".into()),
        ]),
        _ => Err((401, "Invalid Action")),
    }
}

// --- Subscriptions ------------------------------------------------------------------------------

struct Subscription {
    id: String,
    service: &'static str,
    url: Url,
    since: Instant,
    until: Instant,
    seq: u32,
    /// What it was told last.
    told: String,
    failures: u32,
}

#[derive(Default)]
pub struct Events {
    list: Mutex<Vec<Subscription>>,
}

impl Events {
    fn subscribe(&self, on: bool, service: &'static str, header: impl Fn(&str) -> Option<String>, peer: IpAddr) -> Answer {
        let refused = || Answer::empty("412 Precondition Failed");
        let mut list = locked(&self.list);
        let now = Instant::now();
        list.retain(|s| s.until > now);
        let known = header("sid").map(|id| list.iter().position(|s| s.id == id));
        if !on {
            return match known.flatten() {
                Some(i) => {
                    list.remove(i);
                    Answer::empty("200 OK")
                }
                None => refused(),
            };
        }
        let seconds = header("timeout")
            .and_then(|t| t.to_ascii_lowercase().strip_prefix("second-").map(|n| n.parse().unwrap_or(LONGEST_SUBSCRIPTION)))
            .unwrap_or(LONGEST_SUBSCRIPTION)
            .clamp(60, LONGEST_SUBSCRIPTION);
        let until = now + Duration::from_secs(seconds);
        let id = match known {
            Some(Some(i)) => {
                list[i].until = until;
                list[i].id.clone()
            }
            Some(None) => return refused(),
            None => {
                // Only the one who asks gets the answers, so that nobody else can be flooded with them
                let url = header("callback").and_then(|c| c.split(['<', '>']).filter_map(Url::parse).find(|u| u.host.parse() == Ok(peer)));
                let Some(url) = url.filter(|_| net::is_local(peer)) else { return refused() };
                if list.len() >= 32 {
                    return Answer::empty("503 Service Unavailable");
                }
                let id = format!("uuid:{:08x}-0000-4000-8000-{:012x}", crate::control::random() as u32, crate::control::random() & 0xFFFF_FFFF_FFFF);
                list.push(Subscription { id: id.clone(), service, url, since: now, until, seq: 0, told: String::new(), failures: 0 });
                id
            }
        };
        let mut a = Answer::empty("200 OK");
        a.headers.push(("SID", id));
        a.headers.push(("TIMEOUT", format!("Second-{seconds}")));
        a
    }
}

/// The body of the message to subscribers of a service.
fn properties(service: &str, s: &Snapshot) -> String {
    let current = s.current.clone().unwrap_or_default();
    let next = s.next.clone().unwrap_or_default();
    let change = |space: &str, values: &[(&str, String)]| {
        let v: String = values.iter().map(|(k, v)| if matches!(*k, "Volume" | "Mute") { format!("<{k} channel=\"Master\" val=\"{v}\"/>") } else { format!("<{k} val=\"{}\"/>", escape(v)) }).collect();
        vec![("LastChange", format!("<Event xmlns=\"urn:schemas-upnp-org:metadata-1-0/{space}/\"><InstanceID val=\"0\">{v}</InstanceID></Event>"))]
    };
    let values = match service {
        "AVTransport" => change(
            "AVT",
            &[
                ("TransportState", state_name(s.state).into()),
                ("TransportStatus", if s.failed { "ERROR_OCCURRED" } else { "OK" }.into()),
                ("TransportPlaySpeed", "1".into()),
                ("CurrentPlayMode", "NORMAL".into()),
                ("NumberOfTracks", if s.current.is_some() { "1" } else { "0" }.into()),
                ("CurrentTrack", if s.current.is_some() { "1" } else { "0" }.into()),
                ("CurrentTrackDuration", format_time(s.duration)),
                ("CurrentMediaDuration", format_time(s.duration)),
                ("CurrentTrackURI", current.uri.clone()),
                ("CurrentTrackMetaData", current.metadata.clone()),
                ("AVTransportURI", current.uri),
                ("AVTransportURIMetaData", current.metadata),
                ("NextAVTransportURI", next.uri),
                ("NextAVTransportURIMetaData", next.metadata),
                ("CurrentTransportActions", possible(s)),
            ],
        ),
        "RenderingControl" => change("RCS", &[("Volume", s.volume.to_string()), ("Mute", (s.mute as u8).to_string())]),
        _ => vec![("SourceProtocolInfo", String::new()), ("SinkProtocolInfo", sink()), ("CurrentConnectionIDs", "0".into())],
    };
    let values: String = values.iter().map(|(k, v)| format!("<e:property><{k}>{}</{k}></e:property>", escape(v))).collect();
    format!("{XML}<e:propertyset xmlns:e=\"urn:schemas-upnp-org:event-1-0\">{values}</e:propertyset>")
}

fn notify(url: &Url, id: &str, seq: u32, body: &str) -> std::io::Result<()> {
    let mut socket = url.connect(Duration::from_millis(700))?;
    socket.set_write_timeout(Some(Duration::from_secs(1)))?;
    socket.set_read_timeout(Some(Duration::from_secs(1)))?;
    let Url { host, port, path } = url;
    socket.write_all(
        format!("NOTIFY {path} HTTP/1.1\r\nHOST: {host}:{port}\r\nCONTENT-TYPE: {XML_TYPE}\r\nNT: upnp:event\r\nNTS: upnp:propchange\r\nSID: {id}\r\nSEQ: {seq}\r\nCONTENT-LENGTH: {}\r\nCONNECTION: close\r\n\r\n{body}", body.len()).as_bytes(),
    )?;
    // Closing before the answer looks like a failure to some apps
    let _ = socket.read(&mut [0u8; 256]);
    Ok(())
}

pub fn send_events(app: Arc<App>) {
    loop {
        std::thread::sleep(EVENT_INTERVAL);
        let now = Instant::now();
        let snapshot = app.dlna_snapshot();
        let bodies = SERVICES.map(|s| (s, properties(s, &snapshot)));
        let due: Vec<_> = {
            let mut list = locked(&app.dlna.events.list);
            list.retain(|s| s.until > now && s.failures < 3);
            // The answer to the subscription has to arrive first
            list.iter_mut()
                .filter(|s| now.duration_since(s.since) > Duration::from_millis(100))
                .filter_map(|s| {
                    let body = &bodies.iter().find(|b| b.0 == s.service)?.1;
                    (*body != s.told).then(|| {
                        s.told.clone_from(body);
                        let seq = s.seq;
                        // 0 is only for the first message
                        s.seq = seq.checked_add(1).unwrap_or(1);
                        (Url { host: s.url.host.clone(), port: s.url.port, path: s.url.path.clone() }, s.id.clone(), seq, body.clone())
                    })
                })
                .collect()
        };
        for (url, id, seq, body) in due {
            let ok = notify(&url, &id, seq, &body).is_ok();
            if let Some(s) = locked(&app.dlna.events.list).iter_mut().find(|s| s.id == id) {
                s.failures = if ok { 0 } else { s.failures + 1 };
            }
        }
    }
}

// --- Search -------------------------------------------------------------------------------------

/// Everything this device can be searched for: the type, and the name that goes with it.
fn targets(id: &str) -> Vec<(String, String)> {
    let mut v = vec![("upnp:rootdevice".to_string(), format!("{id}::upnp:rootdevice")), (id.to_string(), id.to_string())];
    for t in std::iter::once(DEVICE.to_string()).chain(SERVICES.map(service_type)) {
        v.push((t.clone(), format!("{id}::{t}")));
    }
    v
}

/// What a search message asks for, `None` for other messages.
fn asked(packet: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(packet).ok()?;
    let mut lines = text.lines();
    if !lines.next()?.starts_with("M-SEARCH ") {
        return None;
    }
    lines.filter_map(|l| l.split_once(':')).find(|(k, _)| k.trim().eq_ignore_ascii_case("st")).map(|(_, v)| v.trim().to_string())
}

fn socket() -> std::io::Result<UdpSocket> {
    // Other programs on a computer may listen as well, which the standard library cannot ask for
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let s = UdpSocket::from_raw_fd(fd);
        let on: libc::c_int = 1;
        libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, (&on as *const libc::c_int).cast(), 4);
        let mut a: libc::sockaddr_in = std::mem::zeroed();
        a.sin_family = libc::AF_INET as _;
        a.sin_port = PORT.to_be();
        if libc::bind(fd, (&a as *const libc::sockaddr_in).cast(), std::mem::size_of::<libc::sockaddr_in>() as _) < 0 {
            return Err(std::io::Error::last_os_error());
        }
        s.set_multicast_ttl_v4(4)?;
        Ok(s)
    }
}

fn tell_all(s: &UdpSocket, id: &str, location: Option<&str>) {
    for (kind, name) in targets(id) {
        let message = match location {
            Some(l) => format!("NOTIFY * HTTP/1.1\r\nHOST: {GROUP}:{PORT}\r\nCACHE-CONTROL: max-age={VALID}\r\nLOCATION: {l}\r\nNT: {kind}\r\nNTS: ssdp:alive\r\nSERVER: {}\r\nUSN: {name}\r\n\r\n", server()),
            None => format!("NOTIFY * HTTP/1.1\r\nHOST: {GROUP}:{PORT}\r\nNT: {kind}\r\nNTS: ssdp:byebye\r\nUSN: {name}\r\n\r\n"),
        };
        let _ = s.send_to(message.as_bytes(), (GROUP, PORT));
    }
}

/// Makes this device known, and answers searches.
pub fn announce(app: Arc<App>, web_port: u16) {
    let id = device_id(&app.id);
    let place = |ip: Ipv4Addr| format!("http://{ip}{}/upnp/device.xml", if web_port == 80 { String::new() } else { format!(":{web_port}") });
    let mut complained = false;
    // The address that was made known, and how often
    let mut known: Option<(Ipv4Addr, String, u32, Instant)> = None;
    let mut open: Option<UdpSocket> = None;
    let mut buf = [0u8; 2048];
    let mut looked = Instant::now() - Duration::from_secs(60);
    loop {
        if looked.elapsed() >= Duration::from_secs(2) {
            looked = Instant::now();
            let (enabled, name) = {
                let s = locked(&app.settings);
                (s.dlna.enabled, s.name.clone())
            };
            let own = if enabled { crate::mdns::own_address(GROUP) } else { None };
            // The address or name changed, or DLNA was switched off
            if known.as_ref().is_some_and(|k| Some(k.0) != own || k.1 != name) {
                if let Some(s) = &open {
                    tell_all(s, &id, None);
                }
                (known, open) = (None, None);
            }
            if let (Some(ip), None) = (own, &open) {
                match socket().and_then(|s| {
                    s.join_multicast_v4(&GROUP, &ip)?;
                    s.set_read_timeout(Some(Duration::from_millis(500)))?;
                    Ok(s)
                }) {
                    Ok(s) => {
                        log!("DLNA: can be found as {name} at {ip}");
                        open = Some(s);
                        known = Some((ip, name, 0, Instant::now()));
                    }
                    Err(e) if !complained => {
                        complained = true;
                        log!("DLNA: cannot be found on the network: {e}");
                    }
                    Err(_) => {}
                }
            }
            if let (Some(s), Some(k)) = (&open, known.as_mut()) {
                // Several times at first, because such messages get lost easily
                if k.2 < 3 || k.3.elapsed() > Duration::from_secs(VALID as u64 / 4) {
                    k.2 += 1;
                    k.3 = Instant::now();
                    tell_all(s, &id, Some(&place(k.0)));
                }
            }
        }
        let Some(s) = &open else {
            std::thread::sleep(Duration::from_millis(500));
            continue;
        };
        let Ok((n, SocketAddr::V4(from))) = s.recv_from(&mut buf) else { continue };
        if !net::is_local(IpAddr::V4(*from.ip())) {
            continue;
        }
        let Some(wanted) = asked(&buf[..n]) else { continue };
        let Some(ip) = crate::mdns::own_address(*from.ip()) else { continue };
        for (kind, name) in targets(&id) {
            if wanted == "ssdp:all" || wanted == kind {
                let a = format!("HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age={VALID}\r\nEXT:\r\nLOCATION: {}\r\nSERVER: {}\r\nST: {kind}\r\nUSN: {name}\r\nCONTENT-LENGTH: 0\r\n\r\n", place(ip), server());
                let _ = s.send_to(a.as_bytes(), SocketAddrV4::new(*from.ip(), from.port()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_and_searches_are_understood() {
        assert_eq!((parse_time("1:02:03.5"), parse_time("00:00:09"), parse_time("")), (Some(3723.5), Some(9.0), None));
        assert_eq!((parse_time("NOT_IMPLEMENTED"), parse_time("-1:00:00"), parse_time("nan")), (None, None, None));
        assert_eq!(format_time(3723.9), "1:02:03");
        assert_eq!(asked(b"M-SEARCH * HTTP/1.1\r\nHOST: x\r\nst:ssdp:all\r\n\r\n").as_deref(), Some("ssdp:all"));
        assert_eq!((asked(b"NOTIFY * HTTP/1.1\r\nST: a\r\n"), asked(&[0xFF, 0])), (None, None));
        assert_eq!(device_id("DC:A6:32:01:02:03"), "uuid:726f6f4e-4100-5000-8000-dca632010203");
    }

    #[test]
    fn every_argument_has_a_described_type() {
        for s in SERVICES {
            let (variables, actions) = service(s).unwrap();
            for (_, arguments) in actions {
                assert!(arguments.iter().all(|a| variables.iter().any(|v| v.0 == a.1)), "{s}");
            }
        }
    }
}

//! Bit-perfect DLNA / UPnP MediaRenderer discovery & HTTP passthrough output backend.
//!
//! Supports:
//! - PCM (44.1 kHz – 768 kHz) & DoP via uncompressed 24-bit (or 16-bit) WAV HTTP stream
//! - Native DSD (DSD64 – DSD512) via live DSDIFF (`.dff`, MSB-first interleaved) or DSF (`.dsf`, 4096B planar)

use std::collections::{HashSet, VecDeque};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::alsa::SampleFormat;
use crate::audio::Plan;
use crate::log;
use crate::settings::DlnaDsdFormat;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DlnaTarget {
    pub friendly_name: String,
    pub model_name: String,
    pub host: String,
    pub port: u16,
    pub control_url: String,
}

/// Discover DLNA / UPnP MediaRenderer devices on the LAN via SSDP, excluding our own `own_id`.
pub fn discover(timeout: Duration, own_id: &str) -> Vec<DlnaTarget> {
    let Ok(sock) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else {
        return Vec::new();
    };
    let _ = sock.set_read_timeout(Some(Duration::from_millis(180)));
    let dest: SocketAddr = "239.255.255.250:1900".parse().unwrap();
    for st in [
        "urn:schemas-upnp-org:device:MediaRenderer:1",
        "urn:schemas-upnp-org:service:AVTransport:1",
        "ssdp:all",
    ] {
        let req = format!(
            "M-SEARCH * HTTP/1.1\r\n\
             HOST: 239.255.255.250:1900\r\n\
             MAN: \"ssdp:discover\"\r\n\
             MX: 2\r\n\
             ST: {st}\r\n\r\n"
        );
        let _ = sock.send_to(req.as_bytes(), dest);
    }

    let mut locations = HashSet::new();
    let start = Instant::now();
    let mut buf = [0u8; 4096];
    while start.elapsed() < timeout {
        match sock.recv_from(&mut buf) {
            Ok((n, _)) => {
                let text = String::from_utf8_lossy(&buf[..n]);
                for line in text.lines() {
                    if line.len() > 9 && line[..9].eq_ignore_ascii_case("location:") {
                        let url = line[9..].trim().to_string();
                        if url.starts_with("http://") {
                            locations.insert(url);
                        }
                    }
                }
            }
            Err(_) => continue,
        }
    }

    let mut devices = Vec::new();
    let mut seen_controls = HashSet::new();
    for loc in locations {
        if let Some(dev) = fetch_device_description(&loc, own_id) {
            let key = format!("{}:{}{}", dev.host, dev.port, dev.control_url);
            if seen_controls.insert(key) {
                devices.push(dev);
            }
        }
    }
    devices.sort_by(|a, b| a.friendly_name.cmp(&b.friendly_name));
    devices
}

fn parse_http_url(url: &str) -> Option<(String, u16, String)> {
    let rest = url.strip_prefix("http://")?;
    let (host_port, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (host, port) = match host_port.rfind(':') {
        Some(idx) => {
            let p = host_port[idx + 1..].parse::<u16>().ok()?;
            (&host_port[..idx], p)
        }
        None => (host_port, 80),
    };
    Some((host.to_string(), port, path.to_string()))
}

fn http_get_text(host: &str, port: u16, path: &str) -> Option<String> {
    let addr: SocketAddr = format!("{host}:{port}").parse().ok()?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).ok()?;
    let mut resp = Vec::new();
    let _ = stream.read_to_end(&mut resp);
    let text = String::from_utf8_lossy(&resp).into_owned();
    let body_start = text.find("\r\n\r\n").map(|i| i + 4)?;
    Some(text[body_start..].to_string())
}

fn extract_xml_tag<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(xml[start..end].trim())
}

fn fetch_device_description(location: &str, own_id: &str) -> Option<DlnaTarget> {
    let (host, port, path) = parse_http_url(location)?;
    let xml = http_get_text(&host, port, &path)?;

    // Self-loop guard: never list our own rooNAA DLNA renderer.
    if !own_id.is_empty() {
        if let Some(udn) = extract_xml_tag(&xml, "UDN") {
            if udn.contains(own_id) {
                return None;
            }
        }
    }

    let av_idx = xml.find("AVTransport:1")?;
    let service_tail = &xml[av_idx..];
    let service_end = service_tail.find("</service>").unwrap_or(service_tail.len());
    let service_block = &service_tail[..service_end];
    let raw_ctrl = extract_xml_tag(service_block, "controlURL")?;
    let control_url = if raw_ctrl.starts_with('/') {
        raw_ctrl.to_string()
    } else {
        format!("/{raw_ctrl}")
    };

    let friendly_name = extract_xml_tag(&xml, "friendlyName")
        .unwrap_or("DLNA Renderer")
        .to_string();
    let model_name = extract_xml_tag(&xml, "modelName").unwrap_or("").to_string();

    Some(DlnaTarget {
        friendly_name,
        model_name,
        host,
        port,
        control_url,
    })
}

fn local_ip_for_target(target_host: &str, target_port: u16) -> Option<IpAddr> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect((target_host, target_port)).ok()?;
    Some(sock.local_addr().ok()?.ip())
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn send_av_transport_soap(dev: &DlnaTarget, action: &str, inner_body: &str) -> io::Result<()> {
    let soap = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body>\
         <u:{action} xmlns:u=\"urn:schemas-upnp-org:service:AVTransport:1\">\
         {inner_body}\
         </u:{action}>\
         </s:Body></s:Envelope>"
    );
    let addr: SocketAddr = format!("{}:{}", dev.host, dev.port)
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid DLNA address"))?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));

    let http_req = format!(
        "POST {} HTTP/1.1\r\n\
         Host: {}:{}\r\n\
         Content-Type: text/xml; charset=\"utf-8\"\r\n\
         Content-Length: {}\r\n\
         SOAPACTION: \"urn:schemas-upnp-org:service:AVTransport:1#{}\"\r\n\
         Connection: close\r\n\r\n\
         {}",
        dev.control_url,
        dev.host,
        dev.port,
        soap.len(),
        action,
        soap
    );
    stream.write_all(http_req.as_bytes())?;

    let mut resp = [0u8; 1024];
    let n = stream.read(&mut resp).unwrap_or(0);
    let status_line = String::from_utf8_lossy(&resp[..n]);
    if !status_line.contains("200 OK") {
        let first = status_line.lines().next().unwrap_or("No response");
        return Err(io::Error::other(format!("DLNA {action} failed: {first}")));
    }
    Ok(())
}

/// ~2 GiB virtual payload length for 32-bit RIFF WAV (< i32::MAX, divisible by 4, 6, 8).
const VIRTUAL_WAV_BYTES: u64 = 2_147_352_576;

/// 256 GiB virtual payload length for 64-bit DFF/DSF (~13.5 hours continuous at DSD512;
/// divisible by 2 and 8192).
const VIRTUAL_DSD_BYTES: u64 = 256 * 1024 * 1024 * 1024;

/// Window at the very end of the virtual file treated as a metadata/footer tail probe.
const TAIL_PROBE_WINDOW: u64 = 2 * 1024 * 1024;

fn build_wav_header(sample_rate: u32, channels: u16, bits: u16) -> Vec<u8> {
    let data_bytes = VIRTUAL_WAV_BYTES as u32;
    let riff_size = 36u32.saturating_add(data_bytes);
    let byte_rate = sample_rate.saturating_mul(channels as u32).saturating_mul((bits / 8) as u32);
    let block_align = channels * (bits / 8);

    let mut h = Vec::with_capacity(44);
    h.extend_from_slice(b"RIFF");
    h.extend_from_slice(&riff_size.to_le_bytes());
    h.extend_from_slice(b"WAVE");
    h.extend_from_slice(b"fmt ");
    h.extend_from_slice(&16u32.to_le_bytes());
    h.extend_from_slice(&1u16.to_le_bytes()); // PCM
    h.extend_from_slice(&channels.to_le_bytes());
    h.extend_from_slice(&sample_rate.to_le_bytes());
    h.extend_from_slice(&byte_rate.to_le_bytes());
    h.extend_from_slice(&block_align.to_le_bytes());
    h.extend_from_slice(&bits.to_le_bytes());
    h.extend_from_slice(b"data");
    h.extend_from_slice(&data_bytes.to_le_bytes());
    h
}

fn build_dff_header(dsd_rate: u32, channels: u16) -> Vec<u8> {
    let mut prop = Vec::with_capacity(80);
    prop.extend_from_slice(b"SND ");
    prop.extend_from_slice(b"FS  ");
    prop.extend_from_slice(&4u64.to_be_bytes());
    prop.extend_from_slice(&dsd_rate.to_be_bytes());
    prop.extend_from_slice(b"CHNL");
    prop.extend_from_slice(&(2u64 + channels as u64 * 4).to_be_bytes());
    prop.extend_from_slice(&channels.to_be_bytes());
    prop.extend_from_slice(b"SLFT");
    prop.extend_from_slice(b"SRGT");
    prop.extend_from_slice(b"CMPR");
    prop.extend_from_slice(&19u64.to_be_bytes());
    prop.extend_from_slice(b"DSD ");
    prop.push(14u8);
    prop.extend_from_slice(b"not compressed");
    prop.push(0u8);

    let header_len = 16u64 + 16 + 12 + prop.len() as u64 + 12;
    let frm8_size = (header_len - 12).saturating_add(VIRTUAL_DSD_BYTES);

    let mut h = Vec::with_capacity(header_len as usize);
    h.extend_from_slice(b"FRM8");
    h.extend_from_slice(&frm8_size.to_be_bytes());
    h.extend_from_slice(b"DSD ");
    h.extend_from_slice(b"FVER");
    h.extend_from_slice(&4u64.to_be_bytes());
    h.extend_from_slice(&0x0105_0000u32.to_be_bytes());
    h.extend_from_slice(b"PROP");
    h.extend_from_slice(&(prop.len() as u64).to_be_bytes());
    h.extend_from_slice(&prop);
    h.extend_from_slice(b"DSD ");
    h.extend_from_slice(&VIRTUAL_DSD_BYTES.to_be_bytes());
    h
}

fn build_dsf_header(dsd_rate: u32, channels: u16) -> Vec<u8> {
    let total_file_bytes = 92u64 + VIRTUAL_DSD_BYTES;
    let sample_count = (VIRTUAL_DSD_BYTES / channels as u64) * 8;
    let data_chunk_size = 12u64 + VIRTUAL_DSD_BYTES;

    let mut h = Vec::with_capacity(92);
    h.extend_from_slice(b"DSD ");
    h.extend_from_slice(&28u64.to_le_bytes());
    h.extend_from_slice(&total_file_bytes.to_le_bytes());
    h.extend_from_slice(&0u64.to_le_bytes());
    h.extend_from_slice(b"fmt ");
    h.extend_from_slice(&52u64.to_le_bytes());
    h.extend_from_slice(&1u32.to_le_bytes());
    h.extend_from_slice(&0u32.to_le_bytes());
    h.extend_from_slice(&2u32.to_le_bytes());
    h.extend_from_slice(&(channels as u32).to_le_bytes());
    h.extend_from_slice(&dsd_rate.to_le_bytes());
    h.extend_from_slice(&1u32.to_le_bytes());
    h.extend_from_slice(&sample_count.to_le_bytes());
    h.extend_from_slice(&4096u32.to_le_bytes());
    h.extend_from_slice(&0u32.to_le_bytes());
    h.extend_from_slice(b"data");
    h.extend_from_slice(&data_chunk_size.to_le_bytes());
    h
}

#[derive(Clone, Copy)]
enum WireKind {
    Wav16,
    Wav24FromS24Le3,
    Wav24FromS32Le,
    DffFromDsdU32Be,
    DsfFromDsdU32Be,
}

impl WireKind {
    fn frame_align(self) -> usize {
        match self {
            WireKind::Wav16 => 4,
            WireKind::Wav24FromS24Le3 | WireKind::Wav24FromS32Le => 6,
            WireKind::DffFromDsdU32Be => 2,
            WireKind::DsfFromDsdU32Be => 8192,
        }
    }
}

struct StreamPipe {
    buf: VecDeque<u8>,
    cap: usize,
    closed: bool,
    connected: bool,
    disconnected_since: Option<Instant>,
}

pub struct DlnaOutput {
    target: DlnaTarget,
    wire: WireKind,
    pipe: Arc<(Mutex<StreamPipe>, Condvar)>,
    running: Arc<AtomicBool>,
    server: Option<JoinHandle<()>>,
    byte_rate: f64,
    next_due: Instant,
    // Reusable scratch for format conversion / DSF 4096B planar blocking
    conv_buf: Vec<u8>,
    dsf_l: Vec<u8>,
    dsf_r: Vec<u8>,
}

impl DlnaOutput {
    pub fn open(target: DlnaTarget, plan: &Plan, dsd_fmt: DlnaDsdFormat) -> io::Result<(Self, usize)> {
        if target.host.is_empty() || target.port == 0 || target.control_url.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "no DLNA output device selected"));
        }
        let local_ip = local_ip_for_target(&target.host, target.port)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "cannot resolve local LAN IP for DLNA target"))?;

        let (wire, endpoint, mime, header, sample_freq, bits, byte_rate) = if plan.format.is_dsd() {
            let bit_rate = plan.rate.saturating_mul(32);
            match dsd_fmt {
                DlnaDsdFormat::Dsf => (
                    WireKind::DsfFromDsdU32Be,
                    "/stream.dsf",
                    "audio/x-dsf",
                    build_dsf_header(bit_rate, 2),
                    bit_rate as u64,
                    1u32,
                    (bit_rate as f64 / 8.0) * 2.0,
                ),
                _ => (
                    WireKind::DffFromDsdU32Be,
                    "/stream.dff",
                    "audio/x-dff",
                    build_dff_header(bit_rate, 2),
                    bit_rate as u64,
                    1u32,
                    (bit_rate as f64 / 8.0) * 2.0,
                ),
            }
        } else {
            match plan.format {
                SampleFormat::S16Le => (
                    WireKind::Wav16,
                    "/stream.wav",
                    "audio/wav",
                    build_wav_header(plan.rate, 2, 16),
                    plan.rate as u64,
                    16u32,
                    plan.rate as f64 * 4.0,
                ),
                SampleFormat::S24Le3 => (
                    WireKind::Wav24FromS24Le3,
                    "/stream.wav",
                    "audio/wav",
                    build_wav_header(plan.rate, 2, 24),
                    plan.rate as u64,
                    24u32,
                    plan.rate as f64 * 6.0,
                ),
                _ => (
                    WireKind::Wav24FromS32Le,
                    "/stream.wav",
                    "audio/wav",
                    build_wav_header(plan.rate, 2, 24),
                    plan.rate as u64,
                    24u32,
                    plan.rate as f64 * 6.0,
                ),
            }
        };

        let listener = TcpListener::bind("0.0.0.0:0")?;
        let listen_port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;

        // Buffer ~1.5 s of audio (512 KiB – 8 MiB) so renderers with slow HTTP probe/startup never stall
        let cap = ((byte_rate * 1.5) as usize).clamp(512 * 1024, 8 * 1024 * 1024);
        let pipe = Arc::new((
            Mutex::new(StreamPipe {
                buf: VecDeque::with_capacity(cap),
                cap,
                closed: false,
                connected: false,
                disconnected_since: None,
            }),
            Condvar::new(),
        ));
        let running = Arc::new(AtomicBool::new(true));
        let is_dsd = plan.format.is_dsd();
        let virtual_audio_bytes = if is_dsd { VIRTUAL_DSD_BYTES } else { VIRTUAL_WAV_BYTES };
        let frame_align = wire.frame_align();

        let srv_pipe = pipe.clone();
        let srv_run = running.clone();
        let srv_mime = mime;
        let server = thread::Builder::new()
            .name("roona-dlna-out".into())
            .spawn(move || {
                run_http_server(
                    listener,
                    srv_run,
                    srv_pipe,
                    srv_mime,
                    header,
                    is_dsd,
                    virtual_audio_bytes,
                    frame_align,
                );
            })?;

        static GEN: AtomicU64 = AtomicU64::new(1);
        let gen = GEN.fetch_add(1, Ordering::Relaxed);
        let url = format!("http://{local_ip}:{listen_port}/g{gen}{endpoint}");
        let cover_url = format!("http://{local_ip}:{listen_port}/cover.png");
        let title = if plan.format.is_dsd() {
            format!("rooNAA DSD{} ({} Hz)", (sample_freq / 44_100).max(64), sample_freq)
        } else if plan.dop {
            format!("rooNAA DoP ({} Hz)", plan.rate)
        } else {
            format!("rooNAA PCM ({} Hz / {bits}-bit)", plan.rate)
        };

        let _ = send_av_transport_soap(&target, "Stop", "<InstanceID>0</InstanceID>");
        let didl = format!(
            "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\" \
             xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
             xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\">\
             <item id=\"0\" parentID=\"-1\" restricted=\"1\">\
             <dc:title>{}</dc:title>\
             <dc:creator>rooNAA</dc:creator>\
             <upnp:album>rooNAA</upnp:album>\
             <upnp:albumArtURI>{}</upnp:albumArtURI>\
             <upnp:class>object.item.audioItem.musicTrack</upnp:class>\
             <res protocolInfo=\"http-get:*:{}:*\" \
             sampleFrequency=\"{}\" bitsPerSample=\"{}\" nrAudioChannels=\"2\">{}</res>\
             </item></DIDL-Lite>",
            xml_escape(&title),
            xml_escape(&cover_url),
            mime,
            sample_freq,
            bits,
            xml_escape(&url)
        );
        let set_uri_body = format!(
            "<InstanceID>0</InstanceID>\
             <CurrentURI>{}</CurrentURI>\
             <CurrentURIMetaData>{}</CurrentURIMetaData>",
            xml_escape(&url),
            xml_escape(&didl)
        );
        if let Err(e) = send_av_transport_soap(&target, "SetAVTransportURI", &set_uri_body)
            .and_then(|()| send_av_transport_soap(&target, "Play", "<InstanceID>0</InstanceID><Speed>1</Speed>"))
        {
            running.store(false, Ordering::SeqCst);
            let _ = server.join();
            return Err(e);
        }

        log!("DLNA output -> {} ({url})", target.friendly_name);
        let period = ((plan.rate as u64 * 10 / 1000) as usize).max(256);
        Ok((
            Self {
                target,
                wire,
                pipe,
                running,
                server: Some(server),
                byte_rate,
                next_due: Instant::now(),
                conv_buf: Vec::with_capacity(65536),
                dsf_l: Vec::with_capacity(4096),
                dsf_r: Vec::with_capacity(4096),
            },
            period,
        ))
    }

    pub fn write(&mut self, data: &[u8]) -> io::Result<()> {
        self.conv_buf.clear();
        match self.wire {
            WireKind::Wav16 | WireKind::Wav24FromS24Le3 => {
                self.conv_buf.extend_from_slice(data);
            }
            WireKind::Wav24FromS32Le => {
                self.conv_buf.reserve((data.len() / 4) * 3);
                for s in data.chunks_exact(4) {
                    self.conv_buf.extend_from_slice(&[s[1], s[2], s[3]]);
                }
            }
            WireKind::DffFromDsdU32Be => {
                // Input: [L0,L1,L2,L3, R0,R1,R2,R3] (MSB-first) -> Output: [L0,R0, L1,R1, L2,R2, L3,R3]
                self.conv_buf.reserve(data.len());
                for f in data.chunks_exact(8) {
                    for i in 0..4 {
                        self.conv_buf.push(f[i]);
                        self.conv_buf.push(f[4 + i]);
                    }
                }
            }
            WireKind::DsfFromDsdU32Be => {
                // Input: [L0..L3, R0..R3] (MSB-first) -> 4096B planar L + 4096B planar R (LSB-first)
                for f in data.chunks_exact(8) {
                    for i in 0..4 {
                        self.dsf_l.push(f[i].reverse_bits());
                        self.dsf_r.push(f[4 + i].reverse_bits());
                    }
                    if self.dsf_l.len() >= 4096 {
                        self.conv_buf.extend_from_slice(&self.dsf_l[..4096]);
                        self.conv_buf.extend_from_slice(&self.dsf_r[..4096]);
                        self.dsf_l.drain(..4096);
                        self.dsf_r.drain(..4096);
                    }
                }
            }
        }
        if self.conv_buf.is_empty() {
            return Ok(());
        }

        // Pace slightly above 1.0x (1.002x = +2000 ppm) so rooNAA stays ahead of faster renderer DAC
        // crystals while letting TCP backpressure lock actual delivery to the renderer's exact clock.
        let chunk_dur = Duration::from_secs_f64(self.conv_buf.len() as f64 / (self.byte_rate * 1.002));
        let mut waited_stall = false;
        {
            let (lock, cvar) = &*self.pipe;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.connected {
                if let Some(since) = guard.disconnected_since {
                    if since.elapsed() > Duration::from_secs(20) {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "DLNA renderer disconnected"));
                    }
                }
            }
            let deadline = Instant::now() + Duration::from_secs(60);
            while !guard.closed && guard.buf.len() + self.conv_buf.len() > guard.cap {
                if !guard.connected {
                    if let Some(since) = guard.disconnected_since {
                        if since.elapsed() > Duration::from_secs(20) {
                            return Err(io::Error::new(io::ErrorKind::TimedOut, "DLNA renderer disconnected"));
                        }
                    }
                    // Before the renderer finishes probing & opens its playback GET (or during a
                    // brief reconnect), keep the newest audio in a frame-aligned rolling window.
                    let align = self.wire.frame_align();
                    let overflow = (guard.buf.len() + self.conv_buf.len()).saturating_sub(guard.cap);
                    let drop_n = (((overflow + align - 1) / align) * align).min((guard.buf.len() / align) * align);
                    guard.buf.drain(..drop_n);
                    break;
                }
                if Instant::now() >= deadline {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "DLNA renderer stalled"));
                }
                waited_stall = true;
                let (g, _) = cvar.wait_timeout(guard, Duration::from_millis(20)).unwrap_or_else(|e| e.into_inner());
                guard = g;
            }
            if guard.closed {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "DLNA stream closed"));
            }
            guard.buf.extend(&self.conv_buf);
            cvar.notify_all();
        }

        // Pacing prevents renderers with large HTTP read-ahead buffers from draining TCP at 100 MB/s
        // and starving real-time sources (Spotify Connect, UAC2, Roo Bridge). Allow up to 2 s of
        // catch-up budget so transient scheduling hiccups refill the renderer instead of underrunning.
        let now = Instant::now();
        if waited_stall || now.saturating_duration_since(self.next_due) > Duration::from_millis(2000) {
            self.next_due = now;
        }
        self.next_due += chunk_dur;
        if let Some(wait) = self.next_due.checked_duration_since(now) {
            if wait > Duration::from_millis(1) {
                thread::sleep(wait);
            }
        }
        Ok(())
    }

    pub fn delay(&self, plan: &Plan) -> u64 {
        let (lock, _) = &*self.pipe;
        let queued = lock.lock().unwrap_or_else(|e| e.into_inner()).buf.len() as f64;
        let secs = queued / self.byte_rate.max(1.0);
        (secs * plan.rate as f64) as u64
    }
}

impl Drop for DlnaOutput {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        let (lock, cvar) = &*self.pipe;
        {
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            g.closed = true;
            cvar.notify_all();
        }
        let target = self.target.clone();
        thread::spawn(move || {
            let _ = send_av_transport_soap(&target, "Stop", "<InstanceID>0</InstanceID>");
        });
        if let Some(h) = self.server.take() {
            let _ = h.join();
        }
    }
}

fn run_http_server(
    listener: TcpListener,
    running: Arc<AtomicBool>,
    pipe: Arc<(Mutex<StreamPipe>, Condvar)>,
    mime: &'static str,
    header: Vec<u8>,
    is_dsd: bool,
    virtual_audio_bytes: u64,
    frame_align: usize,
) {
    let active_conn = Arc::new(AtomicU64::new(0));
    while running.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _peer)) => {
                let r = running.clone();
                let p = pipe.clone();
                let h = header.clone();
                let c = active_conn.clone();
                thread::spawn(move || {
                    handle_http_client(
                        stream,
                        r,
                        p,
                        mime,
                        h,
                        is_dsd,
                        virtual_audio_bytes,
                        frame_align,
                        c,
                    );
                });
            }
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(15));
            }
            Err(_) => break,
        }
    }
}

struct ConnGuard<'a> {
    pipe: &'a (Mutex<StreamPipe>, Condvar),
    active_conn: &'a AtomicU64,
    my_id: u64,
}

impl Drop for ConnGuard<'_> {
    fn drop(&mut self) {
        if self.active_conn.load(Ordering::Acquire) == self.my_id {
            let (lock, cvar) = self.pipe;
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            g.connected = false;
            g.disconnected_since = Some(Instant::now());
            cvar.notify_all();
        }
    }
}

/// Writes all of `data` to `stream`, retrying on `WouldBlock`/`TimedOut` (healthy TCP backpressure
/// when a renderer's read-ahead buffer is full) while `running` is true and `active_conn == my_id`.
/// Returns `Ok(true)` if all bytes were written, `Ok(false)` if stopped/superseded, or `Err` on
/// socket error or prolonged dead-peer stall (> `max_stall`).
fn write_all_interruptible(
    stream: &mut TcpStream,
    data: &[u8],
    running: &AtomicBool,
    active_conn: &AtomicU64,
    my_id: u64,
    max_stall: Duration,
) -> io::Result<bool> {
    let mut written = 0;
    let mut stall_since: Option<Instant> = None;
    while written < data.len() {
        if !running.load(Ordering::Acquire) || active_conn.load(Ordering::Acquire) != my_id {
            return Ok(false);
        }
        match stream.write(&data[written..]) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, "peer closed")),
            Ok(n) => {
                written += n;
                stall_since = None;
            }
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(ref e)
                if e.kind() == io::ErrorKind::WouldBlock
                    || e.kind() == io::ErrorKind::TimedOut =>
            {
                let since = *stall_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= max_stall {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "DLNA TCP write stalled",
                    ));
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn handle_http_client(
    mut stream: TcpStream,
    running: Arc<AtomicBool>,
    pipe: Arc<(Mutex<StreamPipe>, Condvar)>,
    mime: &'static str,
    header: Vec<u8>,
    is_dsd: bool,
    virtual_audio_bytes: u64,
    frame_align: usize,
    active_conn: Arc<AtomicU64>,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    // Short write timeout purely to wake periodically and check running/active_conn;
    // WouldBlock/TimedOut is retried by write_all_interruptible instead of closing the socket.
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

    let mut req_buf = [0u8; 2048];
    let n = match stream.read(&mut req_buf) {
        Ok(n) if n > 0 => n,
        _ => return,
    };
    let req_str = String::from_utf8_lossy(&req_buf[..n]);
    let req_line = req_str.lines().next().unwrap_or("");
    let is_head = req_line.starts_with("HEAD ");
    let req_path = req_line.split_whitespace().nth(1).unwrap_or("");
    if req_path == "/cover.png" || req_path.starts_with("/cover.png?") {
        let img = super::FORWARD_COVER_PNG;
        let resp = format!(
            "HTTP/1.1 200 OK\r\n\
             Content-Type: image/png\r\n\
             Content-Length: {}\r\n\
             Cache-Control: public, max-age=86400\r\n\
             Connection: close\r\n\r\n",
            img.len()
        );
        let _ = stream.write_all(resp.as_bytes());
        if !is_head {
            let _ = stream.write_all(img);
        }
        return;
    }

    let mut range_req: Option<(u64, Option<u64>)> = None;
    for line in req_str.lines().skip(1) {
        if line.len() > 6 && line[..6].eq_ignore_ascii_case("range:") {
            if let Some(rest) = line[6..].trim().strip_prefix("bytes=") {
                if let Some((s, e)) = rest.split_once('-') {
                    if let Ok(sv) = s.trim().parse::<u64>() {
                        range_req = Some((sv, e.trim().parse::<u64>().ok()));
                    }
                }
            }
        }
    }

    let virtual_len = header.len() as u64 + virtual_audio_bytes;
    let (start_byte, end_byte, is_partial) = match range_req {
        Some((s, Some(e))) => {
            let ce = e.min(virtual_len - 1);
            if s > ce {
                let _ = stream.write_all(
                    format!("HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{virtual_len}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes(),
                );
                return;
            }
            (s, ce, true)
        }
        Some((s, None)) => {
            if s >= virtual_len {
                let _ = stream.write_all(
                    format!("HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{virtual_len}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes(),
                );
                return;
            }
            (s, virtual_len - 1, true)
        }
        None => (0, virtual_len - 1, false),
    };

    let total_to_send = end_byte - start_byte + 1;
    let resp = if is_partial {
        format!(
            "HTTP/1.1 206 Partial Content\r\n\
             Content-Type: {mime}\r\n\
             Content-Length: {total_to_send}\r\n\
             Content-Range: bytes {start_byte}-{end_byte}/{virtual_len}\r\n\
             Accept-Ranges: bytes\r\n\
             transferMode.dlna.org: Streaming\r\n\
             Cache-Control: no-cache, no-store\r\n\
             Connection: close\r\n\r\n"
        )
    } else {
        format!(
            "HTTP/1.1 200 OK\r\n\
             Content-Type: {mime}\r\n\
             Content-Length: {total_to_send}\r\n\
             Accept-Ranges: bytes\r\n\
             transferMode.dlna.org: Streaming\r\n\
             Cache-Control: no-cache, no-store\r\n\
             Connection: close\r\n\r\n"
        )
    };
    if stream.write_all(resp.as_bytes()).is_err() || is_head {
        return;
    }

    let silence_byte = if is_dsd { 0x69u8 } else { 0u8 };

    // Tail-metadata probes near the end of the virtual file: return exact Content-Length of
    // silence without stealing the active audio stream. Mid-stream Range reconnects at arbitrary
    // offsets (even >64 MB) fall through to live streaming.
    if start_byte >= virtual_len.saturating_sub(TAIL_PROBE_WINDOW)
        && total_to_send <= TAIL_PROBE_WINDOW
    {
        log!("DLNA HTTP tail probe: bytes {start_byte}-{end_byte}/{virtual_len}");
        let fill = [silence_byte; 8192];
        let mut rem = total_to_send as usize;
        while rem > 0 {
            let chunk = rem.min(fill.len());
            if stream.write_all(&fill[..chunk]).is_err() {
                break;
            }
            rem -= chunk;
        }
        return;
    }

    let mut rem_to_send = total_to_send;
    if (start_byte as usize) < header.len() {
        let slice = &header[start_byte as usize..];
        let n = slice.len().min(rem_to_send as usize);
        if stream.write_all(&slice[..n]).is_err() {
            return;
        }
        rem_to_send -= n as u64;
        if rem_to_send == 0 {
            return;
        }
    }

    // Small probes (e.g. T8 okhttp bytes=0-0) must not steal audio from the active consumer
    if total_to_send <= 65_536 {
        let fill = [silence_byte; 4096];
        let mut rem = rem_to_send as usize;
        while rem > 0 {
            let c = rem.min(fill.len());
            if stream.write_all(&fill[..c]).is_err() {
                break;
            }
            rem -= c;
        }
        return;
    }

    let my_id = active_conn.fetch_add(1, Ordering::AcqRel) + 1;
    log!("DLNA HTTP stream #{my_id} connected: bytes {start_byte}-{end_byte}/{virtual_len}");
    let (lock, cvar) = &*pipe;
    {
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.connected = true;
        g.disconnected_since = None;
        cvar.notify_all();
    }
    let _conn_guard = ConnGuard {
        pipe: &pipe,
        active_conn: &active_conn,
        my_id,
    };

    // On mid-stream Range reconnects, pad to the next frame boundary if start_byte landed mid-frame
    // so 16/24-bit WAV, DFF, and 4096B-block DSF frames stay aligned.
    let align = frame_align.max(1);
    if start_byte >= header.len() as u64 {
        let audio_off = start_byte - header.len() as u64;
        let misalign = audio_off % align as u64;
        if misalign != 0 {
            let pad = ((align as u64) - misalign).min(rem_to_send) as usize;
            let pad_buf = vec![silence_byte; pad];
            match write_all_interruptible(
                &mut stream,
                &pad_buf,
                &running,
                &active_conn,
                my_id,
                Duration::from_secs(90),
            ) {
                Ok(true) => rem_to_send -= pad as u64,
                Ok(false) => return,
                Err(e) => {
                    log!("DLNA HTTP stream #{my_id} disconnected on pad: {e}");
                    return;
                }
            }
        }
    }

    let max_chunk = (32768 / align).max(1) * align;
    let mut chunk = Vec::with_capacity(max_chunk);
    while running.load(Ordering::Acquire)
        && active_conn.load(Ordering::Acquire) == my_id
        && rem_to_send > 0
    {
        chunk.clear();
        {
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            let min_need = align.min(rem_to_send as usize).max(1);
            while g.buf.len() < min_need
                && !g.closed
                && running.load(Ordering::Acquire)
                && active_conn.load(Ordering::Acquire) == my_id
            {
                let (ng, _) = cvar
                    .wait_timeout(g, Duration::from_millis(30))
                    .unwrap_or_else(|e| e.into_inner());
                g = ng;
            }
            if active_conn.load(Ordering::Acquire) != my_id {
                break;
            }
            if g.buf.len() < min_need && (g.closed || !running.load(Ordering::Acquire)) {
                break;
            }
            let avail = g.buf.len().min(max_chunk).min(rem_to_send as usize);
            let take = if rem_to_send >= align as u64 {
                (avail / align) * align
            } else {
                avail
            };
            if take > 0 {
                chunk.extend(g.buf.drain(..take));
                cvar.notify_all();
            }
        }
        if chunk.is_empty() {
            continue;
        }
        match write_all_interruptible(
            &mut stream,
            &chunk,
            &running,
            &active_conn,
            my_id,
            Duration::from_secs(90),
        ) {
            Ok(true) => rem_to_send -= chunk.len() as u64,
            Ok(false) => break,
            Err(e) => {
                log!("DLNA HTTP stream #{my_id} disconnected: {e}");
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spawn_test_server(
        header: Vec<u8>,
        is_dsd: bool,
        virtual_audio_bytes: u64,
        frame_align: usize,
    ) -> (
        u16,
        Arc<AtomicBool>,
        Arc<(Mutex<StreamPipe>, Condvar)>,
        JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let pipe = Arc::new((
            Mutex::new(StreamPipe {
                buf: VecDeque::with_capacity(65536),
                cap: 65536,
                closed: false,
                connected: false,
                disconnected_since: None,
            }),
            Condvar::new(),
        ));
        let running = Arc::new(AtomicBool::new(true));
        let srv_run = running.clone();
        let srv_pipe = pipe.clone();
        let mime = if is_dsd { "audio/x-dff" } else { "audio/wav" };
        let handle = thread::spawn(move || {
            run_http_server(
                listener,
                srv_run,
                srv_pipe,
                mime,
                header,
                is_dsd,
                virtual_audio_bytes,
                frame_align,
            );
        });
        (port, running, pipe, handle)
    }

    fn read_http_headers(stream: &mut TcpStream) -> (String, Vec<u8>) {
        let mut raw = Vec::new();
        let mut tmp = [0u8; 1024];
        loop {
            let n = stream.read(&mut tmp).unwrap();
            assert!(n > 0, "EOF before HTTP headers completed");
            raw.extend_from_slice(&tmp[..n]);
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                let hdr = String::from_utf8_lossy(&raw[..pos + 4]).into_owned();
                let body = raw[pos + 4..].to_vec();
                return (hdr, body);
            }
        }
    }

    fn read_exact_more(stream: &mut TcpStream, already: &mut Vec<u8>, target_len: usize) {
        let mut tmp = [0u8; 4096];
        while already.len() < target_len {
            let need = (target_len - already.len()).min(tmp.len());
            let n = stream.read(&mut tmp[..need]).unwrap();
            assert!(n > 0, "unexpected EOF after {} / {} bytes", already.len(), target_len);
            already.extend_from_slice(&tmp[..n]);
        }
    }

    #[test]
    fn mid_stream_range_reconnect_above_64mb_streams_live_audio_aligned() {
        let header = build_wav_header(44_100, 2, 24);
        let frame_align = WireKind::Wav24FromS24Le3.frame_align();
        let (port, running, pipe, handle) =
            spawn_test_server(header.clone(), false, VIRTUAL_WAV_BYTES, frame_align);

        // Push 10 distinct 6-byte 24-bit stereo frames into the pipe
        let mut live_frames = Vec::new();
        for i in 0u8..10 {
            live_frames.extend_from_slice(&[0x10 + i, 0x20 + i, 0x30 + i, 0x40 + i, 0x50 + i, 0x60 + i]);
        }
        {
            let (lock, cvar) = &*pipe;
            let mut g = lock.lock().unwrap();
            g.buf.extend(&live_frames);
            cvar.notify_all();
        }

        // Reconnect at >64 MB and intentionally misaligned relative to header.len() (44)
        let start_byte = 100_000_000u64;
        assert_eq!((start_byte - header.len() as u64) % frame_align as u64, 2);
        let expected_pad = 4usize; // 6 - 2 = 4 bytes of zero padding to reach next frame boundary

        let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let req = format!(
            "GET /g1/stream.wav HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nRange: bytes={start_byte}-\r\n\r\n"
        );
        client.write_all(req.as_bytes()).unwrap();

        let (hdr, mut body) = read_http_headers(&mut client);
        assert!(hdr.starts_with("HTTP/1.1 206 Partial Content"), "unexpected headers: {hdr}");
        read_exact_more(&mut client, &mut body, expected_pad + live_frames.len());
        assert_eq!(&body[..expected_pad], &[0u8; 4]);
        assert_eq!(&body[expected_pad..expected_pad + live_frames.len()], &live_frames[..]);

        running.store(false, Ordering::SeqCst);
        drop(client);
        let _ = handle.join();
    }

    #[test]
    fn tail_probe_returns_exact_length_without_stealing_active_stream() {
        let header = build_dff_header(22_579_200, 2);
        let frame_align = WireKind::DffFromDsdU32Be.frame_align();
        let virtual_len = header.len() as u64 + VIRTUAL_DSD_BYTES;
        let (port, running, pipe, handle) =
            spawn_test_server(header.clone(), true, VIRTUAL_DSD_BYTES, frame_align);

        // 1. Open active streaming connection
        let mut active = TcpStream::connect(("127.0.0.1", port)).unwrap();
        active.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        active
            .write_all(format!("GET /g1/stream.dff HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes())
            .unwrap();
        let (hdr, mut active_body) = read_http_headers(&mut active);
        assert!(hdr.starts_with("HTTP/1.1 200 OK"), "unexpected headers: {hdr}");
        read_exact_more(&mut active, &mut active_body, header.len());
        assert_eq!(&active_body[..header.len()], &header[..]);

        // 2. While active is connected, issue a tail metadata probe near virtual_len
        let tail_start = virtual_len - 4096;
        let tail_end = virtual_len - 1;
        let mut probe = TcpStream::connect(("127.0.0.1", port)).unwrap();
        probe.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        probe
            .write_all(
                format!(
                    "GET /g1/stream.dff HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nRange: bytes={tail_start}-{tail_end}\r\n\r\n"
                )
                .as_bytes(),
            )
            .unwrap();
        let (phdr, mut pbody) = read_http_headers(&mut probe);
        assert!(phdr.starts_with("HTTP/1.1 206 Partial Content"), "unexpected probe headers: {phdr}");
        let mut rest = Vec::new();
        probe.read_to_end(&mut rest).unwrap();
        pbody.extend_from_slice(&rest);
        assert_eq!(pbody.len(), 4096);
        assert!(pbody.iter().all(|&b| b == 0x69), "tail probe for DSD must be 0x69 silence");

        // 3. Push live DSD audio and verify the original active stream still receives it
        let live_dsd = vec![0xA5u8, 0x5A, 0xC3, 0x3C, 0xF0, 0x0F];
        {
            let (lock, cvar) = &*pipe;
            let mut g = lock.lock().unwrap();
            g.buf.extend(&live_dsd);
            cvar.notify_all();
        }
        read_exact_more(&mut active, &mut active_body, header.len() + live_dsd.len());
        assert_eq!(&active_body[header.len()..header.len() + live_dsd.len()], &live_dsd[..]);

        running.store(false, Ordering::SeqCst);
        drop(active);
        let _ = handle.join();
    }

    #[test]
    fn disconnect_clears_connected_and_records_disconnected_since() {
        let header = build_wav_header(44_100, 2, 16);
        let frame_align = WireKind::Wav16.frame_align();
        let (port, running, pipe, handle) =
            spawn_test_server(header.clone(), false, VIRTUAL_WAV_BYTES, frame_align);

        let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        client
            .write_all(format!("GET /g1/stream.wav HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes())
            .unwrap();
        let (_hdr, mut body) = read_http_headers(&mut client);
        read_exact_more(&mut client, &mut body, header.len());

        // Wait briefly for server to mark connected
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if pipe.0.lock().unwrap().connected {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(pipe.0.lock().unwrap().connected);
        assert!(pipe.0.lock().unwrap().disconnected_since.is_none());

        // Drop client and push chunks until server detects peer close and clears connected
        drop(client);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            {
                let (lock, cvar) = &*pipe;
                let mut g = lock.lock().unwrap();
                if !g.connected {
                    break;
                }
                g.buf.extend([0x11u8; 4096]);
                cvar.notify_all();
            }
            thread::sleep(Duration::from_millis(20));
        }
        let g = pipe.0.lock().unwrap();
        assert!(!g.connected, "connected should be cleared after client disconnect");
        assert!(g.disconnected_since.is_some(), "disconnected_since should be set");
        drop(g);

        running.store(false, Ordering::SeqCst);
        let _ = handle.join();
    }

    #[test]
    fn dsd_headers_use_64bit_virtual_size() {
        assert!(VIRTUAL_WAV_BYTES < i32::MAX as u64);
        assert_eq!(VIRTUAL_DSD_BYTES, 256 * 1024 * 1024 * 1024);
        assert_eq!(VIRTUAL_DSD_BYTES % 8192, 0);

        let dff = build_dff_header(22_579_200, 2);
        let dff_dsd_len = u64::from_be_bytes(dff[dff.len() - 8..].try_into().unwrap());
        assert_eq!(dff_dsd_len, VIRTUAL_DSD_BYTES);

        let dsf = build_dsf_header(22_579_200, 2);
        let dsf_total = u64::from_le_bytes(dsf[12..20].try_into().unwrap());
        assert_eq!(dsf_total, 92 + VIRTUAL_DSD_BYTES);
    }

    #[test]
    fn frame_aligned_drain_holds_partial_frame_until_complete() {
        let header = build_wav_header(44_100, 2, 24);
        let frame_align = WireKind::Wav24FromS24Le3.frame_align();
        assert_eq!(frame_align, 6);
        let (port, running, pipe, handle) =
            spawn_test_server(header.clone(), false, VIRTUAL_WAV_BYTES, frame_align);

        let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        client
            .write_all(format!("GET /g1/stream.wav HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes())
            .unwrap();
        let (_hdr, mut body) = read_http_headers(&mut client);
        read_exact_more(&mut client, &mut body, header.len());

        // Push 10 bytes (1 full 6-byte frame + 4 partial bytes)
        {
            let (lock, cvar) = &*pipe;
            let mut g = lock.lock().unwrap();
            g.buf.extend([1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
            cvar.notify_all();
        }
        read_exact_more(&mut client, &mut body, header.len() + 6);
        assert_eq!(&body[header.len()..header.len() + 6], &[1, 2, 3, 4, 5, 6]);
        // Wait briefly and verify the 4 partial bytes remain buffered instead of draining misaligned
        thread::sleep(Duration::from_millis(60));
        assert_eq!(pipe.0.lock().unwrap().buf.len(), 4);

        // Push final 2 bytes to complete the second 6-byte frame
        {
            let (lock, cvar) = &*pipe;
            let mut g = lock.lock().unwrap();
            g.buf.extend([11u8, 12]);
            cvar.notify_all();
        }
        read_exact_more(&mut client, &mut body, header.len() + 12);
        assert_eq!(&body[header.len() + 6..header.len() + 12], &[7, 8, 9, 10, 11, 12]);

        running.store(false, Ordering::SeqCst);
        drop(client);
        let _ = handle.join();
    }

    #[test]
    fn cover_png_endpoint_serves_icon_without_affecting_stream() {
        let header = build_wav_header(44_100, 2, 24);
        let (port, running, _pipe, handle) =
            spawn_test_server(header, false, VIRTUAL_WAV_BYTES, 6);

        let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        client
            .write_all(format!("GET /cover.png HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes())
            .unwrap();
        let (hdr, mut body) = read_http_headers(&mut client);
        assert!(hdr.starts_with("HTTP/1.1 200 OK"), "unexpected headers: {hdr}");
        assert!(hdr.contains("Content-Type: image/png"), "missing image/png: {hdr}");
        read_exact_more(&mut client, &mut body, crate::forward::FORWARD_COVER_PNG.len());
        assert_eq!(body, crate::forward::FORWARD_COVER_PNG);

        running.store(false, Ordering::SeqCst);
        let _ = handle.join();
    }
}

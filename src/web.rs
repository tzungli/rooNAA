//! The web page for settings and its few JSON addresses.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use crate::remote::Action;
use crate::settings::Settings;
use crate::{audio, dlna, dsp, locked, log, net, now_us, system, App, Origin};

const FONT_LICENSE: &str = "\n\nThe screen uses Noto Sans CJK TC, (c) 2014-2021 Adobe (http://www.adobe.com/), reduced to what the screen needs:\n\n";
const DRIVER_SOURCE: &[u8] = include_bytes!("../extras/built/genet-jumbo-source.tar.xz");
const MAX_BODY: usize = 64 << 20;
/// Spotify's archive, which is received whole as well.
/// The card has not much more room.
const MAX_SOLOIST: usize = 160 << 20;
const SOLOIST_PATH: &str = "/api/spotify/program";
const BROWSER_STREAM_PATH: &str = "/api/local/browser/stream";
const UPNP: &str = "/upnp/";
const MAX_COMMAND: usize = 1 << 20;

/// A part of the page that only another version changes. build.rs has compressed it, and a browser
/// that has it already gets only a short answer.
struct Asset {
    path: &'static str,
    kind: &'static str,
    plain: &'static [u8],
    gzip: &'static [u8],
    tag: &'static str,
}

macro_rules! asset {
    ($path:literal, $kind:literal, $file:literal) => {
        Asset {
            path: $path,
            kind: $kind,
            plain: include_bytes!(concat!("../web/", $file)),
            gzip: include_bytes!(concat!(env!("OUT_DIR"), "/", $file, ".gz")),
            tag: include_str!(concat!(env!("OUT_DIR"), "/", $file, ".tag")),
        }
    };
}

static ASSETS: [Asset; 3] = [
    asset!("/", "text/html; charset=utf-8", "index.html"),
    asset!("/icon.svg", "image/svg+xml", "icon.svg"),
    // Simpler, because a browser tab shows it at 16 pixels
    asset!("/favicon.svg", "image/svg+xml", "favicon.svg"),
];

impl Asset {
    fn send(&self, r: &Request, mut socket: TcpStream) -> std::io::Result<()> {
        let header = |name: &str| r.headers.iter().find(|h| h.0 == name).map_or("", |h| h.1.as_str());
        let known = header("if-none-match").contains(self.tag);
        let gzip = header("accept-encoding").split(',').any(|e| e.trim() == "gzip");
        let body: &[u8] = match (known, gzip) {
            (true, _) => &[],
            (_, true) => self.gzip,
            _ => self.plain,
        };
        let mut head = format!(
            "HTTP/1.1 {}\r\nContent-Type: {}\r\nETag: {}\r\nCache-Control: no-cache\r\nVary: Accept-Encoding\r\nX-Frame-Options: DENY\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n",
            if known { "304 Not Modified" } else { "200 OK" }, self.kind, self.tag
        );
        if !known {
            head += &format!("Content-Length: {}\r\n{}", body.len(), if gzip { "Content-Encoding: gzip\r\n" } else { "" });
        }
        socket.write_all((head + "\r\n").as_bytes())?;
        socket.write_all(body)
    }
}

struct Request {
    method: String,
    path: String,
    host: String,
    /// Only the own page can set this header; other web sites cannot without permission.
    own_page: bool,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    /// The body was larger than allowed and is left out.
    too_large: bool,
}

fn bad(text: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, text)
}

fn read_request(socket: &TcpStream, app: &Arc<App>) -> std::io::Result<Request> {
    let mut reader = BufReader::new(socket);
    let mut head = (&mut reader).take(16 * 1024);
    let mut line = String::new();
    head.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let (method, path) = (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("").to_string());
    let (mut host, mut own_page, mut length, mut headers) = (String::new(), false, 0usize, Vec::new());
    loop {
        let mut line = String::new();
        if head.read_line(&mut line)? == 0 {
            return Err(bad("incomplete request"));
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        let Some((key, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        let key = key.trim().to_ascii_lowercase();
        match key.as_str() {
            "host" => host = value.to_string(),
            "x-roona" => own_page = true,
            "content-length" => length = value.parse().map_err(|_| bad("length"))?,
            // Windows waits for this before it sends the body
            "expect" => (&*socket).write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?,
            _ => {}
        }
        headers.push((key, value.to_string()));
    }
    let clean_path = path.split('?').next().unwrap_or("");
    if method == "POST" && clean_path == BROWSER_STREAM_PATH && own_page && is_own_host(&host) {
        if length > crate::local::MAX_BROWSER_TRACK {
            std::io::copy(&mut reader.take(length as u64), &mut std::io::sink())?;
            return Ok(Request { method, path, host, own_page, headers, body: Vec::new(), too_large: true });
        }
        socket.set_read_timeout(Some(Duration::from_secs(120)))?;
        let session: u64 = query_param(&path, "session").and_then(|v| v.parse().ok()).unwrap_or(0);
        let index: usize = query_param(&path, "index").and_then(|v| v.parse().ok()).unwrap_or(usize::MAX);
        let res = app.local_browser_receive(session, index, &mut reader, length);
        let body = match res {
            Ok(v) => v.to_string().into_bytes(),
            Err(e) => json!({ "ok": false, "error": e }).to_string().into_bytes(),
        };
        return Ok(Request { method, path, host, own_page, headers, body, too_large: false });
    }
    let most = match clean_path {
        SOLOIST_PATH if own_page => MAX_SOLOIST,
        p if p.starts_with(UPNP) => MAX_COMMAND,
        _ => MAX_BODY,
    };
    let large = length > MAX_COMMAND;
    if large {
        // The computer may send over a weak radio link
        socket.set_read_timeout(Some(Duration::from_secs(60)))?;
    }
    if length > most {
        log!("web page: {path} was refused, {length} bytes are too much");
        if own_page {
            // A browser only looks at the answer when it has sent everything
            std::io::copy(&mut reader.take(length as u64), &mut std::io::sink())?;
        }
        return Ok(Request { method, path, host, own_page, headers, body: Vec::new(), too_large: true });
    }
    let mut body = Vec::with_capacity(length);
    let end = (&mut reader).take(length as u64).read_to_end(&mut body);
    if end.is_err() || body.len() < length {
        if large {
            log!("web page: {path} broke off after {} of {length} bytes: {}", body.len(), end.err().map_or("closed".into(), |e| e.to_string()));
        }
        return Err(bad("incomplete request"));
    }
    if large {
        log!("web page: {path}, {length} bytes");
    }
    Ok(Request { method, path, host, own_page, headers, body, too_large: false })
}

/// Addresses and `.local` names only. Other names could be a web site that points at this device.
fn is_own_host(host: &str) -> bool {
    let name = host.rsplit_once(':').map_or(host, |(n, p)| if p.chars().all(|c| c.is_ascii_digit()) { n } else { host });
    name.parse::<IpAddr>().is_ok() || name.eq_ignore_ascii_case("localhost") || name.to_ascii_lowercase().ends_with(".local")
}

fn status(app: &App) -> Value {
    let stream = locked(&app.stream).as_ref().map(|a| {
        let s = &a.stream;
        let rate = s.format.frame_rate() as f64;
        let v = json!({
            "origin": match a.from { Origin::Bridge => "bridge", Origin::Dlna => "dlna", Origin::Spotify => "spotify", Origin::Local => "local" }, "rooplayer": a.rooplayer,
            "encoding": format!("{:?}", s.format.encoding), "dsd": s.format.encoding.is_dsd(), "rate": s.format.rate, "bits": a.bits,
            "state": format!("{:?}", s.state()).to_lowercase(), "position_s": s.played as f64 / rate,
            "buffer_ms": s.buffered() as f64 * 1000.0 / rate, "underruns": s.underruns,
            "packets": a.net.packets, "bytes": a.net.bytes, "lost": a.net.lost, "resent": a.net.resent,
            "largest": a.net.largest, "missing": s.missing().len(), "upsampling": a.upsampling.as_ref().map(|u| u.0.status()),
        });
        (v, a.net.recent_intervals())
    });
    let (stream, intervals) = stream.unzip();
    let dev = locked(&app.device).as_ref().map(|d| {
        json!({ "name": d.name, "usb_id": d.usb_id, "firmware": d.firmware,
            "formats": d.formats.iter().map(|(f, r)| json!([f.name(), r])).collect::<Vec<_>>() })
    });
    let (mac, card, speed) = system::network_card();
    let sender = app.sender().map(|(name, ip)| json!({ "name": name, "ip": ip }));
    json!({
        "version": crate::VERSION, "model": app.model, "uptime_s": now_us() / 1_000_000, "temperature": system::temperature(),
        "mac": mac, "network": card, "speed": speed, "max_mtu": app.link().max_mtu, "buffer_now_ms": locked(&app.settings).buffer_ms(app.link()), "wifi": app.wifi.status(), "wifi_active": app.wifi.active(), "wifi_key": !locked(&app.settings).wifi.key.is_empty(),
        "device": dev, "caps": app.caps().map(|c| c.1),
        "cards": audio::list_cards().iter().map(|c| json!({ "name": c.2, "usb_id": c.3 })).collect::<Vec<_>>(),
        "gain": app.gain.load(Ordering::Relaxed), "playing": *locked(&app.playing), "stream": stream, "intervals": intervals.and_then(net::summarize), "sender": sender,
        "dlna": app.dlna_status(), "spotify": app.spotify_status(), "local": app.local_status(), "now": app.now.status(), "controls": app.controls(), "screen": app.screen.size(),
        "xruns": app.xruns.load(Ordering::Relaxed), "bad_packets": app.bad_packets.load(Ordering::Relaxed),
        "speeds": *locked(&app.speeds), "speed_test": app.speed_test.progress(),
        "throttled": system::throttled(), "weak_supply": system::weak_supply(), "clock_mhz": system::clock_mhz(), "boost": system::boost(&app.model), "update": app.update.status(), "settings": shown(&locked(&app.settings)),
    })
}

/// The part of `new` that is given replaces the same part of `old`.
fn merge(old: &mut Value, new: Value) {
    match (old, new) {
        (Value::Object(o), Value::Object(n)) => {
            for (k, v) in n {
                merge(o.entry(k).or_insert(Value::Null), v);
            }
        }
        (o, n) => *o = n,
    }
}

fn read_settings(app: &Arc<App>, body: &[u8]) -> Result<Value, String> {
    change_settings(app, serde_json::from_slice(body).map_err(|e| e.to_string())?)
}

pub fn change_settings(app: &Arc<App>, mut change: Value) -> Result<Value, String> {
    // Whoever sets a length wants that one, also if it is the same number as before
    if change["transport"]["buffer_ms"].is_number() {
        change["transport"]["buffer_grown_ms"] = json!(0);
    }
    let old = locked(&app.settings).clone();
    let mut all = serde_json::to_value(&old).map_err(|e| e.to_string())?;
    merge(&mut all, change);
    let new = serde_json::from_value::<Settings>(all).map_err(|e| e.to_string())?.checked()?;
    if new != old {
        system::save_settings(&new).map_err(|e| format!("card: {e}"))?;
        *locked(&app.settings) = new.clone();
        if new.transport != old.transport || new.for_sender(app.link()) != old.for_sender(app.link()) {
            app.transport_changed();
        }
        if new.device != old.device {
            app.rescan.store(true, Ordering::SeqCst);
        }
        if new.dsd != old.dsd || new.name != old.name {
            app.caps_changed();
        }
        if new.dlna.volume != old.dlna.volume {
            app.dlna_volume_mode_changed(new.dlna.start_volume);
        }
        if new.upsampling != old.upsampling || new.spotify.upsampling != old.spotify.upsampling {
            app.upsampling_changed();
        }
        if new.leds_off != old.leds_off {
            system::apply_leds(new.leds_off);
        }
    }
    let restart = new.network != old.network || new.wifi.enabled != old.wifi.enabled;
    if new.wifi != old.wifi && !restart {
        app.wifi.changed();
    }
    Ok(json!({ "ok": true, "settings": shown(&new), "restart": restart }))
}

/// Credentials do not leave this device.
fn shown(s: &Settings) -> Settings {
    let mut s = s.clone();
    s.wifi.key.clear();
    for share in &mut s.smb {
        share.password.clear();
    }
    s
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(hex);
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_param(full_path: &str, key: &str) -> Option<String> {
    let q = full_path.split_once('?')?.1;
    for pair in q.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            return Some(percent_decode(v));
        }
    }
    None
}

fn choose_wifi(app: &Arc<App>, body: &[u8]) -> Result<Value, String> {
    let v: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    let (ssid, password) = (v["ssid"].as_str().unwrap_or(""), v["password"].as_str().unwrap_or(""));
    if ssid.is_empty() || ssid.len() > 32 {
        return Err("ssid".into());
    }
    let key = match password.len() {
        0 => String::new(),
        8..=63 if password.bytes().all(|b| (32..127).contains(&b)) => crate::network::key(ssid.as_bytes(), password),
        64 if password.bytes().all(|b| b.is_ascii_hexdigit()) => password.to_ascii_lowercase(),
        _ => return Err("password".into()),
    };
    let r = change_settings(app, json!({ "wifi": { "ssid": ssid, "key": key } }));
    // Also with the same password: the person wants to know if it works
    app.wifi.changed();
    r
}

fn act(app: &Arc<App>, path: &str, body: &[u8]) -> Option<Result<Value, String>> {
    let restart = |power_off: bool| {
        let app = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            app.spotify_leave();
            system::restart(power_off);
        });
        Ok(json!({ "ok": true }))
    };
    let install = |program: Option<&[u8]>| {
        match program {
            Some(p) => app.place_version(p, true)?,
            None => app.place_original()?,
        }
        log!("another version was installed");
        restart(false)
    };
    Some(match path {
        "/api/settings" => read_settings(app, body),
        "/api/defaults" => {
            let old = locked(&app.settings).clone();
            let all = Settings { network: old.network, wifi: old.wifi, ..Settings::default() };
            serde_json::to_value(&all).map_err(|e| e.to_string()).and_then(|v| change_settings(app, v))
        }
        "/api/wifi" => choose_wifi(app, body),
        "/api/wifi/forget" => change_settings(app, json!({ "wifi": { "ssid": "", "key": "" } })),
        "/api/wifi/scan" => {
            app.wifi.scan();
            Ok(json!({ "ok": true }))
        }
        "/api/speedtest" => dsp::speed::start(app).map(|()| json!({ "ok": true })).map_err(String::from),
        "/api/boost/on" | "/api/boost/off" => {
            let on = path.ends_with("on");
            if system::boost(&app.model).is_none() {
                return Some(Err("not possible on this device".into()));
            }
            system::set_boost(on).map_err(|e| format!("card: {e}")).and_then(|()| {
                log!("1.8 GHz from the next start: {on}");
                restart(false)
            })
        }
        _ if path.starts_with("/api/control/") => match Action::parse(&path["/api/control/".len()..]) {
            Some(a) => app.control(a),
            None => return None,
        },
        "/api/restart" => restart(false),
        "/api/poweroff" => restart(true),
        SOLOIST_PATH => app.spotify_install(Some(body)),
        "/api/spotify/program/remove" => app.spotify_install(None),
        "/api/spotify/key" => app.spotify_set_key(body),
        "/api/spotify/forget" => app.spotify_forget(),
        "/api/update" => system::unpack_update(body).map_err(String::from).and_then(|p| install(Some(p))),
        "/api/update/check" => app.update_check(),
        "/api/update/install" => app.update_install(),
        "/api/original" => install(None),
        "/api/local/play" => serde_json::from_slice::<Value>(body)
            .map_err(|e| e.to_string())
            .and_then(|v| {
                let src = v["source"].as_str().unwrap_or("");
                let id = v["id"].as_str().unwrap_or("");
                let p = v["path"].as_str().unwrap_or("");
                let idx = v["index"].as_u64().unwrap_or(0) as usize;
                app.local_play_folder(src, id, p, idx)
            }),
        "/api/local/jump" => serde_json::from_slice::<Value>(body)
            .map_err(|e| e.to_string())
            .and_then(|v| app.local_jump(v["index"].as_u64().unwrap_or(0) as usize)),
        "/api/local/seek" => serde_json::from_slice::<Value>(body)
            .map_err(|e| e.to_string())
            .and_then(|v| {
                let pos = v["position_s"].as_f64().ok_or("position_s")?;
                if locked(&app.stream).as_ref().is_some_and(|a| a.from == Origin::Dlna) {
                    app.dlna_seek(pos).map_err(|e| e.1.to_string()).map(|()| json!({ "ok": true, "position_s": pos }))
                } else {
                    app.local_seek(pos)
                }
            }),
        "/api/local/stop" => {
            app.local_stop();
            Ok(json!({ "ok": true }))
        }
        "/api/local/usb/eject" => serde_json::from_slice::<Value>(body)
            .map_err(|e| e.to_string())
            .and_then(|v| app.local.storage.eject_usb(v["id"].as_str().unwrap_or("")).map(|()| json!({ "ok": true }))),
        "/api/local/smb/save" => serde_json::from_slice::<crate::settings::SmbShare>(body)
            .map_err(|e| e.to_string())
            .and_then(|s| app.local_smb_save(s)),
        "/api/local/smb/connect" => serde_json::from_slice::<Value>(body)
            .map_err(|e| e.to_string())
            .and_then(|v| app.local_smb_connect(v["id"].as_str().unwrap_or(""), v["connect"].as_bool().unwrap_or(true))),
        "/api/local/smb/delete" => serde_json::from_slice::<Value>(body)
            .map_err(|e| e.to_string())
            .and_then(|v| app.local_smb_delete(v["id"].as_str().unwrap_or(""))),
        "/api/local/smb/scan" => Ok(json!({ "ok": true, "hosts": crate::local::storage::scan_smb_hosts() })),
        "/api/local/smb/shares" => serde_json::from_slice::<Value>(body)
            .map_err(|e| e.to_string())
            .and_then(|v| {
                let host = v["host"].as_str().unwrap_or("");
                let user = v["username"].as_str().unwrap_or("");
                let pass = v["password"].as_str().unwrap_or("");
                crate::local::storage::list_smb_shares(host, user, pass).map(|shares| json!({ "ok": true, "shares": shares }))
            }),
        "/api/local/folders/add" => serde_json::from_slice::<crate::settings::MusicFolder>(body)
            .map_err(|e| e.to_string())
            .and_then(|f| app.local_folder_add(f)),
        "/api/local/folders/remove" => serde_json::from_slice::<Value>(body)
            .map_err(|e| e.to_string())
            .and_then(|v| {
                app.local_folder_remove(
                    v["source"].as_str().unwrap_or(""),
                    v["id"].as_str().unwrap_or(""),
                    v["path"].as_str().unwrap_or(""),
                )
            }),
        "/api/local/scan" => app.local_library_scan(),
        "/api/local/album/play" => serde_json::from_slice::<Value>(body)
            .map_err(|e| e.to_string())
            .and_then(|v| app.local_play_album(v["id"].as_str().unwrap_or(""), v["index"].as_u64().unwrap_or(0) as usize)),
        "/api/local/browser/queue" => serde_json::from_slice::<Value>(body)
            .map_err(|e| e.to_string())
            .and_then(|v| {
                let folder = v["folder"].as_str().unwrap_or("").to_string();
                let tracks: Vec<crate::local::BrowserTrackInput> = serde_json::from_value(v["tracks"].clone()).map_err(|e| e.to_string())?;
                let idx = v["index"].as_u64().unwrap_or(0) as usize;
                app.local_browser_queue(folder, tracks, idx)
            }),
        BROWSER_STREAM_PATH => serde_json::from_slice::<Value>(body).map_err(|e| e.to_string()),
        _ => return None,
    })
}

fn answer(app: &Arc<App>, mut socket: TcpStream) -> std::io::Result<()> {
    socket.set_read_timeout(Some(Duration::from_secs(20)))?;
    socket.set_write_timeout(Some(Duration::from_secs(20)))?;
    let r = read_request(&socket, app)?;
    let path = r.path.split('?').next().unwrap_or("");
    let text = "text/plain; charset=utf-8";
    if let Some(p) = path.strip_prefix(UPNP).filter(|_| is_own_host(&r.host)) {
        let header = |name: &str| r.headers.iter().find(|h| h.0 == name).map(|h| h.1.clone());
        let a = dlna::upnp::answer(app, &r.method, p, header, &r.body, socket.peer_addr()?.ip());
        let mut head = format!("HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n", a.code, a.kind, a.body.len());
        for (k, v) in &a.headers {
            head += &format!("{k}: {v}\r\n");
        }
        socket.write_all((head + "\r\n").as_bytes())?;
        return if r.method == "HEAD" { Ok(()) } else { socket.write_all(&a.body) };
    }
    if let Some(id) = path.strip_prefix("/api/local/album-cover/").filter(|_| r.method == "GET" && is_own_host(&r.host)) {
        if let Some(data) = app.local.library.album_cover(&app.local.storage, id) {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nCache-Control: private, max-age=86400\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
                data.len()
            );
            socket.write_all(head.as_bytes())?;
            return socket.write_all(&data);
        }
        let head = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        return socket.write_all(head.as_bytes());
    }
    if let Some(c) = path.strip_prefix("/api/cover/").filter(|_| r.method == "GET" && is_own_host(&r.host)).and_then(|id| app.now.cover(id)) {
        // The address changes with the picture
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: private, max-age=86400, immutable\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
            c.mime, c.data.len()
        );
        socket.write_all(head.as_bytes())?;
        return socket.write_all(&c.data);
    }
    if let Some(a) = ASSETS.iter().find(|a| a.path == path && r.method == "GET" && is_own_host(&r.host)) {
        return a.send(&r, socket);
    }
    if r.method == "GET" && path == "/source/genet-jumbo.tar.xz" && is_own_host(&r.host) {
        // The licence of Linux asks for the source of the changed driver
        let head = format!("HTTP/1.1 200 OK\r\nContent-Type: application/x-xz\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", DRIVER_SOURCE.len());
        socket.write_all(head.as_bytes())?;
        return socket.write_all(DRIVER_SOURCE);
    }
    let (code, kind, body) = match (r.method.as_str(), path) {
        _ if !is_own_host(&r.host) => ("403 Forbidden", text, "unknown host name".to_string()),
        ("GET", "/licenses") => {
            let parts = [include_str!("../LICENSES-program.txt"), FONT_LICENSE, include_str!("../assets/OFL.txt"), include_str!("../extras/LICENSES.txt"), "\n\n\n", &crate::spotify::program::licenses()];
            ("200 OK", text, parts.concat())
        }
        ("GET", "/api/status") => ("200 OK", "application/json", status(app).to_string()),
        ("GET", "/api/local/browse") => {
            let src = query_param(&r.path, "source").unwrap_or_default();
            let id = query_param(&r.path, "id").unwrap_or_default();
            let p = query_param(&r.path, "path").unwrap_or_default();
            match app.local_browse(&src, &id, &p) {
                Ok(b) => ("200 OK", "application/json", json!({ "ok": true, "browse": b }).to_string()),
                Err(e) => ("400 Bad Request", "application/json", json!({ "ok": false, "error": e }).to_string()),
            }
        }
        ("GET", "/api/local/albums") => {
            let q = query_param(&r.path, "q").unwrap_or_default();
            let albums = app.local.library.list_albums(&q);
            ("200 OK", "application/json", json!({ "ok": true, "albums": albums }).to_string())
        }
        ("GET", "/api/local/album") => {
            let id = query_param(&r.path, "id").unwrap_or_default();
            match app.local.library.get_album(&id) {
                Some(a) => ("200 OK", "application/json", json!({ "ok": true, "album": a }).to_string()),
                None => ("404 Not Found", "application/json", json!({ "ok": false, "error": "not_found" }).to_string()),
            }
        }
        ("GET", "/api/log") => ("200 OK", text, crate::read_log()),
        ("POST", _) if !r.own_page => ("403 Forbidden", text, "only from the page of this device".to_string()),
        ("POST", _) if r.too_large => ("413 Content Too Large", "application/json", json!({ "ok": false, "error": "too_large" }).to_string()),
        ("POST", p) => match act(app, p, &r.body) {
            Some(Ok(v)) => ("200 OK", "application/json", v.to_string()),
            Some(Err(e)) => ("400 Bad Request", "application/json", json!({ "ok": false, "error": e }).to_string()),
            None => ("404 Not Found", text, String::new()),
        },
        _ => ("404 Not Found", text, String::new()),
    };
    let head = format!(
        "HTTP/1.1 {code}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Frame-Options: DENY\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    );
    socket.write_all(head.as_bytes())?;
    socket.write_all(body.as_bytes())
}

pub fn serve(app: Arc<App>, port: u16) {
    let listener = loop {
        match TcpListener::bind(("0.0.0.0", port)) {
            Ok(l) => break system::small_segments(l),
            Err(e) => log!("the web page is not available on port {port}: {e}"),
        }
        std::thread::sleep(Duration::from_secs(2));
    };
    let open = Arc::new(AtomicUsize::new(0));
    for socket in listener.incoming().flatten() {
        let local = socket.peer_addr().is_ok_and(|p| net::is_local(p.ip()));
        if !local || open.load(Ordering::SeqCst) >= 16 {
            continue;
        }
        let (app, open) = (app.clone(), open.clone());
        open.fetch_add(1, Ordering::SeqCst);
        std::thread::spawn(move || {
            let _ = answer(&app, socket);
            open.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreign_names_are_refused() {
        assert!(["192.168.1.5", "192.168.1.5:8080", "rooNAA.local", "localhost:80"].iter().all(|h| is_own_host(h)));
        assert!(["", "evil.example", "192.168.1.5.evil.example:80", "local"].iter().all(|h| !is_own_host(h)));
    }

    #[test]
    fn the_page_is_the_same_when_compressed() {
        for a in &ASSETS {
            let mut back = Vec::new();
            flate2::read::GzDecoder::new(a.gzip).read_to_end(&mut back).unwrap();
            assert_eq!(back, a.plain);
        }
    }

    #[test]
    fn a_change_leaves_the_rest_alone() {
        let mut v = json!({ "a": 1, "t": { "x": 1, "y": 2 } });
        merge(&mut v, json!({ "t": { "x": 5 } }));
        assert_eq!(v, json!({ "a": 1, "t": { "x": 5, "y": 2 } }));
    }
}

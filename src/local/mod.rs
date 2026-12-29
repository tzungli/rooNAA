//! Local music folder playback: USB storage, SMB/NAS shared folders, and browser folder streaming.

pub mod library;
pub mod storage;
pub mod stream_file;
pub mod tags;

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::dlna::decode::{self, Failure, Info, Source};
use crate::dlna::dsd;
use crate::now::{Art, Heard, Phase, Song};
use crate::remote::Action;
use crate::settings::{MusicFolder, SmbShare};
use crate::stream::{Encoding, Format, Stream};
use crate::wire::State;
use crate::{locked, log, App, Origin};

use self::library::Library;
use self::storage::{BrowseResult, Storage};
use self::stream_file::{BufferedFile, StreamingFile, StreamingTrack};
use self::tags::{ext_of, is_audio_file, probe_meta, sort_tracks, title_from_filename};

const FULL: u32 = 65536;
const FRAME: usize = 8;
const BUFFER_S: u64 = 6;
const START_MS: u64 = 250;
const CHUNK: usize = 384 * FRAME;
const BROWSER_DIR: &str = "/run/roona-browser";
const STREAM_START_BYTES: u64 = 256 << 10;
pub const MAX_BROWSER_TRACK: usize = 512 << 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueItem {
    pub name: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub disc: Option<u32>,
    pub track: Option<u32>,
    pub format: String,
    pub duration_s: Option<f64>,
    #[serde(skip)]
    pub file: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BrowserTrackInput {
    pub name: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub album: String,
    #[serde(default)]
    pub disc: Option<u32>,
    #[serde(default)]
    pub track: Option<u32>,
    #[serde(default)]
    pub duration_s: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LocalError {
    pub code: &'static str,
    pub detail: String,
}

#[derive(Default)]
struct PlayerState {
    /// "usb", "smb", "browser", or ""
    source: String,
    /// Folder or mount label for display
    folder: String,
    queue: Vec<QueueItem>,
    index: usize,
    paused: bool,
    playing: bool,
    /// Monotonic command generation; bumps on play/stop/jump/seek/prev/next.
    gen: u64,
    /// Pending seek position in seconds for the current generation.
    seek_to: f64,
    /// Browser streaming session id.
    browser_session: u64,
    /// Active progressive-streaming files for the browser session: track index -> handle.
    browser_files: HashMap<usize, Arc<StreamingTrack>>,
    /// Next track index requested from browser (current if missing, else index + 1 for gapless).
    browser_want: Option<(u64, usize)>,
    /// Active stream id for `Origin::Local`.
    stream_id: u32,
    /// Active segments inside the current gapless stream.
    segments: Vec<Segment>,
    /// Active playback format info for status display.
    codec: String,
    source_dsd: bool,
    source_rate: u32,
    position_s: f64,
    duration_s: Option<f64>,
    stop: Arc<AtomicBool>,
}

#[derive(Clone)]
struct Segment {
    first: u64,
    frame_rate: u32,
    offset: f64,
    index: usize,
    item: QueueItem,
    info: Info,
    picture: Option<Arc<[u8]>>,
}

pub struct Local {
    state: Mutex<PlayerState>,
    wake: Condvar,
    pub storage: Storage,
    pub library: Library,
    pub gain: AtomicU32,
    pub failure: Mutex<Option<LocalError>>,
}

impl Default for Local {
    fn default() -> Self {
        Self {
            state: Mutex::new(PlayerState::default()),
            wake: Condvar::new(),
            storage: Storage::default(),
            library: Library::default(),
            gain: AtomicU32::new(FULL),
            failure: Mutex::new(None),
        }
    }
}

fn browser_dir() -> PathBuf {
    let dir = PathBuf::from(BROWSER_DIR);
    if fs::create_dir_all(&dir).is_ok() {
        return dir;
    }
    let fallback = std::env::temp_dir().join("roona-browser");
    let _ = fs::create_dir_all(&fallback);
    fallback
}

fn cleanup_browser_files(files: &mut HashMap<usize, Arc<StreamingTrack>>, keep_from: usize) {
    let remove: Vec<usize> = files.keys().copied().filter(|&k| k < keep_from).collect();
    for k in remove {
        if let Some(t) = files.remove(&k) {
            t.fail();
            let _ = fs::remove_file(&t.path);
        }
    }
}

fn clear_all_browser_files(files: &mut HashMap<usize, Arc<StreamingTrack>>) {
    for (_, t) in files.drain() {
        t.fail();
        let _ = fs::remove_file(&t.path);
    }
}

fn song_from_segment(seg: &Segment) -> Song {
    let mut song = Song {
        title: seg.item.title.clone(),
        artist: seg.item.artist.clone(),
        album: seg.item.album.clone(),
        format: if seg.info.dsd {
            crate::now::format_name(true, seg.info.rate, 1)
        } else {
            let base = crate::now::format_name(false, seg.info.rate, seg.info.bits);
            if seg.info.codec.is_empty() { base } else { format!("{} {}", seg.info.codec, base.trim_start_matches("PCM ")) }
        },
        duration: seg.info.duration.or(seg.item.duration_s),
        art: seg.picture.clone().map(|p| vec![Art::Data(p)]).unwrap_or_default(),
    };
    if let Some(tags) = &seg.info.tags {
        tags.complete(&mut song);
    }
    if song.title.is_empty() {
        song.title = title_from_filename(&seg.item.name);
    }
    song
}

impl App {
    pub fn local_status(&self) -> Value {
        let s = locked(&self.local.state);
        let err = locked(&self.local.failure).clone();
        let shares = locked(&self.settings).smb.clone();
        let folders = locked(&self.settings).music_folders.clone();
        let usb = self.local.storage.usb_drives();
        let smb = self.local.storage.smb_statuses(&shares);
        let library = self.local.library.status(&folders);
        let current = s.queue.get(s.index).cloned();
        json!({
            "source": s.source,
            "folder": s.folder,
            "playing": s.playing,
            "paused": s.paused,
            "index": s.index,
            "total": s.queue.len(),
            "current": current,
            "queue": s.queue,
            "codec": s.codec,
            "source_dsd": s.source_dsd,
            "source_rate": s.source_rate,
            "position_s": s.position_s,
            "duration_s": s.duration_s,
            "browser_session": s.browser_session,
            "browser_want": s.browser_want.map(|(sess, idx)| json!({ "session": sess, "index": idx })),
            "usb": usb,
            "smb": smb,
            "library": library,
            "error": err,
        })
    }

    pub fn local_browse(&self, source: &str, id: &str, path: &str) -> Result<BrowseResult, String> {
        self.local.storage.browse(source, id, path)
    }

    pub fn local_play_folder(&self, source: &str, id: &str, rel_path: &str, start_index: usize) -> Result<Value, String> {
        let browse = self.local.storage.browse(source, id, rel_path)?;
        if browse.tracks.is_empty() {
            return Err("empty_folder".into());
        }
        let (root, _, _) = self.local.storage.resolve_path(source, id, rel_path)?;
        let queue: Vec<QueueItem> = browse
            .tracks
            .into_iter()
            .map(|t| {
                let full = root.join(&t.path);
                QueueItem {
                    name: t.name,
                    title: t.title,
                    artist: t.artist,
                    album: t.album,
                    disc: t.disc,
                    track: t.track,
                    format: t.format,
                    duration_s: t.duration_s,
                    file: Some(full),
                }
            })
            .collect();
        let idx = start_index.min(queue.len() - 1);
        let folder = if browse.path.is_empty() { browse.label } else { format!("{}/{}", browse.label, browse.path) };
        let mut st = locked(&self.local.state);
        clear_all_browser_files(&mut st.browser_files);
        st.stop.store(true, Ordering::SeqCst);
        st.stop = Arc::new(AtomicBool::new(false));
        st.source = source.to_string();
        st.folder = folder;
        st.queue = queue;
        st.index = idx;
        st.paused = false;
        st.playing = true;
        st.seek_to = 0.0;
        st.browser_want = None;
        st.segments.clear();
        st.gen += 1;
        *locked(&self.local.failure) = None;
        self.local.wake.notify_all();
        Ok(json!({ "ok": true, "total": st.queue.len(), "index": idx }))
    }

    pub fn local_browser_queue(&self, folder: String, inputs: Vec<BrowserTrackInput>, start_index: usize) -> Result<Value, String> {
        let mut queue: Vec<QueueItem> = inputs
            .into_iter()
            .filter(|t| is_audio_file(&t.name))
            .map(|t| {
                let title = if t.title.is_empty() { title_from_filename(&t.name) } else { t.title };
                let format = ext_of(&t.name).to_ascii_uppercase();
                QueueItem {
                    name: t.name,
                    title,
                    artist: t.artist,
                    album: t.album,
                    disc: t.disc,
                    track: t.track,
                    format,
                    duration_s: t.duration_s,
                    file: None,
                }
            })
            .collect();
        if queue.is_empty() {
            return Err("empty_folder".into());
        }
        sort_tracks(&mut queue, |t| (t.disc, t.track, &t.name));
        let idx = start_index.min(queue.len() - 1);
        let mut st = locked(&self.local.state);
        clear_all_browser_files(&mut st.browser_files);
        st.stop.store(true, Ordering::SeqCst);
        st.stop = Arc::new(AtomicBool::new(false));
        st.browser_session += 1;
        let session = st.browser_session;
        st.source = "browser".into();
        st.folder = if folder.is_empty() { "Browser".into() } else { folder };
        st.queue = queue;
        st.index = idx;
        st.paused = false;
        st.playing = true;
        st.seek_to = 0.0;
        st.browser_want = Some((session, idx));
        st.segments.clear();
        st.gen += 1;
        *locked(&self.local.failure) = None;
        self.local.wake.notify_all();
        Ok(json!({ "ok": true, "session": session, "index": idx, "total": st.queue.len(), "queue": st.queue }))
    }

    /// Progressively streams a browser-uploaded audio file into `/run/roona-browser`,
    /// waking playback as soon as the initial 256 KiB buffer arrives.
    pub fn local_browser_receive(&self, session: u64, index: usize, reader: &mut dyn Read, length: usize) -> Result<Value, String> {
        if length == 0 || length > MAX_BROWSER_TRACK {
            return Err("too_large".into());
        }
        let ext = {
            let st = locked(&self.local.state);
            if st.source != "browser" || st.browser_session != session {
                return Err("stale_session".into());
            }
            let Some(item) = st.queue.get(index) else { return Err("bad_index".into()) };
            ext_of(&item.name)
        };
        let dir = browser_dir();
        let path = dir.join(format!("s{session}-{index}.{}", if ext.is_empty() { "bin" } else { &ext }));
        let mut out = File::create(&path).map_err(|e| format!("io: {e}"))?;
        let track = StreamingTrack::new(path.clone(), length as u64);
        {
            let mut st = locked(&self.local.state);
            if st.source != "browser" || st.browser_session != session {
                let _ = fs::remove_file(&path);
                return Err("stale_session".into());
            }
            st.browser_files.insert(index, track.clone());
            if st.browser_want == Some((session, index)) {
                st.browser_want = None;
            }
            self.local.wake.notify_all();
        }

        let mut buf = vec![0u8; 64 << 10];
        let mut written = 0u64;
        let mut woke_player = false;
        let target = length as u64;
        while written < target {
            let want = ((target - written) as usize).min(buf.len());
            match reader.read(&mut buf[..want]) {
                Ok(0) => {
                    track.fail();
                    let _ = fs::remove_file(&path);
                    let mut st = locked(&self.local.state);
                    if st.browser_session == session {
                        st.browser_files.remove(&index);
                    }
                    self.local.wake.notify_all();
                    return Err("incomplete".into());
                }
                Ok(n) => {
                    if let Err(e) = out.write_all(&buf[..n]).and_then(|()| out.flush()) {
                        track.fail();
                        let _ = fs::remove_file(&path);
                        let mut st = locked(&self.local.state);
                        if st.browser_session == session {
                            st.browser_files.remove(&index);
                        }
                        self.local.wake.notify_all();
                        return Err(format!("io: {e}"));
                    }
                    written += n as u64;
                    track.advance(written);
                    if !woke_player && written >= STREAM_START_BYTES.min(target) {
                        woke_player = true;
                        self.local.wake.notify_all();
                    }
                }
                Err(e) => {
                    track.fail();
                    let _ = fs::remove_file(&path);
                    let mut st = locked(&self.local.state);
                    if st.browser_session == session {
                        st.browser_files.remove(&index);
                    }
                    self.local.wake.notify_all();
                    return Err(format!("io: {e}"));
                }
            }
        }
        drop(out);
        track.finish(written);
        let meta = probe_meta(&path);
        let mut st = locked(&self.local.state);
        if st.source != "browser" || st.browser_session != session {
            let _ = fs::remove_file(&path);
            return Err("stale_session".into());
        }
        if let Some(item) = st.queue.get_mut(index) {
            if !meta.title.is_empty() {
                item.title = meta.title;
            }
            if !meta.artist.is_empty() {
                item.artist = meta.artist;
            }
            if !meta.album.is_empty() {
                item.album = meta.album;
            }
            if !meta.format.is_empty() {
                item.format = meta.format;
            }
            if meta.duration_s.is_some() {
                item.duration_s = meta.duration_s;
            }
        }
        self.local.wake.notify_all();
        Ok(json!({ "ok": true, "session": session, "index": index }))
    }

    pub fn local_seek(&self, seconds: f64) -> Result<Value, String> {
        let mut st = locked(&self.local.state);
        if !st.playing || st.queue.is_empty() {
            return Err("not_possible".into());
        }
        let target = seconds.max(0.0);
        let clamped = st.duration_s.map_or(target, |d| target.min((d - 0.5).max(0.0)));
        st.stop.store(true, Ordering::SeqCst);
        st.stop = Arc::new(AtomicBool::new(false));
        st.seek_to = clamped;
        st.position_s = clamped;
        st.segments.clear();
        st.gen += 1;
        self.local.wake.notify_all();
        Ok(json!({ "ok": true, "position_s": clamped }))
    }

    pub fn local_jump(&self, index: usize) -> Result<Value, String> {
        let mut st = locked(&self.local.state);
        if index >= st.queue.len() {
            return Err("bad_index".into());
        }
        st.stop.store(true, Ordering::SeqCst);
        st.stop = Arc::new(AtomicBool::new(false));
        st.index = index;
        st.paused = false;
        st.playing = true;
        st.seek_to = 0.0;
        st.segments.clear();
        if st.source == "browser" && !st.browser_files.contains_key(&index) {
            st.browser_want = Some((st.browser_session, index));
        }
        st.gen += 1;
        *locked(&self.local.failure) = None;
        self.local.wake.notify_all();
        Ok(json!({ "ok": true, "index": index }))
    }

    pub fn local_stop(&self) {
        let mut st = locked(&self.local.state);
        st.stop.store(true, Ordering::SeqCst);
        st.stop = Arc::new(AtomicBool::new(false));
        st.playing = false;
        st.paused = false;
        st.browser_want = None;
        st.segments.clear();
        st.gen += 1;
        let mut s = locked(&self.stream);
        if s.as_ref().is_some_and(|a| a.from == Origin::Local) {
            self.replace_stream(&mut s, None);
        }
        self.local.wake.notify_all();
    }

    pub fn local_actions(&self) -> Vec<Action> {
        let st = locked(&self.local.state);
        if st.queue.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        if st.index > 0 || st.playing {
            out.push(Action::Previous);
        }
        if st.playing && !st.paused {
            out.push(Action::Pause);
        } else {
            out.push(Action::Play);
        }
        if st.index + 1 < st.queue.len() {
            out.push(Action::Next);
        }
        out
    }

    pub fn local_control(&self, action: Action) -> Result<(), String> {
        match action {
            Action::Play => {
                let mut st = locked(&self.local.state);
                if st.queue.is_empty() {
                    return Err("not_possible".into());
                }
                if st.playing && st.paused {
                    st.paused = false;
                    if let Some(a) = locked(&self.stream).as_mut().filter(|a| a.from == Origin::Local) {
                        a.stream.paused = false;
                    }
                } else if !st.playing {
                    st.stop.store(true, Ordering::SeqCst);
                    st.stop = Arc::new(AtomicBool::new(false));
                    st.paused = false;
                    st.playing = true;
                    if st.source == "browser" && !st.browser_files.contains_key(&st.index) {
                        st.browser_want = Some((st.browser_session, st.index));
                    }
                    st.gen += 1;
                    self.local.wake.notify_all();
                }
                Ok(())
            }
            Action::Pause => {
                let mut st = locked(&self.local.state);
                if !st.playing {
                    return Err("not_possible".into());
                }
                st.paused = true;
                if let Some(a) = locked(&self.stream).as_mut().filter(|a| a.from == Origin::Local) {
                    a.stream.paused = true;
                }
                Ok(())
            }
            Action::Next => {
                let next = {
                    let st = locked(&self.local.state);
                    if st.index + 1 >= st.queue.len() {
                        return Err("not_possible".into());
                    }
                    st.index + 1
                };
                self.local_jump(next).map(|_| ())
            }
            Action::Previous => {
                let target = {
                    let st = locked(&self.local.state);
                    if st.queue.is_empty() {
                        return Err("not_possible".into());
                    }
                    if st.position_s > 3.0 || st.index == 0 { st.index } else { st.index - 1 }
                };
                self.local_jump(target).map(|_| ())
            }
        }
    }

    pub fn local_song(&self) -> Option<Heard> {
        let st = locked(&self.local.state);
        if !st.playing || st.queue.is_empty() {
            return None;
        }
        let phase = if st.paused {
            Phase::Paused
        } else if locked(&self.stream).as_ref().is_some_and(|a| a.from == Origin::Local && a.stream.state() == State::Playing) {
            Phase::Playing
        } else {
            Phase::Between
        };
        let (seg, next_seg) = if let Some(cur) = st.segments.iter().find(|g| g.index == st.index) {
            (Some(cur), st.segments.iter().find(|g| g.index == st.index + 1))
        } else {
            (st.segments.last(), None)
        };
        let song = match seg {
            Some(g) => song_from_segment(g),
            None => {
                let item = st.queue.get(st.index)?;
                Song {
                    title: item.title.clone(),
                    artist: item.artist.clone(),
                    album: item.album.clone(),
                    format: item.format.clone(),
                    duration: item.duration_s,
                    art: Vec::new(),
                }
            }
        };
        let next = next_seg.map(song_from_segment).or_else(|| {
            st.queue.get(st.index + 1).map(|item| Song {
                title: item.title.clone(),
                artist: item.artist.clone(),
                album: item.album.clone(),
                format: item.format.clone(),
                duration: item.duration_s,
                art: Vec::new(),
            })
        });
        Some(Heard { song, next, phase, position: st.position_s })
    }

    pub fn local_smb_save(&self, mut share: SmbShare) -> Result<Value, String> {
        if share.id.is_empty() {
            share.id = format!("smb-{}", crate::now_us() % 1_000_000_000);
        }
        storage::validate_smb(&share)?;
        let mut settings = locked(&self.settings).clone();
        if let Some(existing) = settings.smb.iter_mut().find(|s| s.id == share.id) {
            if share.password.is_empty() && !existing.password.is_empty() && share.username == existing.username {
                share.password = existing.password.clone();
            }
            *existing = share.clone();
        } else {
            settings.smb.push(share.clone());
        }
        crate::system::save_settings(&settings).map_err(|e| format!("card: {e}"))?;
        *locked(&self.settings) = settings;
        let _ = self.local.storage.unmount_smb(&share.id);
        let mount_res = self.local.storage.mount_smb(&share);
        Ok(json!({ "ok": true, "id": share.id, "mounted": mount_res.is_ok(), "mount_error": mount_res.err() }))
    }

    pub fn local_smb_connect(&self, id: &str, connect: bool) -> Result<Value, String> {
        if !connect {
            self.local.storage.unmount_smb(id)?;
            return Ok(json!({ "ok": true, "mounted": false }));
        }
        let share = locked(&self.settings).smb.iter().find(|s| s.id == id).cloned().ok_or("not_found")?;
        self.local.storage.mount_smb(&share)?;
        Ok(json!({ "ok": true, "mounted": true }))
    }

    pub fn local_smb_delete(&self, id: &str) -> Result<Value, String> {
        let _ = self.local.storage.unmount_smb(id);
        let mut settings = locked(&self.settings).clone();
        settings.smb.retain(|s| s.id != id);
        crate::system::save_settings(&settings).map_err(|e| format!("card: {e}"))?;
        *locked(&self.settings) = settings;
        Ok(json!({ "ok": true }))
    }

    pub fn local_library_scan(self: &Arc<Self>) -> Result<Value, String> {
        let app = self.clone();
        let folders = locked(&self.settings).music_folders.clone();
        std::thread::Builder::new()
            .name("local-scan".into())
            .spawn(move || app.local.library.scan_folders(&app.local.storage, &folders))
            .map_err(|e| e.to_string())?;
        Ok(json!({ "ok": true }))
    }

    pub fn local_folder_add(self: &Arc<Self>, mut folder: MusicFolder) -> Result<Value, String> {
        if !matches!(folder.source.as_str(), "usb" | "smb") || !storage::valid_id(&folder.id) {
            return Err("invalid_folder".into());
        }
        let (_, _, root_label) = self.local.storage.resolve_path(&folder.source, &folder.id, &folder.path)?;
        if folder.label.trim().is_empty() {
            folder.label = if folder.path.is_empty() { root_label } else { format!("{root_label}/{}", folder.path) };
        }
        let mut settings = locked(&self.settings).clone();
        if !settings.music_folders.iter().any(|f| f.source == folder.source && f.id == folder.id && f.path == folder.path) {
            settings.music_folders.push(folder);
            crate::system::save_settings(&settings).map_err(|e| format!("card: {e}"))?;
            *locked(&self.settings) = settings;
        }
        self.local_library_scan()
    }

    pub fn local_folder_remove(self: &Arc<Self>, source: &str, id: &str, path: &str) -> Result<Value, String> {
        let mut settings = locked(&self.settings).clone();
        settings.music_folders.retain(|f| !(f.source == source && f.id == id && f.path == path));
        crate::system::save_settings(&settings).map_err(|e| format!("card: {e}"))?;
        *locked(&self.settings) = settings;
        self.local_library_scan()
    }

    pub fn local_play_album(&self, album_id: &str, start_index: usize) -> Result<Value, String> {
        let album = self.local.library.get_album(album_id).ok_or("not_found")?;
        if album.tracks.is_empty() {
            return Err("empty_folder".into());
        }
        let (root, _) = self.local.storage.resolve_root(&album.source, &album.mount_id)?;
        let queue: Vec<QueueItem> = album
            .tracks
            .iter()
            .map(|t| QueueItem {
                name: t.name.clone(),
                title: t.title.clone(),
                artist: if t.artist.is_empty() { album.artist.clone() } else { t.artist.clone() },
                album: album.title.clone(),
                disc: t.disc,
                track: t.track,
                format: t.format.clone(),
                duration_s: t.duration_s,
                file: Some(root.join(&t.rel_path)),
            })
            .collect();
        let idx = start_index.min(queue.len() - 1);
        let mut st = locked(&self.local.state);
        clear_all_browser_files(&mut st.browser_files);
        st.stop.store(true, Ordering::SeqCst);
        st.stop = Arc::new(AtomicBool::new(false));
        st.source = album.source;
        st.folder = album.title;
        st.queue = queue;
        st.index = idx;
        st.paused = false;
        st.playing = true;
        st.seek_to = 0.0;
        st.browser_want = None;
        st.segments.clear();
        st.gen += 1;
        *locked(&self.local.failure) = None;
        self.local.wake.notify_all();
        Ok(json!({ "ok": true, "total": st.queue.len(), "index": idx }))
    }
}

/// Background watcher: polls USB storage devices and updates active track position.
pub fn watch(app: Arc<App>) {
    app.local.library.load_from_disk();
    // Auto-mount saved SMB shares once on boot (best effort)
    let saved_smb = locked(&app.settings).smb.clone();
    for share in saved_smb {
        let _ = app.local.storage.mount_smb(&share);
    }
    let mut last_usb = Instant::now() - Duration::from_secs(10);
    loop {
        if last_usb.elapsed() >= Duration::from_secs(2) {
            app.local.storage.poll_usb();
            last_usb = Instant::now();
        }
        update_position(&app);
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn update_position(app: &App) {
    let mut st = locked(&app.local.state);
    if !st.playing || st.segments.is_empty() {
        return;
    }
    let id = st.stream_id;
    let played = locked(&app.stream)
        .as_ref()
        .filter(|a| a.from == Origin::Local && a.stream.id == id)
        .map(|a| a.stream.played);
    let Some(played) = played else { return };
    if let Some(pos) = st.segments.iter().rposition(|g| g.first <= played) {
        let (idx, p, dur, codec, source_dsd, source_rate) = {
            let seg = &st.segments[pos];
            let p = seg.offset + played.saturating_sub(seg.first) as f64 / seg.frame_rate as f64;
            let dur = seg.info.duration.or(seg.item.duration_s);
            (seg.index, p, dur, seg.info.codec.to_string(), seg.info.dsd, seg.info.rate)
        };
        st.index = idx;
        st.position_s = dur.map_or(p, |d| p.min(d));
        st.duration_s = dur;
        st.codec = codec;
        st.source_dsd = source_dsd;
        st.source_rate = source_rate;
        if st.source == "browser" {
            cleanup_browser_files(&mut st.browser_files, idx);
        }
    }
}

/// Playback supervisor thread for `Origin::Local`.
pub fn supervise(app: Arc<App>) {
    let mut seen_gen = 0u64;
    loop {
        let (gen, start_index, seek_to, stop) = {
            let mut st = locked(&app.local.state);
            while !st.playing || st.gen == seen_gen {
                st = app.local.wake.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            seen_gen = st.gen;
            (st.gen, st.index, st.seek_to, st.stop.clone())
        };
        let worker = Worker { app: app.clone(), gen, stop };
        if let Err(e) = worker.run(start_index, seek_to) {
            log!("local playback error: {e}");
            *locked(&app.local.failure) = Some(LocalError { code: e.code(), detail: e.to_string() });
            let mut st = locked(&app.local.state);
            if st.gen == gen {
                st.playing = false;
                st.browser_want = None;
            }
        }
    }
}

enum TrackInput {
    File(PathBuf),
    Stream(Arc<StreamingTrack>),
}

struct Open {
    id: u32,
    format: Format,
    written: u64,
}

enum Outcome {
    Done,
    Gone,
}

struct Worker {
    app: Arc<App>,
    gen: u64,
    stop: Arc<AtomicBool>,
}

impl Worker {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst) || locked(&self.app.local.state).gen != self.gen
    }

    fn with_stream<T>(&self, id: u32, f: impl FnOnce(&mut Stream) -> T) -> Option<T> {
        if self.stopped() {
            return None;
        }
        locked(&self.app.stream).as_mut().filter(|a| a.from == Origin::Local && a.stream.id == id).map(|a| f(&mut a.stream))
    }

    fn wait_for_file(&self, index: usize) -> Option<(TrackInput, QueueItem)> {
        let mut st = locked(&self.app.local.state);
        loop {
            if self.stop.load(Ordering::SeqCst) || st.gen != self.gen || !st.playing {
                return None;
            }
            let item = st.queue.get(index)?.clone();
            if let Some(p) = &item.file {
                return Some((TrackInput::File(p.clone()), item));
            }
            if st.source == "browser" {
                if let Some(track) = st.browser_files.get(&index) {
                    if track.is_failed() {
                        return None;
                    }
                    if track.is_ready_to_play(STREAM_START_BYTES) {
                        return Some((TrackInput::Stream(track.clone()), item));
                    }
                } else {
                    st.browser_want = Some((st.browser_session, index));
                }
                let (guard, _) = self.app.local.wake.wait_timeout(st, Duration::from_millis(200)).unwrap_or_else(|e| e.into_inner());
                st = guard;
            } else {
                return None;
            }
        }
    }

    fn request_browser_prefetch(&self, next_index: usize) {
        let mut st = locked(&self.app.local.state);
        if st.gen == self.gen && st.source == "browser" && next_index < st.queue.len() && !st.browser_files.contains_key(&next_index) {
            st.browser_want = Some((st.browser_session, next_index));
        }
    }

    fn prepare(&self, input: &TrackInput, name: &str, at: f64) -> Result<(Box<dyn Source>, f64, Info, Option<Arc<[u8]>>), Failure> {
        let mut source = match input {
            TrackInput::File(path) => decode::open_from(BufferedFile::open(path)?, "", name)?,
            TrackInput::Stream(track) => decode::open_from(StreamingFile::open(track.clone(), self.stop.clone())?, "", name)?,
        };
        let mut original = source.info().clone();
        let mut picture = original.tags.as_ref().and_then(|t| t.picture.clone());
        if picture.is_none() {
            if let Some(at_pos) = original.tags_at {
                let id3_path = match input {
                    TrackInput::File(p) => Some(p.as_path()),
                    TrackInput::Stream(t) if t.is_done() => Some(t.path.as_path()),
                    TrackInput::Stream(_) => None,
                };
                if let Some(p) = id3_path {
                    if let Ok(f2) = File::open(p) {
                        if let Ok(tags) = decode::read_id3(f2, at_pos) {
                            picture = tags.picture.clone();
                            original.tags = Some(Arc::new(tags));
                        }
                    }
                }
            }
        }
        let (dsd, device) = (locked(&self.app.settings).dsd, locked(&self.app.device).clone());
        let device = device.ok_or(Failure::Device("no_device"))?;
        let takes = |encoding, rate| device.plan(&Format { encoding, rate, channels: 2 }, 32, dsd).is_some();
        if original.dsd {
            if !takes(Encoding::DsdU32Be, original.rate) {
                let rate = dsd::ToPcm::rates(original.rate)
                    .into_iter()
                    .find(|r| takes(Encoding::S32Le, *r))
                    .ok_or(Failure::Rate(original.rate))?;
                source = Box::new(dsd::ToPcm::new(source, rate));
            }
        } else if !takes(Encoding::S32Le, original.rate) {
            return Err(Failure::Rate(original.rate));
        }
        let offset = if at > 0.0 { source.seek(at)? } else { 0.0 };
        Ok((source, offset, original, picture))
    }

    fn run(&self, start_index: usize, mut seek_at: f64) -> Result<(), Failure> {
        let mut open: Option<Open> = None;
        let mut index = start_index;
        let mut buf = Vec::new();

        loop {
            if self.stopped() {
                return Ok(());
            }
            let Some((input, item)) = self.wait_for_file(index) else {
                if let Some(o) = open.as_ref() {
                    let _ = self.finish(o);
                }
                let mut st = locked(&self.app.local.state);
                if st.gen == self.gen {
                    st.playing = false;
                    st.browser_want = None;
                }
                return Ok(());
            };
            // Ask browser to prefetch the next track for gapless playback
            self.request_browser_prefetch(index + 1);

            let at = std::mem::take(&mut seek_at);
            let ready = self.prepare(&input, &item.name, at).map(|(s, offset, original, pic)| {
                let i = s.info().clone();
                let fmt = Format { encoding: if i.dsd { Encoding::DsdU32Be } else { Encoding::S32Le }, rate: i.rate, channels: 2 };
                (s, offset, original, pic, fmt, i.bits)
            });

            let fits = matches!((&ready, &open), (Ok(r), Some(o)) if r.4 == o.format && self.with_stream(o.id, |s| !s.is_closed()).unwrap_or(false));
            if let (Some(o), false) = (open.as_mut(), fits) {
                if matches!(self.finish(o), Outcome::Gone) {
                    return Ok(());
                }
            }

            let (mut source, offset, info, picture, format, bits) = ready?;
            let goes_on = |o: &Open| fits && self.with_stream(o.id, |s| s.reopen()).unwrap_or(false);
            let o = match open.take().filter(goes_on) {
                Some(o) => o,
                None => {
                    let (id, paused) = {
                        let mut st = locked(&self.app.local.state);
                        if st.gen != self.gen {
                            return Ok(());
                        }
                        st.stream_id = st.stream_id.wrapping_add(1).max(1);
                        st.segments.clear();
                        (st.stream_id, st.paused)
                    };
                    let rate = format.frame_rate() as u64;
                    let mut stream = Stream::new(id, format, rate * BUFFER_S, rate * START_MS / 1000);
                    if offset > 0.0 {
                        stream.begin_softly();
                    }
                    stream.paused = paused;
                    self.app
                        .begin(Origin::Local, stream, bits, false, |_| {
                            *locked(&self.app.local.failure) = None;
                        })
                        .map_err(|e| if e == "format" { Failure::Rate(format.rate) } else { Failure::Device(e) })?;
                    Open { id, format, written: 0 }
                }
            };

            log!("local: [{}] {} ({} Hz {})", index + 1, item.title, info.rate, if info.dsd { "DSD".into() } else { format!("{} bit", info.bits) });
            {
                let mut st = locked(&self.app.local.state);
                if st.gen != self.gen {
                    return Ok(());
                }
                if st.segments.is_empty() {
                    st.index = index;
                    st.position_s = offset;
                    st.duration_s = info.duration.or(item.duration_s);
                    st.codec = info.codec.to_string();
                    st.source_dsd = info.dsd;
                    st.source_rate = info.rate;
                }
                st.segments.push(Segment {
                    first: o.written,
                    frame_rate: format.frame_rate(),
                    offset,
                    index,
                    item: item.clone(),
                    info,
                    picture,
                });
            }

            let o = open.insert(o);
            while source.next(&mut buf)? {
                if matches!(self.write(o, &buf), Outcome::Gone) {
                    return Ok(());
                }
            }
            drop(source);

            let has_next = {
                let st = locked(&self.app.local.state);
                st.gen == self.gen && index + 1 < st.queue.len()
            };
            if has_next {
                index += 1;
            } else {
                let _ = self.finish(o);
                let mut st = locked(&self.app.local.state);
                if st.gen == self.gen {
                    st.playing = false;
                    st.paused = false;
                    st.browser_want = None;
                    clear_all_browser_files(&mut st.browser_files);
                }
                return Ok(());
            }
        }
    }

    fn write(&self, o: &mut Open, data: &[u8]) -> Outcome {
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
            }
            o.written += (part.len() / FRAME) as u64;
        }
        Outcome::Done
    }

    fn finish(&self, o: &Open) -> Outcome {
        loop {
            if self.stopped() {
                return Outcome::Gone;
            }
            let ended = {
                let mut s = locked(&self.app.stream);
                let Some(a) = s.as_mut().filter(|a| a.from == Origin::Local && a.stream.id == o.id) else {
                    return Outcome::Gone;
                };
                a.stream.end = Some(o.written);
                a.reported_end
            };
            if ended {
                return Outcome::Done;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

//! Standalone Album Library for rooNAA:
//! (1) Imported USB/SMB folders -> recursive tag scan -> compact gzip index on `/boot`
//! (2) Album Wall browsing + Search + on-demand 360x360 JPEG cover thumbnails cached in RAM only
//! (3) Play entire album or from any track via `Origin::Local`

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::{self, File};
use std::hash::{Hash, Hasher};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use image::codecs::jpeg::JpegEncoder;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::dlna::decode;
use crate::settings::MusicFolder;
use crate::{locked, log, system};

use super::storage::Storage;
use super::tags::{is_audio_file, natural_cmp, probe_meta, sort_tracks};

pub const INDEX_FILE: &str = "roona-albums.json.gz";
const MAX_COVER_CACHE: usize = 512;
const THUMB_SIZE: u32 = 360;
const COVER_NAMES: &[&str] = &[
    "cover.jpg", "cover.jpeg", "cover.png", "cover.webp",
    "folder.jpg", "folder.jpeg", "folder.png", "folder.webp",
    "front.jpg", "front.jpeg", "front.png", "album.jpg", "album.png",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlbumTrack {
    pub name: String,
    pub rel_path: String,
    pub title: String,
    pub artist: String,
    pub disc: Option<u32>,
    pub track: Option<u32>,
    pub format: String,
    pub duration_s: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Album {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub source: String,
    pub mount_id: String,
    pub dir_rel: String,
    /// Relative path (inside the mount) to an external cover image, if present.
    pub cover_rel: Option<String>,
    pub format: String,
    #[serde(default)]
    pub added_at: u64,
    pub tracks: Vec<AlbumTrack>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AlbumSummary {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub source: String,
    pub mount_id: String,
    pub track_count: usize,
    pub format: String,
    pub added_at: u64,
}

#[derive(Default)]
struct LibraryData {
    albums: Vec<Album>,
    scanning: bool,
    scanned_files: usize,
    error: Option<String>,
}

#[derive(Default)]
struct CoverCache {
    order: VecDeque<String>,
    map: HashMap<String, Option<Arc<[u8]>>>,
}

impl CoverCache {
    fn get(&self, id: &str) -> Option<Option<Arc<[u8]>>> {
        self.map.get(id).cloned()
    }

    fn insert(&mut self, id: String, val: Option<Arc<[u8]>>) {
        if !self.map.contains_key(&id) {
            if self.order.len() >= MAX_COVER_CACHE {
                if let Some(old) = self.order.pop_front() {
                    self.map.remove(&old);
                }
            }
            self.order.push_back(id.clone());
        }
        self.map.insert(id, val);
    }

    fn clear(&mut self) {
        self.order.clear();
        self.map.clear();
    }
}

#[derive(Default)]
pub struct Library {
    data: Mutex<LibraryData>,
    covers: Mutex<CoverCache>,
}

fn hash_id(parts: &[&str]) -> String {
    let mut h = DefaultHasher::new();
    for p in parts {
        p.hash(&mut h);
        0xffu8.hash(&mut h);
    }
    format!("{:016x}", h.finish())
}

fn find_folder_cover(dir: &Path, dir_rel: &str) -> Option<String> {
    let entries = fs::read_dir(dir).ok()?;
    let mut best: Option<(usize, String)> = None;
    for e in entries.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        if !ft.is_file() && !(ft.is_symlink() && e.path().is_file()) {
            continue;
        }
        let name = e.file_name().to_string_lossy().to_string();
        let lower = name.to_ascii_lowercase();
        if let Some(rank) = COVER_NAMES.iter().position(|&c| c == lower) {
            if best.as_ref().is_none_or(|(r, _)| rank < *r) {
                let rel = if dir_rel.is_empty() { name } else { format!("{dir_rel}/{name}") };
                best = Some((rank, rel));
            }
        }
    }
    best.map(|(_, rel)| rel)
}

fn scan_dir_streaming<F>(root: &Path, dir: &Path, depth: usize, on_dir: &mut F)
where
    F: FnMut(String, PathBuf, Vec<(String, PathBuf)>),
{
    if depth > 12 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else { return };
    let mut audio_files = Vec::new();
    let mut subdirs = Vec::new();
    for e in entries.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || name == "System Volume Information" || name == "$RECYCLE.BIN" {
            continue;
        }
        let p = e.path();
        if ft.is_dir() || (ft.is_symlink() && p.is_dir()) {
            subdirs.push(p);
        } else if (ft.is_file() || (ft.is_symlink() && p.is_file())) && is_audio_file(&name) {
            audio_files.push((name, p));
        }
    }
    if !audio_files.is_empty() {
        let rel = dir.strip_prefix(root).unwrap_or(Path::new("")).to_string_lossy().replace('\\', "/");
        on_dir(rel, dir.to_path_buf(), audio_files);
    }
    subdirs.sort_by(|a, b| natural_cmp(&a.to_string_lossy(), &b.to_string_lossy()));
    for sub in subdirs {
        scan_dir_streaming(root, &sub, depth + 1, on_dir);
    }
}

fn encode_albums_gz(albums: &[Album]) -> Result<Vec<u8>, String> {
    let raw = serde_json::to_vec(albums).map_err(|e| e.to_string())?;
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&raw).map_err(|e| e.to_string())?;
    enc.finish().map_err(|e| e.to_string())
}

fn decode_albums_gz(gz: &[u8]) -> Result<Vec<Album>, String> {
    let mut dec = GzDecoder::new(gz);
    let mut raw = Vec::new();
    dec.read_to_end(&mut raw).map_err(|e| e.to_string())?;
    serde_json::from_slice(&raw).map_err(|e| e.to_string())
}

fn make_thumbnail(bytes: &[u8]) -> Option<Arc<[u8]>> {
    let img = image::load_from_memory(bytes).ok()?;
    let thumb = img.thumbnail(THUMB_SIZE, THUMB_SIZE).to_rgb8();
    let mut out = Cursor::new(Vec::with_capacity(24 * 1024));
    let mut enc = JpegEncoder::new_with_quality(&mut out, 82);
    enc.encode_image(&thumb).ok()?;
    Some(Arc::from(out.into_inner()))
}

fn extract_embedded_cover(path: &Path) -> Option<Vec<u8>> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let file = File::open(path).ok()?;
    let source = decode::open_from(file, "", name).ok()?;
    let info = source.info();
    if let Some(pic) = info.tags.as_ref().and_then(|t| t.picture.as_ref()) {
        return Some(pic.to_vec());
    }
    if let Some(at) = info.tags_at {
        if let Ok(f2) = File::open(path) {
            if let Ok(tags) = decode::read_id3(f2, at) {
                if let Some(pic) = tags.picture {
                    return Some(pic.to_vec());
                }
            }
        }
    }
    None
}

impl Library {
    pub fn load_from_disk(&self) {
        let Some(gz) = system::load_data(INDEX_FILE) else { return };
        match decode_albums_gz(&gz) {
            Ok(albums) => {
                let count = albums.len();
                locked(&self.data).albums = albums;
                log!("album library loaded: {count} albums ({:.1} KB gzip)", gz.len() as f64 / 1024.0);
            }
            Err(e) => log!("album library index could not be read: {e}"),
        }
    }

    pub fn status(&self, folders: &[MusicFolder]) -> Value {
        let d = locked(&self.data);
        let track_count: usize = d.albums.iter().map(|a| a.tracks.len()).sum();
        json!({
            "album_count": d.albums.len(),
            "track_count": track_count,
            "scanning": d.scanning,
            "scanned_files": d.scanned_files,
            "error": d.error,
            "folders": folders,
        })
    }

    pub fn list_albums(&self, query: &str) -> Vec<AlbumSummary> {
        let q = query.trim().to_ascii_lowercase();
        let d = locked(&self.data);
        d.albums
            .iter()
            .filter(|a| {
                if q.is_empty() {
                    return true;
                }
                a.title.to_ascii_lowercase().contains(&q)
                    || a.artist.to_ascii_lowercase().contains(&q)
                    || a.tracks.iter().any(|t| t.title.to_ascii_lowercase().contains(&q) || t.artist.to_ascii_lowercase().contains(&q))
            })
            .map(|a| AlbumSummary {
                id: a.id.clone(),
                title: a.title.clone(),
                artist: a.artist.clone(),
                source: a.source.clone(),
                mount_id: a.mount_id.clone(),
                track_count: a.tracks.len(),
                format: a.format.clone(),
                added_at: a.added_at,
            })
            .collect()
    }

    pub fn get_album(&self, id: &str) -> Option<Album> {
        locked(&self.data).albums.iter().find(|a| a.id == id).cloned()
    }

    pub fn album_cover(&self, storage: &Storage, album_id: &str) -> Option<Arc<[u8]>> {
        if let Some(cached) = locked(&self.covers).get(album_id) {
            return cached;
        }
        let album = self.get_album(album_id)?;
        let (root, _) = storage.resolve_root(&album.source, &album.mount_id).ok()?;
        let raw_bytes = album
            .cover_rel
            .as_ref()
            .and_then(|rel| fs::read(root.join(rel)).ok())
            .or_else(|| album.tracks.first().and_then(|t| extract_embedded_cover(&root.join(&t.rel_path))));
        let thumb = raw_bytes.as_deref().and_then(make_thumbnail);
        locked(&self.covers).insert(album_id.to_string(), thumb.clone());
        thumb
    }

    /// Scans all imported folders synchronously (called on a background thread).
    pub fn scan_folders(&self, storage: &Storage, folders: &[MusicFolder]) {
        {
            let mut d = locked(&self.data);
            if d.scanning {
                return;
            }
            d.scanning = true;
            d.scanned_files = 0;
            d.error = None;
        }

        let mut grouped: BTreeMap<(String, String, String, String), Album> = BTreeMap::new();
        let mut total_scanned = 0usize;
        let mut last_publish_albums = 0usize;
        let mut last_saved_albums = 0usize;
        let mut errors = Vec::new();

        for folder in folders {
            let Ok((root, dir, _)) = storage.resolve_path(&folder.source, &folder.id, &folder.path) else {
                errors.push(format!("{} (not mounted)", folder.label));
                continue;
            };
            scan_dir_streaming(&root, &dir, 0, &mut |dir_rel, dir_path, audio_files| {
                let folder_name = dir_path.file_name().and_then(|n| n.to_str()).unwrap_or("Album").to_string();
                let cover_rel = find_folder_cover(&dir_path, &dir_rel);
                let dir_mtime = fs::metadata(&dir_path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                for (name, path) in audio_files {
                    let meta = probe_meta(&path);
                    let file_mtime = fs::metadata(&path)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs())
                        .unwrap_or(dir_mtime);
                    total_scanned += 1;
                    if total_scanned <= 10 || total_scanned % 4 == 0 {
                        locked(&self.data).scanned_files = total_scanned;
                    }
                    let album_title = if meta.album.is_empty() { folder_name.clone() } else { meta.album.clone() };
                    let rel_path = if dir_rel.is_empty() { name.clone() } else { format!("{dir_rel}/{name}") };
                    let key = (folder.source.clone(), folder.id.clone(), dir_rel.clone(), album_title.clone());
                    let entry_album = grouped.entry(key).or_insert_with(|| Album {
                        id: hash_id(&[&folder.source, &folder.id, &dir_rel, &album_title]),
                        title: album_title,
                        artist: meta.artist.clone(),
                        source: folder.source.clone(),
                        mount_id: folder.id.clone(),
                        dir_rel: dir_rel.clone(),
                        cover_rel: cover_rel.clone(),
                        format: meta.format.clone(),
                        added_at: file_mtime.max(dir_mtime),
                        tracks: Vec::new(),
                    });
                    if file_mtime > entry_album.added_at {
                        entry_album.added_at = file_mtime;
                    }
                    if entry_album.artist.is_empty() && !meta.artist.is_empty() {
                        entry_album.artist = meta.artist.clone();
                    }
                    entry_album.tracks.push(AlbumTrack {
                        name,
                        rel_path,
                        title: meta.title,
                        artist: meta.artist,
                        disc: meta.disc,
                        track: meta.track,
                        format: meta.format,
                        duration_s: meta.duration_s,
                    });
                }
                // Incrementally publish albums to the UI so covers appear live while scanning large NAS trees
                if grouped.len() >= last_publish_albums + 4 || (last_publish_albums == 0 && !grouped.is_empty()) {
                    let mut snap: Vec<Album> = grouped.values().cloned().collect();
                    for a in &mut snap {
                        sort_tracks(&mut a.tracks, |t| (t.disc, t.track, &t.name));
                    }
                    snap.sort_by(|a, b| natural_cmp(&a.title, &b.title));
                    let snap_len = snap.len();
                    last_publish_albums = snap_len;
                    if snap_len >= last_saved_albums + 50 {
                        if let Ok(gz) = encode_albums_gz(&snap) {
                            if system::save_data(INDEX_FILE, &gz).is_ok() {
                                last_saved_albums = snap_len;
                                log!("album library checkpoint saved: {snap_len} albums ({total_scanned} tracks)");
                            }
                        }
                    }
                    let mut d = locked(&self.data);
                    d.albums = snap;
                    d.scanned_files = total_scanned;
                }
            });
        }

        let mut albums: Vec<Album> = grouped.into_values().collect();
        for a in &mut albums {
            sort_tracks(&mut a.tracks, |t| (t.disc, t.track, &t.name));
        }
        albums.sort_by(|a, b| natural_cmp(&a.title, &b.title));

        let save_err = match encode_albums_gz(&albums) {
            Ok(gz) => system::save_data(INDEX_FILE, &gz).err().map(|e| format!("card: {e}")),
            Err(e) => Some(e),
        };
        if let Some(e) = save_err {
            errors.push(e);
        }

        let album_count = albums.len();
        {
            let mut d = locked(&self.data);
            d.albums = albums;
            d.scanning = false;
            d.scanned_files = total_scanned;
            d.error = if errors.is_empty() { None } else { Some(errors.join("; ")) };
        }
        locked(&self.covers).clear();
        log!("album library scan complete: {album_count} albums, {total_scanned} tracks");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gzip_index_roundtrips_and_search_matches() {
        let albums = vec![
            Album {
                id: "aaa".into(),
                title: "Waltz for Debby".into(),
                artist: "Bill Evans Trio".into(),
                source: "usb".into(),
                mount_id: "demo".into(),
                dir_rel: "Jazz".into(),
                cover_rel: None,
                format: "FLAC 96 kHz / 24 bit".into(),
                added_at: 1_700_000_000,
                tracks: vec![AlbumTrack {
                    name: "01.flac".into(),
                    rel_path: "Jazz/01.flac".into(),
                    title: "My Foolish Heart".into(),
                    artist: "Bill Evans Trio".into(),
                    disc: Some(1),
                    track: Some(1),
                    format: "FLAC 96 kHz / 24 bit".into(),
                    duration_s: Some(296.0),
                }],
            },
            Album {
                id: "bbb".into(),
                title: "Kind of Blue".into(),
                artist: "Miles Davis".into(),
                source: "usb".into(),
                mount_id: "demo".into(),
                dir_rel: "Miles".into(),
                cover_rel: None,
                format: "DSD64".into(),
                added_at: 1_710_000_000,
                tracks: vec![AlbumTrack {
                    name: "01.dsf".into(),
                    rel_path: "Miles/01.dsf".into(),
                    title: "So What".into(),
                    artist: "Miles Davis".into(),
                    disc: Some(1),
                    track: Some(1),
                    format: "DSD64".into(),
                    duration_s: Some(562.0),
                }],
            },
        ];

        let gz = encode_albums_gz(&albums).unwrap();
        let back = decode_albums_gz(&gz).unwrap();
        assert_eq!(back.len(), 2);

        let lib = Library::default();
        locked(&lib.data).albums = back;
        assert_eq!(lib.list_albums("").len(), 2);
        assert_eq!(lib.list_albums("evans").len(), 1);
        assert_eq!(lib.list_albums("so what").len(), 1);
        assert_eq!(lib.list_albums("so what")[0].id, "bbb");
        assert_eq!(lib.list_albums("nonexistent").len(), 0);
    }
}

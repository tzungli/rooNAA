//! Fast audio metadata probing (Disc / Track / Title / Artist / Album) and track sorting.

use std::cmp::Ordering;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde::{Deserialize, Serialize};
use symphonia::core::common::Limit;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::TrackType;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{MetadataContainer, MetadataOptions, MetadataReader, StandardTag};

use crate::now::clean;

const AUDIO_EXTS: &[&str] = &["flac", "wav", "aiff", "aif", "m4a", "alac", "mp3", "aac", "ogg", "dsf", "dff"];

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct TrackMeta {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub disc: Option<u32>,
    pub track: Option<u32>,
    pub duration_s: Option<f64>,
    pub format: String,
}

pub fn is_audio_file(name: &str) -> bool {
    if name.starts_with('.') {
        return false;
    }
    let Some((_, ext)) = name.rsplit_once('.') else { return false };
    let ext = ext.to_ascii_lowercase();
    AUDIO_EXTS.contains(&ext.as_str())
}

pub fn ext_of(name: &str) -> String {
    name.rsplit_once('.').map_or(String::new(), |(_, e)| e.to_ascii_lowercase())
}

pub fn title_from_filename(name: &str) -> String {
    name.rsplit_once('.').map_or(name, |(stem, _)| stem).to_string()
}

/// Natural case-insensitive comparison: "2.flac" < "10.flac".
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut ia, mut ib) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (ia.peek(), ib.peek()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(&ca), Some(&cb)) if ca.is_ascii_digit() && cb.is_ascii_digit() => {
                let mut sa = String::new();
                while let Some(&c) = ia.peek() {
                    if c.is_ascii_digit() {
                        sa.push(c);
                        ia.next();
                    } else {
                        break;
                    }
                }
                let mut sb = String::new();
                while let Some(&c) = ib.peek() {
                    if c.is_ascii_digit() {
                        sb.push(c);
                        ib.next();
                    } else {
                        break;
                    }
                }
                let ta = sa.trim_start_matches('0');
                let tb = sb.trim_start_matches('0');
                let ord = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb)).then_with(|| sa.len().cmp(&sb.len()));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(&ca), Some(&cb)) => {
                ia.next();
                ib.next();
                let ord = ca.to_ascii_lowercase().cmp(&cb.to_ascii_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

/// Sorts items prioritizing embedded Disc / Track numbers, falling back to natural filename order.
pub fn sort_tracks<T>(items: &mut [T], key: impl Fn(&T) -> (Option<u32>, Option<u32>, &str)) {
    items.sort_by(|a, b| {
        let (da, ta, na) = key(a);
        let (db, tb, nb) = key(b);
        match (ta, tb) {
            (Some(ta), Some(tb)) => da.unwrap_or(1).cmp(&db.unwrap_or(1)).then_with(|| ta.cmp(&tb)).then_with(|| natural_cmp(na, nb)),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => da.unwrap_or(u32::MAX).cmp(&db.unwrap_or(u32::MAX)).then_with(|| natural_cmp(na, nb)),
        }
    });
}

fn collect_meta(from: &MetadataContainer, out: &mut TrackMeta) {
    let mut album_artist = String::new();
    for t in &from.tags {
        match &t.std {
            Some(StandardTag::TrackTitle(v)) if out.title.is_empty() => out.title = clean(v),
            Some(StandardTag::Artist(v)) if out.artist.is_empty() => out.artist = clean(v),
            Some(StandardTag::Album(v)) if out.album.is_empty() => out.album = clean(v),
            Some(StandardTag::AlbumArtist(v)) if album_artist.is_empty() => album_artist = clean(v),
            Some(StandardTag::TrackNumber(n)) if out.track.is_none() && *n > 0 => out.track = u32::try_from(*n).ok(),
            Some(StandardTag::DiscNumber(n)) if out.disc.is_none() && *n > 0 => out.disc = u32::try_from(*n).ok(),
            _ => {}
        }
    }
    if out.artist.is_empty() {
        out.artist = album_artist;
    }
}

fn probe_dsd_id3(file: &mut File, at: u64, out: &mut TrackMeta) {
    let mut pos = at;
    for _ in 0..8 {
        if file.seek(SeekFrom::Start(pos)).is_err() {
            return;
        }
        let mut head = [0u8; 12];
        if file.read_exact(&mut head).is_err() {
            return;
        }
        let size = head[4..].iter().fold(0u64, |v, b| v << 8 | *b as u64);
        if &head[..3] == b"ID3" && head[3] != b' ' {
            if file.seek(SeekFrom::Start(pos)).is_err() {
                return;
            }
            let Ok(cloned) = file.try_clone() else { return };
            let stream = MediaSourceStream::new(Box::new(cloned), Default::default());
            let opts = MetadataOptions::default().limit_visual_bytes(Limit::Maximum(0));
            if let Ok(mut reader) = symphonia::default::meta::Id3v2Reader::try_new(stream, opts) {
                if let Ok(rev) = reader.read_all() {
                    collect_meta(&rev.revision.media, out);
                }
            }
            return;
        }
        let next = if &head[..4] == b"ID3 " {
            Some(pos + 12)
        } else {
            pos.checked_add(12 + size).and_then(|a| a.checked_add(size % 2))
        };
        let Some(n) = next else { return };
        pos = n;
    }
}

fn probe_dsd(mut file: File, head: [u8; 4], out: &mut TrackMeta) {
    if &head == b"DSD " {
        let mut buf = [0u8; 24];
        if file.read_exact(&mut buf).is_ok() {
            let meta_at = u64::from_le_bytes(buf[16..24].try_into().unwrap());
            let mut fmt = [0u8; 52];
            if file.read_exact(&mut fmt).is_ok() && &fmt[..4] == b"fmt " {
                let rate = u32::from_le_bytes(fmt[28..32].try_into().unwrap());
                let samples = u64::from_le_bytes(fmt[36..44].try_into().unwrap());
                if rate > 0 {
                    out.format = crate::now::format_name(true, rate, 1);
                    if samples > 0 {
                        out.duration_s = Some(samples as f64 / rate as f64);
                    }
                }
            }
            if meta_at > 0 {
                probe_dsd_id3(&mut file, meta_at, out);
            }
        }
    } else if &head == b"FRM8" {
        out.format = "DSD".into();
        // DFF: scan top-level chunks for FS / ID3
        let mut h8 = [0u8; 12];
        if file.read_exact(&mut h8).is_ok() && &h8[8..12] == b"DSD " {
            let mut pos = 16u64;
            for _ in 0..16 {
                if file.seek(SeekFrom::Start(pos)).is_err() {
                    break;
                }
                let mut ch = [0u8; 12];
                if file.read_exact(&mut ch).is_err() {
                    break;
                }
                let size = u64::from_be_bytes(ch[4..12].try_into().unwrap());
                if &ch[..4] == b"ID3 " {
                    probe_dsd_id3(&mut file, pos + 12, out);
                    break;
                }
                let Some(next) = pos.checked_add(12 + size).and_then(|a| a.checked_add(size % 2)) else { break };
                pos = next;
            }
        }
    }
}

/// Fast header-only metadata probe for folder listing and sorting.
pub fn probe_meta(path: &Path) -> TrackMeta {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let ext = ext_of(name);
    let mut out = TrackMeta { format: ext.to_ascii_uppercase(), ..Default::default() };
    let Ok(mut file) = File::open(path) else {
        out.title = title_from_filename(name);
        return out;
    };
    let mut head = [0u8; 4];
    if file.read_exact(&mut head).is_ok() {
        if matches!(&head, b"DSD " | b"FRM8") {
            probe_dsd(file, head, &mut out);
        } else if file.seek(SeekFrom::Start(0)).is_ok() {
            let mut hint = Hint::new();
            if !ext.is_empty() {
                hint.with_extension(&ext);
            }
            let opts = MetadataOptions::default().limit_visual_bytes(Limit::Maximum(0));
            let mss = MediaSourceStream::new(Box::new(file), Default::default());
            if let Ok(mut format) = symphonia::default::get_probe().probe(&hint, mss, Default::default(), opts) {
                let mut all = format.metadata();
                loop {
                    if let Some(r) = all.current() {
                        collect_meta(&r.media, &mut out);
                        r.per_track.iter().for_each(|t| collect_meta(&t.metadata, &mut out));
                    }
                    if all.pop().is_none() {
                        break;
                    }
                }
                if let Some(tr) = format.default_track(TrackType::Audio) {
                    if let Some(cp) = tr.codec_params.as_ref().and_then(|c| c.audio()) {
                        let rate = cp.sample_rate.unwrap_or(0);
                        let bits = cp.bits_per_sample.or(cp.bits_per_coded_sample).unwrap_or(16) as u16;
                        if rate > 0 {
                            let label = ext.to_ascii_uppercase();
                            let khz = if rate % 1000 == 0 { format!("{} kHz", rate / 1000) } else { format!("{} kHz", rate as f64 / 1000.0) };
                            out.format = format!("{label} {khz} / {bits} bit");
                            if let Some(n) = tr.num_frames {
                                out.duration_s = Some(n as f64 / rate as f64);
                            }
                        }
                    }
                }
            }
        }
    }
    if out.title.is_empty() {
        out.title = title_from_filename(name);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_order_puts_2_before_10() {
        let mut names = vec!["10.flac", "2.flac", "1.flac", "02 - b.flac", "02 - a.flac"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(names, vec!["1.flac", "2.flac", "02 - a.flac", "02 - b.flac", "10.flac"]);
    }

    #[test]
    fn disc_and_track_tags_take_priority_over_filenames() {
        let mut items = vec![
            (Some(2), Some(1), "a_first_name.flac"),
            (Some(1), Some(10), "b_track10.flac"),
            (Some(1), Some(2), "z_track2.flac"),
            (None, None, "10_untagged.flac"),
            (None, None, "2_untagged.flac"),
        ];
        sort_tracks(&mut items, |x| (x.0, x.1, x.2));
        let names: Vec<_> = items.into_iter().map(|x| x.2).collect();
        assert_eq!(names, vec!["z_track2.flac", "b_track10.flac", "a_first_name.flac", "2_untagged.flac", "10_untagged.flac"]);
    }
}

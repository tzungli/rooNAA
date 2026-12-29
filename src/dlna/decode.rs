//! From a file to the frames that a stream takes: 32-bit PCM or DSD, two channels.

use std::io::{Cursor, Read, Seek, SeekFrom};
use std::sync::Arc;

use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::codecs::CodecParameters;
use symphonia::core::common::Limit;
use symphonia::core::errors::Error;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::{MetadataContainer, MetadataOptions, MetadataReader, StandardTag, StandardVisualKey};
use symphonia::core::units::Time;

use super::dsd::{DsdFile, FromDop};
use super::http::HttpFile;
use crate::now::{clean, Tags};

const MAX_PICTURE: usize = 16 << 20;

#[derive(Debug, Clone, PartialEq)]
pub struct Info {
    pub dsd: bool,
    /// Samples per second, for DSD the bit rate.
    pub rate: u32,
    pub bits: u16,
    pub codec: &'static str,
    /// In seconds.
    pub duration: Option<f64>,
    /// Texts and picture, where they were read on the way to the audio.
    pub tags: Option<Arc<Tags>>,
    /// Where to look for them otherwise.
    pub tags_at: Option<u64>,
}

#[derive(Debug)]
pub enum Failure {
    Io(std::io::Error),
    /// Nothing here can read it.
    Format(String),
    Channels(usize),
    /// The DAC does not take this rate.
    Rate(u32),
    /// The DAC cannot be used now.
    Device(&'static str),
}

impl From<std::io::Error> for Failure {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<Error> for Failure {
    fn from(e: Error) -> Self {
        match e {
            Error::IoError(e) => Self::Io(e),
            e => Self::Format(e.to_string()),
        }
    }
}

impl Failure {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Io(_) => "source",
            Self::Format(_) => "format",
            Self::Channels(_) => "channels",
            Self::Rate(_) => "rate",
            Self::Device(code) => code,
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "{e}"),
            Self::Format(t) => write!(f, "cannot play this format ({t})"),
            Self::Channels(n) => write!(f, "{n} channels, only 1 or 2 can be played"),
            Self::Rate(r) => write!(f, "the DAC does not take {r} Hz"),
            Self::Device(code) => write!(f, "the DAC cannot be used: {code}"),
        }
    }
}

pub trait Source: Send {
    fn info(&self) -> &Info;
    /// Whole frames of 8 bytes. `false` at the end.
    fn next(&mut self, out: &mut Vec<u8>) -> Result<bool, Failure>;
    /// Returns the position that was reached.
    fn seek(&mut self, seconds: f64) -> Result<f64, Failure>;
}

/// The beginning that was already read, and the rest.
struct Rewound<S> {
    head: Cursor<Vec<u8>>,
    rest: S,
}

impl<S: Read> Read for Rewound<S> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self.head.read(buf)? {
            0 => self.rest.read(buf),
            n => Ok(n),
        }
    }
}

impl<S: Seek> Seek for Rewound<S> {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let left = self.head.get_ref().len() as u64 - self.head.position();
        let to = match to {
            SeekFrom::Current(d) => SeekFrom::Current(d - left as i64),
            to => to,
        };
        if to == SeekFrom::Current(-(left as i64)) {
            return Ok(self.head.position());
        }
        self.head.set_position(self.head.get_ref().len() as u64);
        self.rest.seek(to)
    }
}

impl<S: MediaSource> MediaSource for Rewound<S> {
    fn is_seekable(&self) -> bool {
        self.rest.is_seekable()
    }

    fn byte_len(&self) -> Option<u64> {
        self.rest.byte_len()
    }
}

pub fn open(file: HttpFile, name: &str) -> Result<Box<dyn Source>, Failure> {
    let mime = file.mime.clone();
    if mime.starts_with("text/html") {
        return Err(Failure::Format("HTML".into()));
    }
    open_from(file, &mime, name)
}

pub(crate) fn open_from<S: MediaSource + 'static>(mut file: S, mime: &str, name: &str) -> Result<Box<dyn Source>, Failure> {
    let kind = mime.split(';').next().unwrap_or("").trim();
    if let Some(bytes) = [("audio/l16", 2), ("audio/l24", 3)].iter().find(|k| k.0 == kind).map(|k| k.1) {
        let number = |key: &str, other| mime.split(';').find_map(|p| p.trim().strip_prefix(key)?.trim().parse().ok()).unwrap_or(other);
        let (rate, channels) = (number("rate=", 44_100u32).clamp(8000, 768_000), number("channels=", 2) as usize);
        if !(1..=2).contains(&channels) {
            return Err(Failure::Channels(channels));
        }
        let duration = file.byte_len().map(|l| l as f64 / (bytes * channels) as f64 / rate as f64);
        let info = Info { dsd: false, rate, bits: bytes as u16 * 8, codec: "LPCM", duration, tags: None, tags_at: None };
        return Ok(Box::new(Plain { file, info, bytes, channels }));
    }
    let mut head = [0u8; 4];
    file.read_exact(&mut head)?;
    if matches!(&head, b"DSD " | b"FRM8") {
        return Ok(Box::new(DsdFile::open(file, head)?));
    }
    let file = Rewound { head: Cursor::new(head.to_vec()), rest: file };
    let ending = match kind.rsplit('/').next().unwrap_or("").trim_start_matches("x-") {
        "flac" => "flac",
        "wav" | "wave" => "wav",
        "aiff" | "aif" => "aiff",
        "mpeg" | "mp3" | "mpeg3" => "mp3",
        "mp4" | "m4a" | "m4b" | "alac" => "m4a",
        "aac" | "aacp" | "vnd.dlna.adts" => "aac",
        "ogg" | "vorbis" => "ogg",
        _ => name.split('?').next().and_then(|n| n.rsplit_once('.')).map_or("", |x| x.1),
    };
    let mut hint = Hint::new();
    if !ending.is_empty() {
        hint.with_extension(ending);
    }
    let format = symphonia::default::get_probe().probe(&hint, MediaSourceStream::new(Box::new(file), Default::default()), Default::default(), metadata_options())?;
    let packed = Packed::open(format)?;
    if FromDop::is_dop(packed.info.rate, &packed.ready) {
        return Ok(Box::new(FromDop::new(Box::new(packed))));
    }
    Ok(Box::new(packed))
}

fn metadata_options() -> MetadataOptions {
    MetadataOptions::default().limit_visual_bytes(Limit::Maximum(MAX_PICTURE))
}

/// Adds what is missing so far.
fn collect(from: &MetadataContainer, tags: &mut Tags, front: &mut bool) {
    let mut album_artist = String::new();
    for t in &from.tags {
        let (to, text) = match &t.std {
            Some(StandardTag::TrackTitle(v)) => (&mut tags.title, v),
            Some(StandardTag::Artist(v)) => (&mut tags.artist, v),
            Some(StandardTag::Album(v)) => (&mut tags.album, v),
            Some(StandardTag::AlbumArtist(v)) => (&mut album_artist, v),
            _ => continue,
        };
        if to.is_empty() {
            *to = clean(text);
        }
    }
    if tags.artist.is_empty() {
        tags.artist = album_artist;
    }
    for v in &from.visuals {
        let is_front = v.usage == Some(StandardVisualKey::FrontCover);
        if (tags.picture.is_none() || is_front && !*front) && crate::now::picture_type(&v.data).is_some() {
            *front = is_front;
            tags.picture = Some(Arc::from(&v.data[..]));
        }
    }
}

fn tags_of(format: &mut Box<dyn FormatReader>) -> Option<Arc<Tags>> {
    let (mut tags, mut front) = (Tags::default(), false);
    let mut all = format.metadata();
    loop {
        if let Some(r) = all.current() {
            collect(&r.media, &mut tags, &mut front);
            r.per_track.iter().for_each(|t| collect(&t.metadata, &mut tags, &mut front));
        }
        if all.pop().is_none() {
            break;
        }
    }
    (tags != Tags::default()).then(|| Arc::new(tags))
}

/// Reads ID3 tags that begin at this position, or in one of the chunks from there on, as in DFF files.
pub fn read_id3<S: MediaSource + 'static>(mut file: S, mut at: u64) -> Result<Tags, Failure> {
    let nothing = || Failure::Format("no tags".into());
    for _ in 0..8 {
        file.seek(SeekFrom::Start(at))?;
        let mut head = [0u8; 12];
        file.read_exact(&mut head)?;
        let size = head[4..].iter().fold(0u64, |v, b| v << 8 | *b as u64);
        if &head[..3] == b"ID3" && head[3] != b' ' {
            let file = Rewound { head: Cursor::new(head.to_vec()), rest: file };
            let stream = MediaSourceStream::new(Box::new(file), Default::default());
            let read = symphonia::default::meta::Id3v2Reader::try_new(stream, metadata_options())?.read_all()?;
            let mut tags = Tags::default();
            collect(&read.revision.media, &mut tags, &mut false);
            return Ok(tags);
        }
        at = if &head[..4] == b"ID3 " { at + 12 } else { at.checked_add(12 + size).and_then(|a| a.checked_add(size % 2)).ok_or_else(nothing)? };
    }
    Err(nothing())
}

/// Samples without a file around them, highest byte first.
struct Plain<S> {
    file: S,
    info: Info,
    bytes: usize,
    channels: usize,
}

impl<S: MediaSource> Source for Plain<S> {
    fn info(&self) -> &Info {
        &self.info
    }

    fn next(&mut self, out: &mut Vec<u8>) -> Result<bool, Failure> {
        out.clear();
        let frame = self.bytes * self.channels;
        let mut buf = [0u8; 12 * 1024];
        let mut n = 0;
        loop {
            let k = self.file.read(&mut buf[n..])?;
            n += k;
            if k == 0 || n % frame == 0 {
                break;
            }
        }
        for f in buf[..n / frame * frame].chunks_exact(frame) {
            for c in 0..2 {
                let mut v = [0u8; 4];
                let s = &f[c.min(self.channels - 1) * self.bytes..][..self.bytes];
                v[..self.bytes].copy_from_slice(s);
                v.reverse();
                out.extend_from_slice(&v);
            }
        }
        Ok(!out.is_empty())
    }

    fn seek(&mut self, seconds: f64) -> Result<f64, Failure> {
        let frame = (seconds * self.info.rate as f64) as u64;
        self.file.seek(SeekFrom::Start(frame * (self.bytes * self.channels) as u64))?;
        Ok(frame as f64 / self.info.rate as f64)
    }
}

/// Everything that has to be decoded.
struct Packed {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track: u32,
    info: Info,
    channels: usize,
    /// Frames that wait to be handed over.
    ready: Vec<u8>,
    /// Frames to leave out after a jump.
    skip: u64,
    samples: Vec<i32>,
}

impl Packed {
    fn open(mut format: Box<dyn FormatReader>) -> Result<Self, Failure> {
        let tags = tags_of(&mut format);
        let nothing = || Failure::Format("no audio".into());
        let track = format.first_track_known_codec(TrackType::Audio).ok_or_else(nothing)?;
        let Some(CodecParameters::Audio(params)) = &track.codec_params else { return Err(nothing()) };
        let decoder = symphonia::default::get_codecs().make_audio_decoder(params, &AudioDecoderOptions::default())?;
        let codec = decoder.codec_info().short_name;
        let lossy = !(codec.starts_with("pcm") || matches!(codec, "flac" | "alac"));
        // ALAC keeps the number in its own header
        let alac = params.extra_data.as_ref().filter(|_| codec == "alac").and_then(|d| d.get(5)).map(|b| *b as u32);
        let bits = if lossy { 24 } else { params.bits_per_sample.or(alac).unwrap_or(24).min(32) as u16 };
        let duration = track.duration.zip(track.time_base).and_then(|(d, b)| b.calc_duration(d)).map(|t| t.as_secs_f64());
        let frames = track.num_frames;
        let codec = if codec.starts_with("pcm") { "PCM" } else { codec };
        let mut s = Self {
            track: track.id,
            info: Info { dsd: false, rate: 0, bits, codec, duration, tags, tags_at: None },
            channels: 0,
            format,
            decoder,
            ready: Vec::new(),
            skip: 0,
            samples: Vec::new(),
        };
        // Only the first samples tell the rate and channels for certain
        if !s.fill()? {
            return Err(nothing());
        }
        if s.info.duration.is_none() {
            s.info.duration = frames.map(|n| n as f64 / s.info.rate as f64);
        }
        s.info.duration = s.info.duration.filter(|d| *d > 0.0 && *d < 1e6);
        Ok(s)
    }

    /// Decodes until there is something in `ready`.
    fn fill(&mut self) -> Result<bool, Failure> {
        let mut damaged = 0;
        while self.ready.is_empty() {
            let packet = match self.format.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) => return Ok(false),
                Err(Error::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(false),
                // Another file follows directly, as in some radio streams
                Err(Error::ResetRequired) => {
                    let track = self.format.first_track_known_codec(TrackType::Audio);
                    let Some((id, Some(CodecParameters::Audio(p)))) = track.map(|t| (t.id, &t.codec_params)) else { return Ok(false) };
                    self.decoder = symphonia::default::get_codecs().make_audio_decoder(p, &AudioDecoderOptions::default())?;
                    self.track = id;
                    continue;
                }
                Err(Error::DecodeError(_)) if damaged < 100 => {
                    damaged += 1;
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            if packet.track_id != self.track {
                continue;
            }
            let audio = match self.decoder.decode(&packet) {
                Ok(a) => a,
                Err(Error::DecodeError(_)) if damaged < 100 => {
                    damaged += 1;
                    continue;
                }
                Err(Error::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => continue,
                Err(e) => return Err(e.into()),
            };
            let frames = audio.frames();
            if frames == 0 {
                continue;
            }
            let (rate, channels) = (audio.spec().rate(), audio.spec().channels().count());
            if self.channels == 0 {
                if !(1..=2).contains(&channels) {
                    return Err(Failure::Channels(channels));
                }
                (self.info.rate, self.channels) = (rate, channels);
            } else if (rate, channels) != (self.info.rate, self.channels) {
                return Err(Failure::Format("the format changes in the middle".into()));
            }
            audio.copy_to_vec_interleaved(&mut self.samples);
            let skip = self.skip.min(frames as u64) as usize;
            self.skip -= skip as u64;
            self.ready.reserve((frames - skip) * 8);
            for f in self.samples.chunks_exact(channels).skip(skip) {
                self.ready.extend_from_slice(&f[0].to_le_bytes());
                self.ready.extend_from_slice(&f[channels - 1].to_le_bytes());
            }
        }
        Ok(true)
    }
}

impl Source for Packed {
    fn info(&self) -> &Info {
        &self.info
    }

    fn next(&mut self, out: &mut Vec<u8>) -> Result<bool, Failure> {
        out.clear();
        if !self.fill()? {
            return Ok(false);
        }
        std::mem::swap(out, &mut self.ready);
        Ok(true)
    }

    fn seek(&mut self, seconds: f64) -> Result<f64, Failure> {
        let time = Time::try_from_secs_f64(seconds.max(0.0)).ok_or_else(|| Failure::Format("position".into()))?;
        self.ready.clear();
        self.skip = 0;
        let to = self.format.seek(SeekMode::Accurate, SeekTo::Time { time, track_id: Some(self.track) })?;
        self.decoder.reset();
        let early = to.required_ts.get().saturating_sub(to.actual_ts.get()).max(0) as f64;
        let base = self.format.tracks().iter().find(|t| t.id == self.track).and_then(|t| t.time_base);
        let tick = base.map_or(1.0 / self.info.rate as f64, |b| b.numer.get() as f64 / b.denom.get() as f64);
        self.skip = (early * tick * self.info.rate as f64).round() as u64;
        Ok(seconds)
    }
}

/// Opens a file from memory, for tests.
#[cfg(test)]
pub fn open_bytes(data: Vec<u8>, mime: &str, name: &str) -> Result<Box<dyn Source>, Failure> {
    open_from(Cursor::new(data), mime, name)
}

#[cfg(test)]
mod tests {
    use super::super::dsd::tests::all;
    use super::*;

    fn wav(rate: u32, bits: u16, channels: u16, data: &[u8]) -> Vec<u8> {
        let block = channels * bits / 8;
        let mut f = b"RIFF".to_vec();
        f.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
        f.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0");
        f.extend_from_slice(&channels.to_le_bytes());
        f.extend_from_slice(&rate.to_le_bytes());
        f.extend_from_slice(&(rate * block as u32).to_le_bytes());
        f.extend_from_slice(&block.to_le_bytes());
        f.extend_from_slice(&bits.to_le_bytes());
        f.extend_from_slice(b"data");
        f.extend_from_slice(&(data.len() as u32).to_le_bytes());
        f.extend_from_slice(data);
        f
    }

    fn noise(n: u32) -> Vec<u8> {
        (0..n).map(|i| (i.wrapping_mul(2_654_435_761) >> 21) as u8).collect()
    }

    #[test]
    fn wav_samples_stay_exact_and_jumps_land_on_the_frame() {
        let data = noise(6 * 50_000);
        let want: Vec<u8> = data.chunks(3).flat_map(|s| [0, s[0], s[1], s[2]]).collect();
        let mut s = open_bytes(wav(96_000, 24, 2, &data), "", "a.wav").unwrap();
        assert_eq!((s.info().rate, s.info().bits, s.info().dsd), (96_000, 24, false));
        assert!((s.info().duration.unwrap() - 50_000.0 / 96_000.0).abs() < 1e-6);
        assert!(all(s.as_mut()) == want);
        s.seek(0.25).unwrap();
        assert!(all(s.as_mut()) == want[24_000 * 8..]);
        // One channel goes to both sides
        let mut s = open_bytes(wav(44_100, 16, 1, &noise(4000)), "audio/wav", "").unwrap();
        let got = all(s.as_mut());
        assert!(got.len() == 2000 * 8 && got.chunks(8).all(|f| f[..4] == f[4..]));
        assert!(matches!(open_bytes(wav(44_100, 16, 6, &noise(12_000)), "", "a.wav"), Err(Failure::Channels(6))));
        assert!(open_bytes(noise(5000), "audio/flac", "a.flac").is_err());
    }

    #[test]
    fn plain_samples_are_put_in_order() {
        let mut s = open_bytes(vec![0x12, 0x34, 0x56, 0x78, 1, 2, 3, 4, 9], "audio/l16;rate=48000;channels=2", "").unwrap();
        assert_eq!(s.info().rate, 48_000);
        assert_eq!(all(s.as_mut()), [0, 0, 0x34, 0x12, 0, 0, 0x78, 0x56, 0, 0, 2, 1, 0, 0, 4, 3]);
    }
}

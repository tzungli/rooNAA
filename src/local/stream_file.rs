//! Progressive streaming file reader (for browser uploads) and read-ahead buffered file (for USB / SMB).

use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use symphonia::core::io::MediaSource;

/// Shared progress state between the HTTP upload writer and the audio decoder reader.
pub struct StreamingTrack {
    pub path: PathBuf,
    pub total: u64,
    state: Mutex<Progress>,
    wake: Condvar,
}

#[derive(Default)]
struct Progress {
    written: u64,
    done: bool,
    failed: bool,
}

impl StreamingTrack {
    pub fn new(path: PathBuf, total: u64) -> Arc<Self> {
        Arc::new(Self {
            path,
            total,
            state: Mutex::new(Progress::default()),
            wake: Condvar::new(),
        })
    }

    pub fn advance(&self, written: u64) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.written = written;
        self.wake.notify_all();
    }

    pub fn finish(&self, written: u64) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.written = written;
        s.done = true;
        self.wake.notify_all();
    }

    pub fn fail(&self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.failed = true;
        self.wake.notify_all();
    }

    pub fn is_done(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).done
    }

    pub fn is_ready_to_play(&self, min_bytes: u64) -> bool {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        !s.failed && (s.done || s.written >= min_bytes.min(self.total))
    }

    pub fn is_failed(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).failed
    }

    /// Blocks until at least `need` bytes are written, or transfer finishes/fails/stops.
    fn wait_for(&self, need: u64, stop: &AtomicBool) -> io::Result<(u64, bool)> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if stop.load(Ordering::SeqCst) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "stopped"));
            }
            if s.failed {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "upload failed"));
            }
            if s.written >= need || s.done {
                return Ok((s.written, s.done));
            }
            let (guard, _) = self.wake.wait_timeout(s, Duration::from_millis(50)).unwrap_or_else(|e| e.into_inner());
            s = guard;
        }
    }
}

/// Progressive `Read + Seek + MediaSource` over a file that is still being streamed from the browser.
pub struct StreamingFile {
    track: Arc<StreamingTrack>,
    file: File,
    pos: u64,
    stop: Arc<AtomicBool>,
}

impl StreamingFile {
    pub fn open(track: Arc<StreamingTrack>, stop: Arc<AtomicBool>) -> io::Result<Self> {
        let file = File::open(&track.path)?;
        Ok(Self { track, file, pos: 0, stop })
    }
}

impl Read for StreamingFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.pos >= self.track.total {
            return Ok(0);
        }
        let (written, done) = self.track.wait_for(self.pos + 1, &self.stop)?;
        if self.pos >= written {
            if done {
                return Ok(0);
            }
            return Ok(0);
        }
        let avail = (written - self.pos).min(buf.len() as u64) as usize;
        self.file.seek(SeekFrom::Start(self.pos))?;
        let n = self.file.read(&mut buf[..avail])?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for StreamingFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let next = match pos {
            SeekFrom::Start(p) => p as i128,
            SeekFrom::End(d) => self.track.total as i128 + d as i128,
            SeekFrom::Current(d) => self.pos as i128 + d as i128,
        };
        if next < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "seek before start"));
        }
        self.pos = (next as u64).min(self.track.total);
        Ok(self.pos)
    }
}

impl MediaSource for StreamingFile {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.track.total)
    }
}

/// 256 KiB read-ahead buffered file for smooth USB & NAS/SMB streaming without tiny read syscalls.
pub struct BufferedFile {
    reader: BufReader<File>,
    len: Option<u64>,
}

impl BufferedFile {
    pub fn open(path: &std::path::Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata().ok().map(|m| m.len());
        Ok(Self {
            reader: BufReader::with_capacity(256 << 10, file),
            len,
        })
    }
}

impl Read for BufferedFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reader.read(buf)
    }
}

impl Seek for BufferedFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.reader.seek(pos)
    }
}

impl MediaSource for BufferedFile {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        self.len
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn progressive_stream_reads_and_seeks_while_writing() {
        let path = std::env::temp_dir().join(format!("roona-stream-test-{}.bin", crate::now_us()));
        let total = 128 * 1024u64;
        let mut writer = File::create(&path).unwrap();
        let track = StreamingTrack::new(path.clone(), total);
        let stop = Arc::new(AtomicBool::new(false));

        let t_writer = track.clone();
        let handle = std::thread::spawn(move || {
            let chunk = vec![0x5Au8; 16 * 1024];
            let mut written = 0u64;
            for i in 0..8u8 {
                let mut c = chunk.clone();
                c[0] = i;
                writer.write_all(&c).unwrap();
                writer.flush().unwrap();
                written += c.len() as u64;
                t_writer.advance(written);
                std::thread::sleep(Duration::from_millis(5));
            }
            t_writer.finish(written);
        });

        let mut reader = StreamingFile::open(track.clone(), stop).unwrap();
        // Read from start while writer is still streaming
        let mut b = [0u8; 4];
        reader.read_exact(&mut b).unwrap();
        assert_eq!(b[0], 0);
        // Seek ahead to chunk 6 (96 KiB) — waits smoothly for writer, then reads exact byte
        reader.seek(SeekFrom::Start(6 * 16 * 1024)).unwrap();
        reader.read_exact(&mut b).unwrap();
        assert_eq!(b[0], 6);
        // Seek back to chunk 2 — instant
        reader.seek(SeekFrom::Start(2 * 16 * 1024)).unwrap();
        reader.read_exact(&mut b).unwrap();
        assert_eq!(b[0], 2);

        handle.join().unwrap();
        let _ = std::fs::remove_file(&path);
    }
}

//! Where the picture goes: the screen at the HDMI socket, or a file for tests.

use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::PathBuf;

use super::canvas::{Area, Canvas};
use crate::system;

/// Larger pictures cost memory traffic and nobody sees the difference from a chair. The firmware
/// enlarges what is smaller than the screen.
const WIDEST: u32 = 2560;

pub enum Output {
    Screen { file: File, w: usize, h: usize, line: usize, bytes: usize, order: [u32; 3] },
    Picture { path: PathBuf, w: usize, h: usize },
}

impl Output {
    /// `None` if there is no screen. It has to be connected when the device starts.
    pub fn open() -> Option<Self> {
        if let Ok(test) = std::env::var("ROONA_SCREEN") {
            let (path, size) = test.rsplit_once(':')?;
            let (w, h) = size.split_once('x')?;
            return Some(Self::Picture { path: path.into(), w: w.parse().ok()?, h: h.parse().ok()? });
        }
        if !system::on_device() {
            return None;
        }
        let file = OpenOptions::new().read(true).write(true).open("/dev/fb0").ok()?;
        let mut v = variable(&file)?;
        // Without a screen, the firmware still offers a small picture
        if v[0] <= 720 && !system::screen_answers() {
            return None;
        }
        take_console();
        let mut wanted = v;
        let part = v[0].max(v[1]).div_ceil(WIDEST).max(1);
        (wanted[0], wanted[1]) = (v[0] / part, v[1] / part);
        (wanted[2], wanted[3], wanted[4], wanted[5], wanted[6]) = (wanted[0], wanted[1], 0, 0, 32);
        if wanted != v {
            unsafe { libc::ioctl(file.as_raw_fd(), 0x4601 as _, wanted.as_mut_ptr()) };
            v = variable(&file)?;
        }
        let bytes = v[6] as usize / 8;
        if !matches!(bytes, 2 | 4) {
            return None;
        }
        let mut fixed = [0u8; 256];
        if unsafe { libc::ioctl(file.as_raw_fd(), 0x4602 as _, fixed.as_mut_ptr()) } < 0 {
            return None;
        }
        let line = u32::from_ne_bytes(fixed[48..52].try_into().expect("four bytes")) as usize;
        let (w, h) = (v[0] as usize, v[1] as usize);
        (w >= 160 && h >= 120 && line >= w * bytes).then_some(Self::Screen { file, w, h, line, bytes, order: [v[8], v[11], v[14]] })
    }

    pub fn size(&self) -> (usize, usize) {
        match self {
            Self::Screen { w, h, .. } | Self::Picture { w, h, .. } => (*w, *h),
        }
    }

    pub fn show(&self, c: &Canvas, a: Area) -> std::io::Result<()> {
        match self {
            Self::Screen { file, line, bytes, order, .. } => {
                let mut out = Vec::with_capacity(a.w * bytes);
                for y in a.y..(a.y + a.h).min(c.h) {
                    out.clear();
                    let row = &c.data[(y * c.w + a.x) * 3..][..a.w.min(c.w - a.x) * 3];
                    for p in row.chunks_exact(3) {
                        if *bytes == 4 {
                            let v = p.iter().zip(order).fold(0xffu32 << 24, |v, (c, at)| v | (*c as u32) << (at & 31));
                            out.extend_from_slice(&v.to_ne_bytes());
                        } else {
                            out.extend_from_slice(&((p[0] as u16 >> 3) << 11 | (p[1] as u16 >> 2) << 5 | p[2] as u16 >> 3).to_ne_bytes());
                        }
                    }
                    file.write_all_at(&out, (y * line + a.x * bytes) as u64)?;
                }
                Ok(())
            }
            Self::Picture { path, .. } => {
                let part = path.with_extension("part");
                image::save_buffer_with_format(&part, &c.data, c.w as u32, c.h as u32, image::ColorType::Rgb8, image::ImageFormat::Png).map_err(std::io::Error::other)?;
                std::fs::rename(part, path)
            }
        }
    }

    pub fn power(&self, on: bool) {
        if let Self::Screen { file, .. } = self {
            // FBIOBLANK
            unsafe { libc::ioctl(file.as_raw_fd(), 0x4611 as _, if on { 0 } else { 4 }) };
        }
    }
}

/// Width, height, both again for the virtual size, two offsets, bits per pixel, grey, then where red,
/// green and blue are in a pixel.
fn variable(file: &File) -> Option<[u32; 40]> {
    let mut v = [0u32; 40];
    (unsafe { libc::ioctl(file.as_raw_fd(), 0x4600 as _, v.as_mut_ptr()) } >= 0).then_some(v)
}

/// The console no longer writes on the screen.
fn take_console() {
    let tty = OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOCTTY).open("/dev/tty1");
    if let Ok(t) = tty {
        // KDSETMODE, KD_GRAPHICS
        unsafe { libc::ioctl(t.as_raw_fd(), 0x4B3A as _, 1) };
    }
}

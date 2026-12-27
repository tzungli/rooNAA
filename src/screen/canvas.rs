//! A picture in memory, and what the screen needs to draw on it.

use image::{imageops, DynamicImage, RgbImage};

pub type Color = [u8; 3];

#[derive(Clone)]
pub struct Canvas {
    pub w: usize,
    pub h: usize,
    pub data: Vec<u8>,
}

/// A part of a canvas.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Area {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

pub fn blend(a: Color, b: Color, part: f32) -> Color {
    std::array::from_fn(|i| (a[i] as f32 + (b[i] as f32 - a[i] as f32) * part).round() as u8)
}

pub fn light(c: Color) -> f32 {
    (0.2126 * c[0] as f32 + 0.7152 * c[1] as f32 + 0.0722 * c[2] as f32) / 255.0
}

impl Canvas {
    pub fn new(w: usize, h: usize, color: Color) -> Self {
        Self { w, h, data: color.repeat(w * h) }
    }

    pub fn mix(&mut self, x: i32, y: i32, color: Color, part: f32) {
        if part <= 0.0 || x < 0 || y < 0 || x as usize >= self.w || y as usize >= self.h {
            return;
        }
        let i = (y as usize * self.w + x as usize) * 3;
        let p = &mut self.data[i..i + 3];
        p.copy_from_slice(&blend([p[0], p[1], p[2]], color, part));
    }

    pub fn fill(&mut self, x: f32, y: f32, w: f32, h: f32, color: Color, part: f32) {
        for py in y.round() as i32..(y + h).round() as i32 {
            for px in x.round() as i32..(x + w).round() as i32 {
                self.mix(px, py, color, part);
            }
        }
    }

    /// A disc with soft edges, or a ring if `inner` is not 0.
    pub fn ring(&mut self, cx: f32, cy: f32, outer: f32, inner: f32, color: Color, part: f32) {
        for y in (cy - outer) as i32 - 1..=(cy + outer) as i32 + 1 {
            for x in (cx - outer) as i32 - 1..=(cx + outer) as i32 + 1 {
                let d = (x as f32 + 0.5 - cx).hypot(y as f32 + 0.5 - cy);
                let mut a = (outer - d + 0.5).clamp(0.0, 1.0);
                if inner > 0.0 {
                    a *= (d - inner + 0.5).clamp(0.0, 1.0);
                }
                self.mix(x, y, color, a * part);
            }
        }
    }

    pub fn picture(&mut self, p: &RgbImage, x: usize, y: usize) {
        let w = (p.width() as usize).min(self.w.saturating_sub(x));
        for (row, from) in p.as_raw().chunks_exact(p.width() as usize * 3).enumerate().take(self.h.saturating_sub(y)) {
            let i = ((y + row) * self.w + x) * 3;
            self.data[i..i + w * 3].copy_from_slice(&from[..w * 3]);
        }
    }
}

/// Reads a cover. Transparent parts show the colour behind it, and photos are turned as the camera was held.
pub fn decode(data: &[u8], behind: Color) -> image::ImageResult<RgbImage> {
    use image::{ImageDecoder, ImageReader, Limits};
    let mut reader = ImageReader::new(std::io::Cursor::new(data)).with_guessed_format()?;
    let mut limits = Limits::default();
    (limits.max_image_width, limits.max_image_height, limits.max_alloc) = (Some(8000), Some(8000), Some(200 << 20));
    reader.limits(limits);
    let mut decoder = reader.into_decoder()?;
    let turned = decoder.orientation()?;
    let mut picture = DynamicImage::from_decoder(decoder)?;
    picture.apply_orientation(turned);
    if picture.width() == 0 || picture.height() == 0 {
        return Err(image::ImageError::IoError(std::io::ErrorKind::InvalidData.into()));
    }
    if !picture.color().has_alpha() {
        return Ok(picture.into_rgb8());
    }
    let p = picture.into_rgba8();
    Ok(RgbImage::from_fn(p.width(), p.height(), |x, y| {
        let [r, g, b, a] = p.get_pixel(x, y).0;
        image::Rgb(blend(behind, [r, g, b], a as f32 / 255.0))
    }))
}

/// The size with the same proportions that fits into a square.
pub fn fit(w: u32, h: u32, side: u32) -> (u32, u32) {
    let k = side as f64 / w.max(h) as f64;
    (((w as f64 * k).round() as u32).max(1), ((h as f64 * k).round() as u32).max(1))
}

pub fn scaled(p: &RgbImage, side: u32) -> RgbImage {
    let (w, h) = fit(p.width(), p.height(), side);
    imageops::resize(p, w, h, if w < p.width() { imageops::Lanczos3 } else { imageops::CatmullRom })
}

/// A colour of the cover that stands out, for the progress bar.
pub fn accent(p: &RgbImage) -> Color {
    let small = imageops::thumbnail(p, 24, 24);
    // Colours of the same twelfth of the circle count together
    let mut sums = [[0f32; 4]; 12];
    for c in small.pixels() {
        let [r, g, b] = c.0.map(|v| v as f32 / 255.0);
        let (max, min) = (r.max(g).max(b), r.min(g).min(b));
        let d = max - min;
        if d < 0.12 {
            continue;
        }
        let hue = if max == r { (g - b) / d } else if max == g { (b - r) / d + 2.0 } else { (r - g) / d + 4.0 };
        let s = &mut sums[((hue + 6.0) * 2.0) as usize % 12];
        let weight = d * max;
        for (s, v) in s.iter_mut().zip([r, g, b, 1.0]) {
            *s += v * weight;
        }
    }
    let best = sums.iter().max_by(|a, b| a[3].total_cmp(&b[3])).unwrap_or(&sums[0]);
    if best[3] < 4.0 {
        return [214, 210, 224];
    }
    let mut c: Color = std::array::from_fn(|i| (best[i] / best[3] * 255.0) as u8);
    // It has to be seen on a dark ground
    while light(c) < 0.45 {
        c = blend(c, [255; 3], 0.12);
    }
    c
}

/// The cover as a dark, soft ground of any shape. It is cut, never stretched.
pub fn ground(p: &RgbImage, w: usize, h: usize) -> Canvas {
    let (gw, gh) = if w >= h { (32, (32 * h / w).max(2)) } else { ((32 * w / h).max(2), 32) };
    let (pw, ph) = (p.width() as f64, p.height() as f64);
    let k = (pw / gw as f64).min(ph / gh as f64);
    let (cw, ch) = (((gw as f64 * k) as u32).max(1), ((gh as f64 * k) as u32).max(1));
    let cut = imageops::crop_imm(p, (p.width() - cw) / 2, (p.height() - ch) / 2, cw, ch).to_image();
    let mut small = imageops::blur(&imageops::thumbnail(&cut, gw as u32, gh as u32), 3.5);
    for c in small.pixels_mut() {
        let l = light(c.0);
        // Bright covers are darkened more, so that the texts can always be read
        let k = 0.34 / (1.0 + 1.6 * l);
        c.0 = c.0.map(|v| (v as f32 * k + 8.0) as u8);
    }
    let mut out = Canvas::new(w, h, [0; 3]);
    let columns: Vec<(usize, usize, f32)> = (0..w).map(|x| between(x, w, gw)).collect();
    let raw = small.as_raw();
    let mut noise = 0x2545_F491u32;
    for y in 0..h {
        let (y0, y1, fy) = between(y, h, gh);
        let row: Vec<f32> = (0..gw * 3).map(|i| raw[y0 * gw * 3 + i] as f32 * (1.0 - fy) + raw[y1 * gw * 3 + i] as f32 * fy).collect();
        for (px, (x0, x1, fx)) in out.data[y * w * 3..][..w * 3].chunks_exact_mut(3).zip(&columns) {
            // Without noise, such soft gradients show steps
            noise ^= noise << 13;
            noise ^= noise >> 17;
            noise ^= noise << 5;
            let n = (noise >> 24) as f32 / 256.0;
            for c in 0..3 {
                px[c] = (row[x0 * 3 + c] * (1.0 - fx) + row[x1 * 3 + c] * fx + n) as u8;
            }
        }
    }
    out
}

/// The two neighbours of a point in the small picture, and how far it is from the first one.
fn between(at: usize, of: usize, small: usize) -> (usize, usize, f32) {
    let p = ((at as f32 + 0.5) / of as f32 * small as f32 - 0.5).clamp(0.0, (small - 1) as f32);
    (p as usize, (p as usize + 1).min(small - 1), p.fract())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn covers_keep_their_proportions() {
        assert_eq!((fit(1000, 1000, 700), fit(1400, 700, 700), fit(300, 600, 700)), ((700, 700), (700, 350), (350, 700)));
        let wide = scaled(&RgbImage::new(500, 250), 100);
        assert_eq!((wide.width(), wide.height()), (100, 50));
    }

    #[test]
    fn damaged_and_strange_pictures_do_no_harm() {
        let mut png = Vec::new();
        RgbImage::from_pixel(9, 3, image::Rgb([250, 250, 250])).write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
        let p = decode(&png, [0; 3]).unwrap();
        for (w, h) in [(1920, 1080), (480, 800), (320, 200)] {
            let g = ground(&p, w, h);
            assert!(g.data.iter().all(|v| *v < 60), "white texts stay readable on it");
        }
        accent(&p);
        for cut in 0..png.len() {
            let _ = decode(&png[..cut], [0; 3]);
        }
        assert!(decode(b"", [0; 3]).is_err() && decode(b"\xff\xd8\xff\xe0 nothing", [0; 3]).is_err());
    }
}

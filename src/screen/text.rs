//! Letters: shapes them, breaks lines, and draws them.

use std::str::FromStr;

use ab_glyph_rasterizer::{point, Point, Rasterizer};
use rustybuzz::ttf_parser::{GlyphId, OutlineBuilder};
use rustybuzz::{Face, Language, UnicodeBuffer};

use super::canvas::{Canvas, Color};

static FONT: &[u8] = include_bytes!("../../assets/NotoSansCJKtc-Regular-subset.otf");

/// They do not stand at the start of a line.
const NOT_FIRST: &str = "、。，．・：；？！）」』】〕〉》〗’”…‥ー々ゝヽぁぃぅぇぉっゃゅょゎァィゥェォッャュョヮ%),.:;?!]}%";
/// They do not stand at its end.
const NOT_LAST: &str = "（「『【〔〈《〖‘“([{";

pub struct Font {
    face: Face<'static>,
}

struct Glyph {
    id: GlyphId,
    /// Byte of the text it belongs to.
    at: usize,
    x: f32,
    y: f32,
    advance: f32,
}

/// Both in pixels.
pub struct Line {
    glyphs: Vec<Glyph>,
    pub width: f32,
}

fn is_wide(c: char) -> bool {
    matches!(c as u32, 0x2E80..=0x9FFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF | 0xFE30..=0xFE4F | 0xFF00..=0xFFEF | 0x20000..=0x3FFFF)
}

/// Where a new line may begin.
fn may_break(before: char, after: char) -> bool {
    if NOT_LAST.contains(before) || NOT_FIRST.contains(after) || after.is_whitespace() {
        return false;
    }
    before.is_whitespace() || matches!(before, '-' | '/' | '–' | '—') || is_wide(before) || is_wide(after)
}

impl Font {
    pub fn new() -> Self {
        Self { face: Face::from_slice(FONT, 0).expect("the font is part of the program") }
    }

    /// Letters that the font lacks are left out: a gap reads better than boxes.
    pub fn known(&self, text: &str) -> String {
        let all: String = text.chars().filter(|c| c.is_whitespace() || self.face.glyph_index(*c).is_some()).collect();
        all.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    fn scale(&self, size: f32) -> f32 {
        size / self.face.units_per_em() as f32
    }

    pub fn line(&self, text: &str, size: f32) -> Line {
        let mut b = UnicodeBuffer::new();
        b.push_str(text);
        b.guess_segment_properties();
        // The same character looks different in Japanese
        let kana = text.chars().any(|c| matches!(c, 'ぁ'..='ヿ'));
        b.set_language(Language::from_str(if kana { "ja" } else { "zh-Hant" }).expect("a known language"));
        let shaped = rustybuzz::shape(&self.face, &[], b);
        let k = self.scale(size);
        let mut width = 0.0;
        let one = |(i, p): (&rustybuzz::GlyphInfo, &rustybuzz::GlyphPosition)| {
            let g = Glyph { id: GlyphId(i.glyph_id as u16), at: i.cluster as usize, x: width + p.x_offset as f32 * k, y: -p.y_offset as f32 * k, advance: p.x_advance as f32 * k };
            width += g.advance;
            g
        };
        let glyphs = shaped.glyph_infos().iter().zip(shaped.glyph_positions()).map(one).collect();
        Line { glyphs, width }
    }

    /// As many lines as needed. `true` if nothing had to be left out.
    pub fn wrap(&self, text: &str, size: f32, width: f32, most: usize) -> (Vec<Line>, bool) {
        let mut lines = Vec::new();
        let mut rest = text.trim();
        while !rest.is_empty() {
            let whole = self.line(rest, size);
            if whole.width <= width {
                lines.push(whole);
                return (lines, true);
            }
            if lines.len() + 1 == most {
                lines.push(self.shortened(rest, size, width));
                return (lines, false);
            }
            let end = whole.fits(width).max(rest.chars().next().map_or(1, char::len_utf8));
            // The space after the last word needs no room
            let end = end + rest[end..].len() - rest[end..].trim_start().len();
            let mut cut = None;
            let mut before = None;
            for (i, c) in rest.char_indices() {
                if before.is_some_and(|b| may_break(b, c)) && i <= end {
                    cut = Some(i);
                }
                if i > end {
                    break;
                }
                before = Some(c);
            }
            // A single word that is too long
            let cut = cut.unwrap_or(end);
            lines.push(self.line(rest[..cut].trim_end(), size));
            rest = rest[cut..].trim_start();
        }
        (lines, true)
    }

    /// One line that ends with dots if it is too long.
    pub fn shortened(&self, text: &str, size: f32, width: f32) -> Line {
        let line = self.line(text, size);
        if line.width <= width {
            return line;
        }
        let dots = self.line("…", size).width;
        self.line(&format!("{}…", text[..line.fits(width - dots)].trim_end()), size)
    }

    /// `y` is the base line.
    pub fn draw(&self, to: &mut Canvas, line: &Line, x: f32, y: f32, size: f32, color: Color) {
        let k = self.scale(size);
        for g in &line.glyphs {
            let Some(b) = self.face.glyph_bounding_box(g.id) else { continue };
            let (left, top) = (x + g.x, y + g.y);
            let (x0, y0) = ((left + b.x_min as f32 * k).floor() - 1.0, (top - b.y_max as f32 * k).floor() - 1.0);
            let (w, h) = ((b.width() as f32 * k) as usize + 4, (b.height() as f32 * k) as usize + 4);
            let mut pen = Pen { to: Rasterizer::new(w, h), k, x: left - x0, y: top - y0, start: point(0.0, 0.0), last: point(0.0, 0.0) };
            self.face.outline_glyph(g.id, &mut pen);
            pen.to.for_each_pixel_2d(|px, py, cover| to.mix(x0 as i32 + px as i32, y0 as i32 + py as i32, color, cover.min(1.0)));
        }
    }
}

impl Line {
    /// The length in bytes of what fits.
    fn fits(&self, width: f32) -> usize {
        let mut x = 0.0;
        for g in &self.glyphs {
            x += g.advance;
            if x > width {
                return g.at;
            }
        }
        self.glyphs.last().map_or(0, |g| g.at)
    }
}

struct Pen {
    to: Rasterizer,
    k: f32,
    x: f32,
    y: f32,
    start: Point,
    last: Point,
}

impl Pen {
    fn at(&self, x: f32, y: f32) -> Point {
        point(self.x + x * self.k, self.y - y * self.k)
    }
}

impl OutlineBuilder for Pen {
    fn move_to(&mut self, x: f32, y: f32) {
        self.start = self.at(x, y);
        self.last = self.start;
    }
    fn line_to(&mut self, x: f32, y: f32) {
        let p = self.at(x, y);
        self.to.draw_line(self.last, p);
        self.last = p;
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        let (a, p) = (self.at(x1, y1), self.at(x, y));
        self.to.draw_quad(self.last, a, p);
        self.last = p;
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        let (a, b, p) = (self.at(x1, y1), self.at(x2, y2), self.at(x, y));
        self.to.draw_cubic(self.last, a, b, p);
        self.last = p;
    }
    fn close(&mut self) {
        self.to.draw_line(self.last, self.start);
        self.last = self.start;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_break_where_readers_expect_it() {
        let f = Font::new();
        // Four characters fit; the comma must not begin the second line
        let (lines, all) = f.wrap("我的歌聲，裡有", 100.0, 420.0, 3);
        assert_eq!((lines.len(), all, lines[0].glyphs.len()), (2, true, 3 + 0));
        let (lines, _) = f.wrap("Symphony No. 9", 100.0, 510.0, 3);
        assert_eq!(lines[0].glyphs.len(), "Symphony".len());
        // Nothing is wider than allowed, whatever the text is
        for t in ["Donaudampfschifffahrtsgesellschaft", "很長很長很長很長很長很長很長的歌名", "a b c d e f g h i j k l m n o p", "😀🎵", "", "("] {
            let (lines, _) = f.wrap(&f.known(t), 100.0, 300.0, 2);
            assert!(lines.len() <= 2 && lines.iter().all(|l| l.width <= 300.0), "{t}");
        }
        assert_eq!(f.known("Song 😀  X\u{fe0f}"), "Song X");
    }
}

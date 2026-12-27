//! A screen at the HDMI socket: cover and song. It draws only when something changes, behind
//! everything else, and nothing here runs if no screen is connected.

mod canvas;
mod output;
mod text;

use std::net::Ipv4Addr;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use canvas::{Area, Canvas, Color};
use image::RgbImage;
use output::Output;
use text::{Font, Line};

use crate::now::{Cover, Phase, Shown};
use crate::settings::Language;
use crate::{locked, log, App};

const TICK: Duration = Duration::from_millis(200);
/// How long the former song stays while the next cover is on its way.
const PATIENCE: Duration = Duration::from_millis(1500);
/// The picture moves a little, so that nothing burns in.
const MOVE_EVERY: u64 = 120;
const WHITE: Color = [246, 244, 250];
const SOFT: Color = [196, 192, 206];
const DIM: Color = [150, 145, 163];
const DARK: Color = [13, 12, 17];
const ICON: &[u8] = include_bytes!("../../assets/icon-screen.png");

#[derive(Default)]
pub struct Screen(OnceLock<(usize, usize)>);

impl Screen {
    /// `None` if there is no screen.
    pub fn size(&self) -> Option<(usize, usize)> {
        self.0.get().copied()
    }
}

/// What is on the screen apart from the time.
#[derive(Clone)]
enum Scene {
    Song { shown: Shown, step: u64 },
    Idle { name: String, address: Option<Ipv4Addr>, dac: Option<String>, language: Language, step: u64 },
    Dark,
}

impl PartialEq for Scene {
    fn eq(&self, o: &Self) -> bool {
        match (self, o) {
            (Self::Song { shown: a, step: s }, Self::Song { shown: b, step: t }) => {
                let id = |s: &Shown| s.cover.as_ref().map(|c| c.id.clone());
                let live = |s: &Shown| s.song.duration;
                s == t && (&a.song.title, &a.song.artist, &a.song.album, &a.song.format, &a.output) == (&b.song.title, &b.song.artist, &b.song.album, &b.song.format, &b.output) && live(a) == live(b) && id(a) == id(b)
            }
            (Self::Idle { name: a, address: b, dac: c, language: d, step: e }, Self::Idle { name: v, address: w, dac: x, language: y, step: z }) => (a, b, c, d, e) == (v, w, x, y, z),
            (Self::Dark, Self::Dark) => true,
            _ => false,
        }
    }
}

/// The cover in the size of the screen, and what was made of it.
struct Prepared {
    id: String,
    picture: RgbImage,
    ground: Canvas,
    accent: Color,
}

/// The line with the progress, which changes every second.
struct Clock {
    area: Area,
    x: f32,
    y: f32,
    width: f32,
    unit: f32,
    accent: Color,
    duration: Option<f64>,
}

struct Painter {
    font: Font,
    w: usize,
    h: usize,
    prepared: Option<Prepared>,
    /// The icon does not change.
    icon: Option<RgbImage>,
}

pub fn run(app: Arc<App>) {
    let Some(out) = Output::open() else { return };
    crate::system::stay_behind();
    let (w, h) = out.size();
    log!("screen: {w} x {h}");
    let _ = app.screen.0.set((w, h));
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| follow(&app, &out))).is_err() {
        log!("screen: stopped because of a mistake in the program");
        let _ = out.show(&Canvas::new(w, h, [0; 3]), whole(w, h));
    }
}

fn whole(w: usize, h: usize) -> Area {
    Area { x: 0, y: 0, w, h }
}

fn follow(app: &App, out: &Output) {
    let (w, h) = out.size();
    let mut painter = Painter { font: Font::new(), w, h, prepared: None, icon: None };
    let mut scene = None;
    let mut still = Canvas::new(w, h, [0; 3]);
    let mut clock: Option<Clock> = None;
    let mut last_time = (u64::MAX, Phase::Between);
    let mut active = Instant::now();
    let mut waiting_since: Option<Instant> = None;
    let mut lit = true;
    loop {
        std::thread::sleep(TICK);
        let shown = app.now.shown();
        let (settings, name) = {
            let s = locked(&app.settings);
            (s.screen.clone(), s.name.clone())
        };
        let step = crate::now_us() / 1_000_000 / MOVE_EVERY;
        if shown.as_ref().is_some_and(|s| s.phase == Phase::Playing) {
            active = Instant::now();
        }
        let too_long = settings.off_after_min > 0 && active.elapsed() > Duration::from_secs(settings.off_after_min as u64 * 60);
        let next = match shown {
            _ if !settings.enabled || too_long => Scene::Dark,
            Some(shown) => {
                if shown.waiting {
                    // Better one change with everything than two
                    let since = *waiting_since.get_or_insert_with(Instant::now);
                    if since.elapsed() < PATIENCE && scene.is_some() {
                        continue;
                    }
                } else {
                    waiting_since = None;
                }
                Scene::Song { shown, step }
            }
            None => {
                waiting_since = None;
                let dac = locked(&app.device).as_ref().map(|d| d.name.clone());
                Scene::Idle { name, address: crate::mdns::own_address(Ipv4Addr::new(224, 0, 0, 251)).filter(|a| !a.is_unspecified()), dac, language: settings.language, step }
            }
        };
        let changed = scene.as_ref() != Some(&next);
        if changed {
            let done = match &next {
                Scene::Dark => {
                    painter.prepared = None;
                    clock = None;
                    still = Canvas::new(w, h, [0; 3]);
                    out.show(&still, whole(w, h))
                }
                Scene::Idle { name, address, dac, language, step } => {
                    painter.prepared = None;
                    clock = None;
                    still = painter.idle(name, *address, dac.as_deref(), *language, *step);
                    out.show(&still, whole(w, h))
                }
                Scene::Song { shown, step } => {
                    let (canvas, c) = painter.song(shown, *step);
                    still = canvas;
                    let mut all = still.clone();
                    painter.time(&mut all, &c, shown);
                    last_time = (shown.position as u64, shown.phase);
                    clock = Some(c);
                    out.show(&all, whole(w, h))
                }
            };
            if done.is_err() {
                log!("screen: cannot be drawn on");
                return;
            }
            let on = next != Scene::Dark;
            if on != lit {
                out.power(on);
                lit = on;
            }
        } else if let (Scene::Song { shown, .. }, Some(c)) = (&next, &clock) {
            let time = (shown.position as u64, shown.phase);
            if time != last_time {
                last_time = time;
                let mut part = still.clone();
                painter.time(&mut part, c, shown);
                let _ = out.show(&part, c.area);
            }
        }
        scene = Some(next);
    }
}

fn time(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

/// A slow walk around the centre.
fn shift(step: u64, unit: f32) -> (f32, f32) {
    const WAY: [(f32, f32); 8] = [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0), (-1.0, 1.0), (-1.0, 0.0), (-1.0, -1.0), (0.0, -1.0)];
    let (x, y) = WAY[(step % 8) as usize];
    (x * 6.0 * unit, y * 6.0 * unit)
}

impl Painter {
    /// 1 on a screen with 1920 x 1080.
    fn unit(&self) -> f32 {
        let (w, h) = (self.w as f32, self.h as f32);
        if w > h * 1.15 { (w / 1920.0).min(h / 1080.0) } else { (w / 1080.0).min(h / 1920.0) }
    }

    fn prepare(&mut self, cover: &Arc<Cover>, side: u32) {
        if self.prepared.as_ref().is_some_and(|p| p.id == cover.id) {
            return;
        }
        // A damaged picture may bring the decoder to its limits
        let decoded = std::panic::catch_unwind(|| canvas::decode(&cover.data, DARK)).map_err(|_| "damaged".to_string()).and_then(|r| r.map_err(|e| e.to_string()));
        self.prepared = match decoded {
            Ok(p) => {
                let picture = canvas::scaled(&p, side);
                let (ground, accent) = (canvas::ground(&picture, self.w, self.h), canvas::accent(&picture));
                Some(Prepared { id: cover.id.clone(), picture, ground, accent })
            }
            Err(e) => {
                log!("cover: {e}");
                None
            }
        };
    }

    fn song(&mut self, s: &Shown, step: u64) -> (Canvas, Clock) {
        let (w, h, u) = (self.w as f32, self.h as f32, self.unit());
        let wide = w > h * 1.15;
        let (dx, dy) = shift(step, u);
        let side = if wide { (h * 0.70).min(w * 0.42) } else { (w * 0.80).min(h * 0.50) };
        match &s.cover {
            Some(c) => self.prepare(c, side as u32),
            None => self.prepared = None,
        }
        let mut c = self.prepared.as_ref().map_or_else(|| Canvas::new(self.w, self.h, DARK), |p| p.ground.clone());
        let accent = self.prepared.as_ref().map_or(SOFT, |p| p.accent);
        // The square for the cover, then the column of the texts
        let (x, y) = if wide { (((h - side) / 2.0).min(w * 0.07) + dx, (h - side) / 2.0 + dy) } else { ((w - side) / 2.0 + dx, (h * 0.07).max(24.0 * u) + dy) };
        let (left, width) = if wide { (x + side + 90.0 * u, w - side - x + dx - 90.0 * u - (h - side).min(w * 0.14) / 2.0) } else { (x, side) };
        match &self.prepared {
            Some(p) => {
                let (pw, ph) = (p.picture.width() as f32, p.picture.height() as f32);
                c.picture(&p.picture, (x + (side - pw) / 2.0).max(0.0) as usize, (y + (side - ph) / 2.0).max(0.0) as usize);
            }
            None => record(&mut c, x, y, side),
        }

        let known = |t: &str| self.font.known(t);
        let (title, artist, album) = (known(&s.song.title), known(&s.song.artist), known(&s.song.album));
        let room = if wide { side } else { h - y - side - 24.0 * u - h * 0.05 };
        let mut size = if wide { 88.0 } else { 80.0 } * u;
        let smallest = 52.0 * u;
        let mut lines = self.font.wrap(&title, size, width, 3);
        // Two large lines, or three smaller ones
        while size > smallest && (!lines.1 || lines.0.len() > if size > 66.0 * u { 2 } else { 3 }) {
            size -= 4.0 * u;
            lines = self.font.wrap(&title, size, width, 3);
        }
        let mut blocks: Vec<(Vec<Line>, f32, Color, f32)> = vec![(lines.0, size, WHITE, 0.0)];
        if !artist.is_empty() {
            blocks.push((self.font.wrap(&artist, 48.0 * u, width, 2).0, 48.0 * u, SOFT, 26.0 * u));
        }
        if !album.is_empty() && album != title {
            blocks.push((self.font.wrap(&album, 38.0 * u, width, 2).0, 38.0 * u, DIM, 18.0 * u));
        }
        let leading = |size: f32| size * 1.32;
        let height: f32 = blocks.iter().map(|(l, size, _, gap)| gap + l.len() as f32 * leading(*size)).sum();
        // Below: format, then the progress
        let foot = 150.0 * u;
        let top = if wide { y } else { y + side + 24.0 * u };
        let mut line_y = if wide { top + ((room - foot - height) / 2.0).max(0.0) } else { top };
        for (lines, size, color, gap) in &blocks {
            line_y += gap;
            for l in lines {
                self.font.draw(&mut c, l, left, line_y + size * 1.04, *size, *color);
                line_y += leading(*size);
            }
        }
        let bar = if wide { top + room - 52.0 * u } else { (line_y + 130.0 * u).min(top + room - 52.0 * u) };
        let format = [&s.song.format, &s.output].into_iter().filter(|t| !t.is_empty()).map(String::as_str).collect::<Vec<_>>().join("  →  ");
        let format = self.font.shortened(&format, 30.0 * u, width);
        self.font.draw(&mut c, &format, left, bar - 34.0 * u, 30.0 * u, DIM);
        let area = Area { x: (left - 6.0 * u).max(0.0) as usize, y: (bar - 8.0 * u).max(0.0) as usize, w: (width + 12.0 * u) as usize, h: (76.0 * u) as usize };
        let area = Area { w: area.w.min(self.w - area.x.min(self.w)), h: area.h.min(self.h - area.y.min(self.h)), ..area };
        (c, Clock { area, x: left, y: bar, width, unit: u, accent, duration: s.song.duration })
    }

    fn time(&self, c: &mut Canvas, k: &Clock, s: &Shown) {
        let u = k.unit;
        let thick = (6.0 * u).max(2.0);
        let size = 30.0 * u;
        let base = k.y + thick + 42.0 * u;
        if let Some(d) = k.duration {
            c.fill(k.x, k.y, k.width, thick, WHITE, 0.16);
            c.fill(k.x, k.y, k.width * (s.position / d).clamp(0.0, 1.0) as f32, thick, k.accent, 1.0);
            let end = self.font.line(&time(d), size);
            self.font.draw(c, &end, k.x + k.width - end.width, base, size, DIM);
        }
        let mut x = k.x;
        if s.phase == Phase::Paused {
            for i in [0.0, 11.0] {
                c.fill(x + i * u, base - 22.0 * u, 6.0 * u, 22.0 * u, SOFT, 1.0);
            }
            x += 32.0 * u;
        }
        self.font.draw(c, &self.font.line(&time(s.position), size), x, base, size, SOFT);
    }

    fn idle(&mut self, name: &str, address: Option<Ipv4Addr>, dac: Option<&str>, language: Language, step: u64) -> Canvas {
        let u = self.unit();
        let mut c = Canvas::new(self.w, self.h, [0; 3]);
        let icon = self.icon.get_or_insert_with(|| canvas::decode(ICON, [0; 3]).map_or_else(|_| RgbImage::new(1, 1), |p| canvas::scaled(&p, (240.0 * u) as u32)));
        let zh = language == Language::Zh;
        let texts = [
            (name.to_string(), 60.0, WHITE),
            (if dac.is_some() { if zh { "等待播放" } else { "Ready" } } else if zh { "沒有找到 DAC" } else { "No DAC found" }.to_string(), 36.0, SOFT),
            (dac.unwrap_or_default().to_string(), 30.0, DIM),
            (address.map_or(String::new(), |a| format!("http://{a}")), 30.0, DIM),
        ];
        let lines: Vec<(Line, f32, Color)> = texts.iter().map(|(t, size, color)| (self.font.shortened(&self.font.known(t), size * u, self.w as f32 * 0.8), size * u, *color)).collect();
        let width = lines.iter().map(|l| l.0.width).fold(icon.width() as f32, f32::max);
        let height = icon.height() as f32 + 20.0 * u + lines.iter().map(|l| l.1 * 1.6).sum::<f32>();
        // This picture may stay for hours, so it walks over the whole screen
        let part = |n: u64| ((step + 1) * n % 7) as f32 / 6.0;
        let (free_x, free_y) = (self.w as f32 - width, self.h as f32 - height);
        let x = free_x * (0.1 + 0.8 * part(3));
        let mut y = free_y * (0.1 + 0.8 * part(2));
        c.picture(icon, x.max(0.0) as usize, y.max(0.0) as usize);
        y += icon.height() as f32 + 20.0 * u;
        for (l, size, color) in &lines {
            self.font.draw(&mut c, l, x, y + size * 1.15, *size, *color);
            y += size * 1.6;
        }
        c
    }
}

/// In place of a cover.
fn record(c: &mut Canvas, x: f32, y: f32, side: f32) {
    c.fill(x, y, side, side, [30, 27, 38], 1.0);
    let (cx, cy) = (x + side / 2.0, y + side / 2.0);
    c.ring(cx, cy, side * 0.38, 0.0, [44, 40, 55], 1.0);
    for r in [0.34, 0.29, 0.24, 0.19] {
        c.ring(cx, cy, side * r, side * r - (side * 0.003).max(1.0), [62, 57, 76], 1.0);
    }
    c.ring(cx, cy, side * 0.13, side * 0.02, [96, 84, 150], 1.0);
}

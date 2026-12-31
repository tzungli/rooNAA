//! Measures which modulators and filters this device can keep up with, with the same threads that work
//! during playback.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::filter::{design, Filter};
use super::modulator::Kind;
use super::{Chain, Target};
use crate::stream::{Encoding, Format};
use crate::{locked, log, system, App};

/// Times faster than playback. The rest is for the network, the DAC, and a device that gets warm.
const NEEDED: f32 = 1.25;
const RATES: [u32; 4] = [64, 128, 256, 512];
const SOURCE: usize = 44_100;
const BLOCK: usize = 441;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    model: String,
    version: String,
    needed: f32,
    /// Lowest clock of the processor during the test, 0 if unknown.
    clock_mhz: u32,
    /// Modulator, multiple of 44.1 kHz, times faster than playback.
    modulators: Vec<(Kind, u32, f32)>,
    /// To 8 times the rate.
    filters: Vec<(Filter, f32)>,
}

impl Report {
    pub fn fits(&self, kind: Kind, multiple: u32) -> bool {
        self.modulators.iter().any(|m| (m.0, m.1) == (kind, multiple) && m.2 >= NEEDED)
    }

    /// `times` is the source as a multiple of 44.1 or 48 kHz. Twice the samples take at most twice the
    /// time, because fewer steps follow to the same rate.
    pub fn fits_filter(&self, filter: Filter, times: u32) -> bool {
        let needed = NEEDED * times as f32;
        if let Some(f) = self.filters.iter().find(|f| f.0 == filter) {
            return f.1 >= needed;
        }
        // Backward compatibility for cached speed reports from earlier versions:
        // RooGaussProMid / HqpPsgLongMp share the same 641-tap block=512 FFT cost as RooGaussPro.
        if matches!(filter, Filter::RooGaussProMid | Filter::HqpPsgLongMp | Filter::RooGaussShortMid) {
            return self.filters.iter().any(|f| f.0 == Filter::RooGaussPro && f.1 >= needed);
        }
        false
    }
}

#[derive(Default)]
pub struct Test {
    running: AtomicBool,
    done: AtomicU32,
}

const STEPS: u32 = (Kind::ALL.len() * RATES.len() + Filter::ALL.len()) as u32;

impl Test {
    /// From 0 to 1, or nothing while no test runs.
    pub fn progress(&self) -> Value {
        if self.running.load(Ordering::SeqCst) { json!(self.done.load(Ordering::Relaxed) as f32 / STEPS as f32) } else { Value::Null }
    }
}

/// What was measured on the same model with the same version.
pub fn load(model: &str) -> Option<Report> {
    let r: Report = serde_json::from_str(&system::load_speeds()?).ok()?;
    (r.model == model && r.version == crate::VERSION).then_some(r)
}

/// Something like music: a few tones and noise, 6 dB below full scale.
fn sound() -> Vec<f64> {
    let mut noise = 1u32;
    (0..SOURCE)
        .map(|i| {
            noise ^= noise << 13;
            noise ^= noise >> 17;
            noise ^= noise << 5;
            let t = i as f64 / SOURCE as f64 * std::f64::consts::TAU;
            0.2 * (t * 60.0).sin() + 0.15 * (t * 1000.0).sin() + 0.1 * (t * 7000.0).sin() + 0.05 * (noise as f64 / u32::MAX as f64 - 0.5)
        })
        .collect()
}

/// Times faster than playback, or `None` if `stop` became true.
fn measure(target: &Target, sound: &[f64], stop: &dyn Fn() -> bool) -> Option<f32> {
    let mut chain = Chain::new(target);
    let mut out = Vec::new();
    // Gets the caches and the threads going
    for x in sound.chunks_exact(BLOCK).take(5) {
        chain.run([x, x], &mut out, true);
    }
    let began = Instant::now();
    let mut done = 0;
    // The long filters work in bursts, so they need a longer run
    for x in sound.chunks_exact(BLOCK) {
        out.clear();
        chain.run([x, x], &mut out, false);
        done += x.len();
        if stop() {
            return None;
        }
        // Far too slow is clear early
        if began.elapsed().as_secs_f32() > 1.5 {
            break;
        }
    }
    chain.run([&[], &[]], &mut out, true);
    Some(done as f32 / SOURCE as f32 / began.elapsed().as_secs_f32())
}

fn run(app: &App) -> Option<Report> {
    let stop = || locked(&app.stream).is_some();
    let sound = sound();
    let clock = AtomicU32::new(system::clock_mhz().unwrap_or(0));
    let step = || {
        clock.fetch_min(system::clock_mhz().unwrap_or(0), Ordering::Relaxed);
        app.speed_test.done.fetch_add(1, Ordering::Relaxed);
    };
    let target = |filter, kind: Option<Kind>, multiple: u32| {
        let (encoding, rate) = if kind.is_some() { (Encoding::DsdU32Be, 44_100 * multiple) } else { (Encoding::S32Le, 352_800) };
        Target { filter, ratio: 8, format: Format { encoding, rate, channels: 2 }, kind, bits: 32, cross: false, headroom_db: 0.0 }
    };
    let mut modulators = Vec::new();
    for kind in Kind::ALL {
        let mut last = f32::MAX;
        for multiple in RATES {
            // Twice the rate takes nearly twice the time, so there is no hope left
            last = if last < NEEDED { last / 2.0 } else { measure(&target(Filter::RooGaussShortMid, Some(kind), multiple), &sound, &stop)? };
            modulators.push((kind, multiple, last));
            step();
        }
    }
    let mut filters = Vec::new();
    for filter in Filter::ALL {
        design(filter, 8);
        filters.push((filter, measure(&target(filter, None, 0), &sound, &stop)?));
        step();
    }
    Some(Report { model: app.model.clone(), version: crate::VERSION.into(), needed: NEEDED, clock_mhz: clock.into_inner(), modulators, filters })
}

/// Runs in the background. What starts to play ends it.
pub fn start(app: &Arc<App>) -> Result<(), &'static str> {
    if locked(&app.stream).is_some() {
        return Err("busy");
    }
    if app.speed_test.running.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    app.speed_test.done.store(0, Ordering::Relaxed);
    let app = app.clone();
    std::thread::spawn(move || {
        system::prefer();
        match run(&app) {
            Some(r) => {
                log!("speed: at {} MHz", r.clock_mhz);
                for (kind, multiple, speed) in &r.modulators {
                    log!("speed: {kind:?} DSD{multiple} {speed:.2}x");
                }
                for (filter, speed) in &r.filters {
                    log!("speed: {filter:?} {speed:.1}x");
                }
                if let Err(e) = serde_json::to_vec(&r).map_err(std::io::Error::from).and_then(|j| system::save_speeds(&j)) {
                    log!("the speeds cannot be saved: {e}");
                }
                *locked(&app.speeds) = Some(r);
            }
            None => log!("the speed test was ended because something plays"),
        }
        app.speed_test.running.store(false, Ordering::SeqCst);
    });
    Ok(())
}

//! How well the audio of rooPlayer gets here, and a longer buffer where it comes too irregularly.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use crate::{locked, log, system, App};

/// After more than this the cable was pulled or the computer slept. No buffer is long enough for that.
const NO_USE_AFTER: Duration = Duration::from_secs(5);

/// Watches the buffer of one stream.
#[derive(Default)]
pub struct Level {
    /// It was filled once, so that a low level means something.
    filled: bool,
    /// A live source, which cannot be sent ahead of time. A longer buffer would stay empty.
    live: bool,
}

/// What is known when a packet arrives, before its audio counts.
pub struct Arrival {
    pub buffered_ms: u32,
    /// What the sender tries to keep here.
    pub wanted_ms: u32,
    /// Time since the packet before.
    pub quiet: Duration,
    /// How often the sender sends something in any case.
    pub every: Duration,
    /// Packets before this one were lost.
    pub gap: bool,
}

impl Level {
    pub fn of(live: bool) -> Self {
        Self { filled: false, live }
    }

    /// `true` if the buffer nearly or completely ran dry because the network was late. A sender that
    /// has nothing to send still tells so, which is no reason for a longer buffer.
    pub fn is_short(&mut self, a: &Arrival) -> bool {
        if a.buffered_ms >= a.wanted_ms / 5 * 4 {
            self.filled = true;
        }
        let late = a.gap || a.quiet > (a.every * 5 / 2).clamp(Duration::from_millis(40), Duration::from_millis(100));
        if self.live || !self.filled || !late || a.buffered_ms > a.wanted_ms * 3 / 10 {
            return false;
        }
        self.filled = false;
        a.quiet < NO_USE_AFTER
    }
}

/// The next length after `now`, which was too short for a silence of `quiet_ms`.
fn longer(now: u32, quiet_ms: u32, most: u32) -> u32 {
    (now * 2).max(quiet_ms * 3 / 2).next_multiple_of(100).min(most)
}

impl App {
    /// The sender follows at once, and the length stays until the person sets another one.
    pub fn lengthen_buffer(self: &Arc<Self>, quiet: Duration) {
        let link = self.link();
        let new = {
            let mut s = locked(&self.settings);
            let now = s.buffer_ms(link);
            let next = longer(now, quiet.as_millis() as u32, s.transport.buffer_max_ms);
            if !s.transport.buffer_auto || next <= now {
                return;
            }
            s.transport.buffer_grown_ms = next;
            log!("the audio came {} ms late, the buffer is now {next} ms instead of {now} ms", quiet.as_millis());
            s.clone()
        };
        self.transport_changed();
        if let Err(e) = system::save_settings(&new) {
            log!("card: {e}");
        }
    }

    /// For rooPlayer, together with the answer to its ping.
    pub fn link_quality(&self) -> Value {
        let wifi = self.wifi.active();
        let w = serde_json::to_value(self.wifi.status()).unwrap_or_default();
        let speed = if wifi { w["speed"].clone() } else { json!(Some(system::network_card().2).filter(|s| *s > 0)) };
        let (signal, frequency) = if wifi { (w["signal"].clone(), w["frequency"].clone()) } else { Default::default() };
        json!({ "wifi": wifi, "speed": speed, "signal": signal, "frequency": frequency })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn at(buffered_ms: u32, quiet: u64, gap: bool) -> Arrival {
        Arrival { buffered_ms, wanted_ms: 500, quiet: Duration::from_millis(quiet), every: Duration::from_millis(20), gap }
    }

    #[test]
    fn only_a_late_network_makes_the_buffer_short() {
        let filled = || {
            let mut l = Level::default();
            assert!(!l.is_short(&at(0, 400, false)), "it was never full");
            assert!(!l.is_short(&at(480, 1, false)));
            l
        };
        assert!(!filled().is_short(&at(300, 200, false)), "enough was left");
        assert!(!filled().is_short(&at(50, 20, false)), "the source was slow");
        assert!(filled().is_short(&at(50, 1, true)), "packets were lost");
        assert!(!filled().is_short(&at(0, 9000, false)), "the computer slept");
        let mut l = filled();
        assert!(l.is_short(&at(0, 700, false)));
        assert!(!l.is_short(&at(0, 700, false)), "counts once, until it was full again");
        let mut live = Level { live: true, ..filled() };
        assert!(!live.is_short(&at(0, 700, false)));
    }

    #[test]
    fn the_buffer_grows_in_steps_up_to_the_limit() {
        assert_eq!([longer(500, 450, 2000), longer(100, 90, 2000), longer(200, 900, 2000), longer(1500, 0, 2000)], [1000, 200, 1400, 2000]);
    }
}

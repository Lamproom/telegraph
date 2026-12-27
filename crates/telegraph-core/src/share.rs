//! Whether the compositor's own signal means a screen share.
//!
//! PipeWire and Logbook say plainly when the screen is shared. The
//! compositor sees recorders neither of them knows (`wf-recorder`, OBS over
//! wlr-screencopy), but Hyprland's `screencast` events need reading: every
//! screenshot is a start and a stop, a screen that stands still counts as
//! stopped 500 ms after its last frame, and some recorders start and stop
//! once per frame. [`Casts`] makes one share out of all that. It has no clock
//! of its own.

use std::collections::BTreeMap;

/// Milliseconds the screen must be copied for before it is a share and not a
/// screenshot, and how long a pause may be while that is still open.
pub const SETTLE: u64 = 1_000;
/// Milliseconds a share lasts after its last stop: the screen may only stand
/// still.
pub const HOLD: u64 = 10_000;

/// The compositor's casts now. Times are any clock in milliseconds that
/// never goes back.
#[derive(Debug, Clone, Default)]
pub struct Casts {
    /// Starts minus stops, by kind (`monitor`, `window`).
    running: BTreeMap<String, u32>,
    /// When the copying that goes on now began.
    since: Option<u64>,
    /// When the last of `running` stopped.
    idle: Option<u64>,
    sharing: bool,
}

impl Casts {
    pub fn sharing(&self) -> bool {
        self.sharing
    }

    fn busy(&self) -> bool {
        self.running.values().any(|n| *n > 0)
    }

    pub fn started(&mut self, kind: &str, now: u64) {
        self.tick(now);
        *self.running.entry(kind.into()).or_default() += 1;
        self.idle = None;
        let since = *self.since.get_or_insert(now);
        self.sharing |= now >= since + SETTLE;
    }

    /// One stopped. It may have started before anyone listened.
    pub fn stopped(&mut self, kind: &str, now: u64) {
        self.tick(now);
        if let Some(n) = self.running.get_mut(kind) {
            *n = n.saturating_sub(1);
        }
        self.settle_idle(now);
    }

    /// The compositor went away, and its casts with it.
    pub fn lost(&mut self, now: u64) {
        self.tick(now);
        self.running.clear();
        self.settle_idle(now);
    }

    fn settle_idle(&mut self, now: u64) {
        if self.since.is_some() && !self.busy() {
            self.idle.get_or_insert(now);
        }
    }

    /// When [`Casts::tick`] next has something to do.
    pub fn deadline(&self) -> Option<u64> {
        match self.idle {
            Some(t) => Some(t + if self.sharing { HOLD } else { SETTLE }),
            None if self.sharing => None,
            None => self.since.map(|t| t + SETTLE),
        }
    }

    /// Time passed.
    pub fn tick(&mut self, now: u64) {
        if self.deadline().is_none_or(|t| now < t) {
            return;
        }
        if self.idle.is_some() {
            *self = Casts::default();
        } else {
            self.sharing = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_screenshot_is_not_a_share() {
        // `grim` under Hyprland 0.57 starts and stops in the same
        // millisecond; one that keeps its session stops after 500.
        for stop in [0, 500] {
            let mut c = Casts::default();
            c.started("monitor", 0);
            c.stopped("monitor", stop);
            while let Some(t) = c.deadline() {
                c.tick(t);
                assert!(!c.sharing());
            }
        }
    }

    #[test]
    fn a_recording_is_one_share() {
        // One session: a share once it has gone on for a while.
        let mut c = Casts::default();
        c.started("monitor", 0);
        assert!(!c.sharing());
        c.tick(c.deadline().unwrap());
        assert!(c.sharing());
        assert_eq!(c.deadline(), None);
        // The screen stands still and moves again: still the same share.
        c.stopped("monitor", 5_000);
        c.tick(5_000 + HOLD - 1);
        assert!(c.sharing());
        c.started("monitor", 5_000 + HOLD - 1);
        c.stopped("monitor", 20_000);
        c.tick(20_000 + HOLD);
        assert!(!c.sharing() && c.deadline().is_none());

        // wf-recorder starts and stops for every frame.
        let mut c = Casts::default();
        for t in (0..3_000).step_by(20) {
            c.started("region", t);
            c.stopped("region", t + 5);
            assert_eq!(c.sharing(), t >= SETTLE, "at {t}");
        }
    }

    #[test]
    fn stops_that_do_not_match() {
        let mut c = Casts::default();
        // It started before the daemon did.
        c.stopped("window", 0);
        assert_eq!(c.deadline(), None);
        // Two shares: one stop leaves the other.
        c.started("monitor", 0);
        c.started("monitor", 10);
        c.stopped("monitor", 2_000);
        assert!(c.sharing() && c.deadline().is_none());
        // The compositor crashed: no stop will come.
        c.lost(3_000);
        c.tick(3_000 + HOLD);
        assert!(!c.sharing());
    }
}

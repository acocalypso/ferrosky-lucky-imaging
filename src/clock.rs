// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Christian Wöhrle and the Ferrosky Lucky Imaging contributors
// Copyright (c) 2026 Christian Wöhrle (PINS LuckyCapture)
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/SessionClock.cs

//! Times of the frames that a change of the system clock cannot put out of order.

use std::time::{Duration, Instant};

/// How far the time of the daemon may be from the arrival of a frame. A frame can wait in the shared
/// memory while the computer is busy; more than this means that somebody set the clock.
const TOLERANCE_NS: u64 = 10_000_000_000;

/// The system time at the start of a session, continued with the steady clock.
#[derive(Debug)]
pub struct SessionClock {
    anchor_ns: u64,
    started: Instant,
    last: u64,
}

impl SessionClock {
    /// A clock that shows `utc_ns` (nanoseconds since 1970) at `started`.
    pub fn new(utc_ns: u64, started: Instant) -> Self {
        Self {
            anchor_ns: utc_ns,
            started,
            last: 0,
        }
    }

    /// The time at `instant`.
    pub fn at(&self, instant: Instant) -> u64 {
        self.anchor_ns + nanos(instant.saturating_duration_since(self.started))
    }

    /// The start of the exposure of a frame that arrived at `arrival`: the time the daemon reports,
    /// or the arrival minus the exposure when the clock was set. Times always grow.
    pub fn exposure_start(&mut self, reported: u64, exposure: Duration, arrival: Instant) -> u64 {
        let expected = self.at(arrival).saturating_sub(nanos(exposure));
        let time = if reported.abs_diff(expected) <= TOLERANCE_NS {
            reported
        } else {
            expected
        };
        // SER counts in steps of 100 ns.
        self.last = time.max(self.last + 100);
        self.last
    }
}

fn nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANCHOR: u64 = 1_760_400_000_000_000_000;
    const SECOND: u64 = 1_000_000_000;

    #[test]
    fn session_times_ignore_steps_of_the_system_clock() {
        let start = Instant::now();
        let mut clock = SessionClock::new(ANCHOR, start);
        let exposure = Duration::from_millis(500);
        let mut frame = |second: u64, reported: u64| {
            clock.exposure_start(reported, exposure, start + Duration::from_secs(second))
        };
        // The daemon knows the start of the exposure best.
        assert_eq!(frame(1, ANCHOR + SECOND / 2 - 7), ANCHOR + SECOND / 2 - 7);
        // Two hours back, then five hours ahead.
        assert_eq!(frame(2, ANCHOR - 7200 * SECOND), ANCHOR + SECOND * 3 / 2);
        assert_eq!(frame(3, ANCHOR + 18_000 * SECOND), ANCHOR + SECOND * 5 / 2);
        // A small step back does not change the order.
        assert_eq!(frame(3, ANCHOR + SECOND), ANCHOR + SECOND * 5 / 2 + 100);
    }
}

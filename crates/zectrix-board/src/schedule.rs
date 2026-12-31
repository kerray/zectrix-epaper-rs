//! A wake-up time that survives other wake-ups.
//!
//! A device that sleeps until a planned time can be woken earlier by a button. To go back to
//! sleep for the rest only, the plan is kept as a reading of the RTC timer, which runs
//! through deep sleep and every reset but a power-up.
//!
//! The plan is kept in timer **ticks**, not in microseconds: the RTC's RC oscillator is
//! measured anew at every start, so the microseconds since power-up jump by hours after some
//! weeks. The difference of two tick counts only carries the error of the time between them,
//! which the sleep timer has as well.

/// The RTC timer at one moment: its raw count, and the same as microseconds at the current
/// calibration. The ratio of the two is the length of a tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RtcTime {
    pub ticks: u64,
    pub us: u64,
}

impl RtcTime {
    /// The tick count `s` seconds from now.
    pub fn after_s(self, s: u32) -> u64 {
        let ticks = u128::from(s) * 1_000_000 * u128::from(self.ticks) / u128::from(self.us.max(1));
        self.ticks
            .saturating_add(u64::try_from(ticks).unwrap_or(u64::MAX))
    }

    /// Milliseconds until the tick count `deadline`, `None` once it has passed.
    pub fn until_ms(self, deadline: u64) -> Option<u64> {
        let ticks = deadline.checked_sub(self.ticks).filter(|&t| t > 0)?;
        let ms = u128::from(ticks) * u128::from(self.us) / u128::from(self.ticks.max(1)) / 1000;
        Some(u64::try_from(ms).unwrap_or(u64::MAX))
    }
}

/// How long to sleep, in ms, after a wake that did not do the planned work: until `deadline`.
/// `min_ms` if it has passed, is nearer than that or was never set: the timer wake that
/// follows then does the work. A deadline more than `max_ms` away cannot be real and counts
/// as never set.
pub fn sleep_rest_ms(deadline: Option<u64>, now: RtcTime, min_ms: u64, max_ms: u64) -> u64 {
    deadline
        .and_then(|d| now.until_ms(d))
        .filter(|&ms| ms <= max_ms)
        .unwrap_or(0)
        .max(min_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 136 kHz, the nominal RC oscillator, times `drift` per mille.
    fn at(ticks: u64, drift: u64) -> RtcTime {
        RtcTime {
            ticks,
            us: ticks * 1_000_000 / 136_000 * drift / 1000,
        }
    }

    const MIN: u64 = 2_000;
    const MAX: u64 = 12 * 3_600_000;

    #[test]
    fn a_short_visit_leaves_the_plan_alone() {
        let start = at(136_000 * 3_600, 1000);
        let deadline = start.after_s(1_800);
        // Woken after 10 min, awake for 30 s.
        let now = at(start.ticks + 136_000 * 630, 1000);
        let ms = sleep_rest_ms(Some(deadline), now, MIN, MAX);
        assert!((1_169_990..=1_170_010).contains(&ms), "{ms}");
        // And once more: the visits do not add up.
        let now = at(start.ticks + 136_000 * 1_700, 1000);
        let ms = sleep_rest_ms(Some(deadline), now, MIN, MAX);
        assert!((99_990..=100_010).contains(&ms), "{ms}");
    }

    #[test]
    fn passed_near_missing_or_absurd() {
        let now = at(136_000 * 100, 1000);
        assert_eq!(sleep_rest_ms(Some(now.ticks - 1), now, MIN, MAX), MIN);
        assert_eq!(sleep_rest_ms(Some(now.ticks), now, MIN, MAX), MIN);
        assert_eq!(sleep_rest_ms(Some(now.after_s(1)), now, MIN, MAX), MIN);
        assert_eq!(sleep_rest_ms(None, now, MIN, MAX), MIN);
        assert_eq!(sleep_rest_ms(Some(u64::MAX), now, MIN, MAX), MIN);
        // The longest real plan is kept.
        let ms = sleep_rest_ms(Some(now.after_s(12 * 3600)), now, MIN, MAX);
        assert!(ms > MAX - 10, "{ms}");
    }

    #[test]
    fn a_new_calibration_after_months_does_not_move_the_plan() {
        let start = at(136_000 * 86_400 * 90, 1000);
        let deadline = start.after_s(3_600);
        // The oscillator now measures 1 % slower: 1 % of the hour, not of the 90 days.
        let now = at(start.ticks + 1, 1010);
        let ms = sleep_rest_ms(Some(deadline), now, MIN, MAX);
        assert!((3_635_000..=3_637_000).contains(&ms), "{ms}");
    }

    #[test]
    fn just_after_power_up() {
        let zero = RtcTime { ticks: 0, us: 0 };
        assert_eq!(zero.after_s(10), 0);
        assert_eq!(sleep_rest_ms(Some(0), zero, MIN, MAX), MIN);
    }
}

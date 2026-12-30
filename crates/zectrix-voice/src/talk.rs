//! What the buttons do in a conversation without a screen, the volume, and the waiting tick.

use zectrix_screen::Event;

pub const DEFAULT_VOLUME: u8 = 70;
/// Quieter is easily taken for a dead speaker.
pub const MIN_VOLUME: u8 = 30;
/// Above this, speech at full scale may distort in the amplifier.
pub const MAX_VOLUME: u8 = 90;
const VOLUME_STEP: u8 = 10;

/// A usable volume from a stored one.
pub fn valid_volume(v: u8) -> u8 {
    if (MIN_VOLUME..=MAX_VOLUME).contains(&v) {
        v
    } else {
        DEFAULT_VOLUME
    }
}

/// The volume after a press of Up (`louder`) or Down.
pub fn step_volume(v: u8, louder: bool) -> u8 {
    let v = if louder {
        v.saturating_add(VOLUME_STEP)
    } else {
        v.saturating_sub(VOLUME_STEP)
    };
    v.clamp(MIN_VOLUME, MAX_VOLUME)
}

/// What the device is doing when a button is pressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Situation {
    /// Ready for a question.
    Idle,
    /// A question is on its way.
    Busy,
    /// An answer plays.
    Playing,
}

/// Decides what OK means: it stops an answer as soon as it is pressed, and starts a
/// question once it is held.
#[derive(Clone, Copy, Debug, Default)]
pub struct Talk {
    down: bool,
    /// The press that is going on stopped an answer.
    stopped: bool,
    /// A question should start as soon as it can.
    wanted: bool,
}

impl Talk {
    /// OK's debounced level. True: stop the answer.
    pub fn level(&mut self, down: bool, now: Situation) -> bool {
        let pressed = down && !self.down;
        self.down = down;
        if !down {
            self.stopped = false;
            self.wanted = false;
        }
        if pressed && now == Situation::Playing {
            self.stopped = true;
        }
        pressed && self.stopped
    }

    /// A button event. After stopping an answer it can take a moment until the next question
    /// may start, so the wish is kept while OK stays down ([`wanted`](Self::wanted)). OK held
    /// while a question is on its way is not a wish: there was no beep.
    pub fn event(&mut self, event: Event, now: Situation) {
        if event == Event::TalkStart && (now == Situation::Idle || self.stopped) {
            self.wanted = true;
        }
    }

    pub fn wanted(&self) -> bool {
        self.wanted
    }

    /// The question started.
    pub fn started(&mut self) {
        *self = Self {
            down: self.down,
            ..Self::default()
        };
    }
}

/// How often the waiting tick sounds.
pub const TICK_MS: u64 = 3_000;

/// The waiting tick: every [`TICK_MS`] while a question is on its way.
#[derive(Clone, Copy, Debug, Default)]
pub struct Ticker {
    next: Option<u64>,
}

impl Ticker {
    /// True when a tick is due.
    pub fn poll(&mut self, busy: bool, now: u64) -> bool {
        if !busy {
            self.next = None;
            return false;
        }
        let due = self.next.is_some_and(|t| now >= t);
        if due || self.next.is_none() {
            self.next = Some(now + TICK_MS);
        }
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zectrix_screen::{Button, Buttons};

    /// OK is down from 1000 ms to `up`. `situation(t, stopped)` is what the device does.
    /// Returns when the answer was stopped and when a question was first wanted.
    fn press(up: u64, situation: impl Fn(u64, bool) -> Situation) -> (Option<u64>, Option<u64>) {
        let (mut buttons, mut talk) = (Buttons::default(), Talk::default());
        let (mut stop, mut want) = (None, None);
        for t in (0..up + 200).step_by(5) {
            buttons.input(Button::Ok, (1_000..up).contains(&t), t);
            let mut now = situation(t, stop.is_some());
            while let Some(e) = buttons.poll(t) {
                talk.event(e, now);
            }
            if talk.level(buttons.is_down(Button::Ok), now) {
                stop = Some(t);
                now = situation(t, true);
            }
            if want.is_none() && talk.wanted() && now == Situation::Idle {
                want = Some(t);
            }
        }
        assert!(!talk.wanted(), "a wish outlived its press");
        (stop, want)
    }

    #[test]
    fn idle() {
        assert_eq!(press(1_200, |_, _| Situation::Idle), (None, None));
        assert_eq!(press(3_000, |_, _| Situation::Idle), (None, Some(1_400)));
    }

    #[test]
    fn a_press_stops_the_answer_and_a_hold_asks_again() {
        let playing = |_, stopped| {
            if stopped {
                Situation::Idle
            } else {
                Situation::Playing
            }
        };
        assert_eq!(press(1_200, playing), (Some(1_030), None));
        assert_eq!(press(3_000, playing), (Some(1_030), Some(1_400)));
    }

    #[test]
    fn the_question_waits_until_the_old_one_is_put_away() {
        let slow = |t, stopped| match (stopped, t) {
            (false, _) => Situation::Playing,
            (true, ..1_700) => Situation::Busy,
            _ => Situation::Idle,
        };
        assert_eq!(press(3_000, slow), (Some(1_030), Some(1_700)));
        // Let go before that: no question.
        assert_eq!(press(1_600, slow), (Some(1_030), None));
    }

    #[test]
    fn a_hold_while_waiting_does_not_spoil_the_answer() {
        let answer_at_2_s = |t, _| {
            if t < 2_000 {
                Situation::Busy
            } else {
                Situation::Playing
            }
        };
        assert_eq!(press(3_000, answer_at_2_s), (None, None));
    }

    #[test]
    fn volume_stays_in_its_limits() {
        let mut v = DEFAULT_VOLUME;
        for _ in 0..20 {
            v = step_volume(v, true);
        }
        assert_eq!(v, MAX_VOLUME);
        for _ in 0..20 {
            v = step_volume(v, false);
        }
        assert_eq!(v, MIN_VOLUME);
        assert_eq!(step_volume(70, true), 80);
        for (stored, want) in [(0, 70), (255, 70), (29, 70), (30, 30), (90, 90)] {
            assert_eq!(valid_volume(stored), want);
        }
    }

    #[test]
    fn ticks_only_while_waiting() {
        let mut t = Ticker::default();
        let at: Vec<u64> = (0..10_000)
            .step_by(5)
            .filter(|&now| t.poll(now >= 100, now))
            .collect();
        assert_eq!(at, [3_100, 6_100, 9_100]);
        assert!(!t.poll(false, 20_000));
        assert!(!t.poll(true, 20_001));
    }
}

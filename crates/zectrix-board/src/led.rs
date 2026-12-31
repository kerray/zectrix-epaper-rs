//! What the LED shows while the device is awake. Recording has its own fast blink
//! (`zectrix_voice::recorder`).

/// What the device is waiting for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Signal {
    /// Awake: steadily on.
    Awake,
    /// Looking for Wi-Fi: slow, even blinking.
    Joining,
    /// A question is on its way or being answered: two short flashes and a pause.
    Waiting,
}

impl Signal {
    /// The inverse of `self as u8`; anything unknown is [`Signal::Awake`].
    pub fn from_u8(v: u8) -> Self {
        match v {
            v if v == Self::Joining as u8 => Self::Joining,
            v if v == Self::Waiting as u8 => Self::Waiting,
            _ => Self::Awake,
        }
    }

    /// Whether the LED is lit at `ms`.
    pub fn lit(self, ms: u64) -> bool {
        match self {
            Self::Awake => true,
            Self::Joining => ms % 1_000 < 500,
            Self::Waiting => matches!(ms % 1_200, 0..100 | 250..350),
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    /// How often the LED goes on within 6 s, and for how many ms in all.
    fn count(s: Signal) -> (usize, usize) {
        let lit: Vec<bool> = (0..6_000).map(|t| s.lit(t)).collect();
        let rises = (0..lit.len())
            .filter(|&i| lit[i] && !lit[(i + lit.len() - 1) % lit.len()])
            .count();
        (rises, lit.iter().filter(|&&l| l).count())
    }

    #[test]
    fn the_signals_differ() {
        assert_eq!(count(Signal::Awake), (0, 6_000));
        assert_eq!(count(Signal::Joining), (6, 3_000));
        assert_eq!(count(Signal::Waiting), (10, 1_000));
    }

    #[test]
    fn survives_the_atomic() {
        for s in [Signal::Awake, Signal::Joining, Signal::Waiting] {
            assert_eq!(Signal::from_u8(s as u8), s);
        }
        assert_eq!(Signal::from_u8(200), Signal::Awake);
    }
}

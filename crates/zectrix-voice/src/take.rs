//! One recording in a buffer of raw stereo frames.

use zectrix_board::audio::{FRAME_BYTES, SAMPLE_RATE, SlotLevels, slots};

/// Longest recording: 30 s (1.92 MB of frames, 1.28 MB of base64).
pub const MAX_FRAMES: usize = 30 * SAMPLE_RATE as usize;
/// Shorter recordings (0.5 s after the start beep) are taken as a cancelled press.
pub const MIN_FRAMES: usize = SAMPLE_RATE as usize / 2;

/// A recording in progress. The frames go to a buffer the caller owns, slot 0 in the low
/// half of each word.
#[derive(Clone, Debug)]
pub struct Take {
    skip: u32,
    len: usize,
    levels: SlotLevels,
}

impl Take {
    /// Start a recording that drops its first `skip` frames (the start beep).
    pub fn new(skip: u32) -> Self {
        Self {
            skip,
            len: 0,
            levels: SlotLevels::default(),
        }
    }

    /// Add a received frame.
    pub fn push(&mut self, buf: &mut [u32], bytes: [u8; FRAME_BYTES]) {
        if self.skip > 0 {
            self.skip -= 1;
        } else if self.len < buf.len().min(MAX_FRAMES) {
            let (a, b) = slots(bytes);
            self.levels.add(a, b);
            buf[self.len] = u32::from_le_bytes(bytes);
            self.len += 1;
        }
    }

    /// Recorded frames so far.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The time limit or the end of `buf` was reached.
    pub fn is_full(&self, buf: &[u32]) -> bool {
        self.len >= buf.len().min(MAX_FRAMES)
    }

    pub fn levels(&self) -> SlotLevels {
        self.levels
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zectrix_board::audio::frame;

    #[test]
    fn drops_the_beep_and_finds_the_mic() {
        let mut buf = [0u32; 8];
        let mut t = Take::new(3);
        // The beep is loud in slot 1; it must not decide the slot.
        for _ in 0..3 {
            t.push(&mut buf, frame(5, 20_000));
        }
        assert!(t.is_empty());
        t.push(&mut buf, frame(-300, 1));
        t.push(&mut buf, frame(200, 0));
        assert_eq!((t.len(), t.levels().mic_slot()), (2, 0));
        assert_eq!(buf[0].to_le_bytes(), frame(-300, 1));
    }

    #[test]
    fn stops_when_full() {
        let mut buf = [0u32; 4];
        let mut t = Take::new(0);
        for i in 0..6 {
            assert_eq!(t.is_full(&buf), i >= 4);
            t.push(&mut buf, frame(i, 0));
        }
        assert_eq!(t.len(), 4);
        assert_eq!(buf[3].to_le_bytes(), frame(3, 0));
    }

    #[test]
    fn limits_match_the_server() {
        // The server takes at most 32 s: 1,365,336 characters.
        assert!((MAX_FRAMES * 2).div_ceil(3) * 4 <= 1_365_336);
    }
}

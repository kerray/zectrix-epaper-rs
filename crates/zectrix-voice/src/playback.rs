//! Playing a spoken answer (raw mono PCM16 LE at 16 kHz) while it is still arriving.

use zectrix_board::audio::SAMPLE_RATE;

/// Received before playback starts, and again after it ran dry: 0.5 s.
pub const CUSHION_BYTES: usize = SAMPLE_RATE as usize;
/// Fade-in after a gap, 4 ms, so that it does not click.
const FADE: i32 = SAMPLE_RATE as i32 / 250;

/// Reads the samples out of the growing buffer. When the data runs dry the sound fades out,
/// and goes on where it stopped once there is a cushion again.
#[derive(Clone, Debug)]
pub struct Playback {
    pos: usize,
    /// Collecting a cushion.
    waiting: bool,
    last: i16,
    fade: i32,
    gaps: u32,
}

impl Default for Playback {
    fn default() -> Self {
        Self::new()
    }
}

impl Playback {
    pub const fn new() -> Self {
        Self {
            pos: 0,
            waiting: true,
            last: 0,
            fade: 0,
            gaps: 0,
        }
    }

    /// The next sample. `pcm` is what has arrived so far, `complete` says that no more will
    /// come. `None` at the end of a complete answer.
    pub fn next(&mut self, pcm: &[u8], complete: bool) -> Option<i16> {
        let rest = pcm.get(self.pos..).unwrap_or(&[]);
        let Some(&[a, b]) = rest.first_chunk::<2>() else {
            if complete {
                return None;
            }
            if !self.waiting {
                self.waiting = true;
                self.gaps += 1;
            }
            return Some(self.fade_out());
        };
        if self.waiting {
            if !complete && rest.len() < CUSHION_BYTES {
                return Some(self.fade_out());
            }
            self.waiting = false;
            self.fade = 0;
        }
        self.pos += 2;
        self.last = i16::from_le_bytes([a, b]);
        if self.fade < FADE {
            self.fade += 1;
            self.last = (i32::from(self.last) * self.fade / FADE) as i16;
        }
        Some(self.last)
    }

    fn fade_out(&mut self) -> i16 {
        self.last = (i32::from(self.last) * 15 / 16) as i16;
        self.last
    }

    /// Bytes played.
    pub fn position(&self) -> usize {
        self.pos
    }

    /// How often the data ran dry.
    pub fn gaps(&self) -> u32 {
        self.gaps
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(samples: usize, value: i16) -> Vec<u8> {
        (0..samples).flat_map(|_| value.to_le_bytes()).collect()
    }

    #[test]
    fn plays_a_short_complete_answer_to_the_end() {
        let data: Vec<u8> = (0..200i16).flat_map(|i| (i * 100).to_le_bytes()).collect();
        let mut p = Playback::new();
        let out: Vec<i16> = core::iter::from_fn(|| p.next(&data, true)).collect();
        assert_eq!(out.len(), 200);
        assert_eq!(out[0], 0);
        // Unchanged after the fade-in.
        assert_eq!(out[64..], (64..200).map(|i| i * 100).collect::<Vec<i16>>());
        assert_eq!((p.position(), p.gaps()), (400, 0));
        assert_eq!(p.next(&data, true), None);
    }

    #[test]
    fn waits_for_the_cushion_first() {
        let data = pcm(CUSHION_BYTES / 2, 5_000);
        let mut p = Playback::new();
        for _ in 0..100 {
            assert_eq!(p.next(&data[..CUSHION_BYTES - 2], false), Some(0));
        }
        assert_eq!((p.position(), p.gaps()), (0, 0));
        assert!(p.next(&data, false).is_some());
        assert_eq!(p.position(), 2);
    }

    #[test]
    fn a_gap_fades_out_and_resumes_in_place() {
        let data = pcm(CUSHION_BYTES, 8_000);
        let first = CUSHION_BYTES;
        let mut p = Playback::new();
        let mut out = Vec::new();
        for _ in 0..first / 2 + 500 {
            out.push(p.next(&data[..first], false).unwrap());
        }
        assert_eq!((p.position(), p.gaps()), (first, 1));
        assert_eq!(*out.last().unwrap(), 0);
        // Half a cushion is not enough yet.
        assert_eq!(p.next(&data[..first + first / 2], false), Some(0));
        assert_eq!(p.position(), first);
        while let Some(s) = p.next(&data, true) {
            out.push(s);
        }
        assert_eq!((p.position(), p.gaps()), (data.len(), 1));
        // Never a jump that clicks (the start of the answer included).
        assert!(out.windows(2).all(|w| (w[0] - w[1]).abs() <= 500));
    }

    #[test]
    fn a_cut_answer_ends_and_half_a_sample_is_dropped() {
        let data = pcm(10, 1);
        let mut p = Playback::new();
        assert_eq!(p.next(&data[..5], false), Some(0));
        assert_eq!(core::iter::from_fn(|| p.next(&data[..5], true)).count(), 2);
        assert_eq!(Playback::new().next(&[], true), None);
    }
}

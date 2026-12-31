//! A recording as the body of the `/voice` request: standard base64 with padding, one line,
//! of mono PCM16 LE at 16 kHz.

use zectrix_board::audio::slots;
use zectrix_net::exchange::RequestBody;

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Three samples are 6 bytes, the smallest whole number of base64 groups: 8 characters.
const SAMPLES: usize = 3;
const CHARS: usize = 8;

/// Encodes one slot of `frames` while it is read.
#[derive(Clone, Debug)]
pub struct Base64Pcm<'a> {
    frames: &'a [u32],
    slot: usize,
    pos: usize,
}

impl<'a> Base64Pcm<'a> {
    pub fn new(frames: &'a [u32], slot: usize) -> Self {
        Self {
            frames,
            slot,
            pos: 0,
        }
    }
}

impl RequestBody for Base64Pcm<'_> {
    fn total_len(&self) -> usize {
        (self.frames.len() * 2).div_ceil(3) * 4
    }

    /// `buf` must hold at least 8 bytes.
    fn fill(&mut self, buf: &mut [u8]) -> usize {
        debug_assert!(buf.len() >= CHARS);
        let mut out = 0;
        for dst in buf.chunks_exact_mut(CHARS) {
            let rest = &self.frames[self.pos..];
            let n = rest.len().min(SAMPLES);
            if n == 0 {
                break;
            }
            let mut pcm = [0u8; SAMPLES * 2];
            for (sample, raw) in pcm.chunks_exact_mut(2).zip(&rest[..n]) {
                let (a, b) = slots(raw.to_le_bytes());
                sample.copy_from_slice(&if self.slot == 0 { a } else { b }.to_le_bytes());
            }
            self.pos += n;
            // Only the last group is short, so padding can only end the text.
            for (group, chars) in pcm[..n * 2].chunks(3).zip(dst.chunks_exact_mut(4)) {
                encode_group(group, chars);
                out += 4;
            }
        }
        out
    }
}

/// 1 to 3 bytes to 4 characters.
fn encode_group(bytes: &[u8], out: &mut [u8]) {
    let at = |i: usize| u32::from(bytes.get(i).copied().unwrap_or(0));
    let bits = at(0) << 16 | at(1) << 8 | at(2);
    for (i, c) in out.iter_mut().enumerate() {
        *c = if i <= bytes.len() {
            ALPHABET[(bits >> (18 - 6 * i)) as usize & 63]
        } else {
            b'='
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zectrix_board::audio::frame;
    use zectrix_net::exchange::{Buffer, CHUNK, exchange};

    fn encode(bytes: &[u8]) -> String {
        let mut out = String::new();
        for g in bytes.chunks(3) {
            let mut c = [0; 4];
            encode_group(g, &mut c);
            out.push_str(core::str::from_utf8(&c).unwrap());
        }
        out
    }

    fn decode(text: &[u8]) -> Vec<u8> {
        assert_eq!(text.len() % 4, 0);
        let mut out = Vec::new();
        for (i, g) in text.chunks(4).enumerate() {
            let pad = g.iter().filter(|&&c| c == b'=').count();
            assert!(
                pad == 0 || i == text.len() / 4 - 1,
                "padding inside the text"
            );
            let bits = g.iter().fold(0u32, |acc, &c| {
                let v = ALPHABET.iter().position(|&a| a == c).unwrap_or(0);
                acc << 6 | v as u32
            });
            out.extend_from_slice(&bits.to_be_bytes()[1..4 - pad]);
        }
        out
    }

    /// `n` frames with different samples in both slots, and slot 1 as PCM bytes.
    fn recording(n: usize) -> (Vec<u32>, Vec<u8>) {
        let sample = |i: usize| (i as i16).wrapping_mul(7919);
        let frames = (0..n)
            .map(|i| u32::from_le_bytes(frame(!sample(i), sample(i))))
            .collect();
        let pcm = (0..n).flat_map(|i| sample(i).to_le_bytes()).collect();
        (frames, pcm)
    }

    fn collect(body: &mut Base64Pcm<'_>, piece: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = vec![0; piece];
        loop {
            match body.fill(&mut buf) {
                0 => break out,
                n => out.extend_from_slice(&buf[..n]),
            }
        }
    }

    #[test]
    fn rfc4648_vectors() {
        for (plain, text) in [
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(encode(plain.as_bytes()), text);
        }
        assert_eq!(encode(&[0xFB, 0xFF, 0xFE]), "+//+");
    }

    #[test]
    fn every_length_and_piece_size() {
        for n in [0, 1, 2, 3, 4, 5, 6, 7, 1000, 1001, 1002] {
            let (frames, pcm) = recording(n);
            for piece in [8, 9, 31, 1000, CHUNK] {
                let mut body = Base64Pcm::new(&frames, 1);
                let total = body.total_len();
                let text = collect(&mut body, piece);
                assert_eq!(text.len(), total, "{n} frames in {piece}");
                assert_eq!(decode(&text), pcm, "{n} frames in {piece}");
            }
        }
    }

    #[test]
    fn the_other_slot() {
        let frames = [u32::from_le_bytes(frame(0x1234, 0x5678))];
        let text = collect(&mut Base64Pcm::new(&frames, 0), 8);
        assert_eq!(decode(&text), 0x1234i16.to_le_bytes());
    }

    /// A connection that takes a few bytes at a time.
    struct Slow(Vec<u8>, &'static [u8]);

    impl embedded_io_async::ErrorType for Slow {
        type Error = embedded_io_async::ErrorKind;
    }

    impl embedded_io_async::Write for Slow {
        async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
            let n = buf.len().min(1 + self.0.len() % 1021);
            self.0.extend_from_slice(&buf[..n]);
            Ok(n)
        }

        async fn flush(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    impl embedded_io_async::Read for Slow {
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
            let n = buf.len().min(self.1.len());
            buf[..n].copy_from_slice(&self.1[..n]);
            self.1 = &self.1[n..];
            Ok(n)
        }
    }

    #[test]
    fn a_30_s_question_over_a_slow_connection() {
        let (frames, pcm) = recording(crate::MAX_FRAMES);
        let mut conn = Slow(Vec::new(), b"HTTP/1.1 200 OK\r\n\r\n");
        let mut body = Base64Pcm::new(&frames, 1);
        assert_eq!(body.total_len(), 1_280_000);
        let mut out = Buffer::new(&mut []);
        let r = exchange(&mut conn, b"HEAD", &mut body, &mut out);
        assert_eq!(embassy_futures::block_on(r).unwrap().0.status, 200);
        assert_eq!(conn.0.len(), 4 + 1_280_000);
        assert!(decode(&conn.0[4..]) == pcm);
    }
}

//! `X-Net`: how this wake's Wi-Fi join went, in one short line for the server's log
//! (docs/INTERACTIVE.md, "Device report"). It is the only diagnosis that needs no cable.

use core::fmt::Write as _;

/// Longest value [`JoinReport::header`] writes; servers may cut there.
pub const NET_MAX: usize = 60;

/// What started this run of the firmware.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wake {
    Reset,
    Timer,
    Button,
}

/// What the audio side did until the lease arrived.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recorder {
    /// No recorder thread.
    Absent,
    /// The thread only watched the button.
    Idle,
    /// Codec, amplifier and I2S were on for some of the time.
    Recorded,
}

/// The access point of the last wake, joined directly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HintUse {
    None,
    Joined,
    Failed,
}

#[derive(Clone, Copy, Debug)]
pub struct JoinReport {
    pub associate_ms: u32,
    pub dhcp_ms: u32,
    pub channel: u8,
    pub rssi: i32,
    pub hint: HintUse,
    /// Association attempts, the hinted one included.
    pub attempts: u8,
    /// IEEE 802.11 / ESP-IDF reason of the last failed attempt, 0 if it only timed out.
    pub last_reason: u16,
    /// Least free heap so far, in KiB.
    pub heap_min_kib: usize,
    pub wake: Wake,
    pub recorder: Recorder,
    /// Frames sent and received until the lease.
    pub tx: u32,
    pub rx: u32,
}

impl JoinReport {
    /// Example: `join 6120 ip 4100 ch6 -50dBm hx a3 e205 m41 wK2 f4/9`. Values too long for
    /// their place are capped, so the line always fits.
    pub fn header(&self) -> heapless::String<NET_MAX> {
        let mut s = heapless::String::new();
        let _ = write!(
            s,
            "join {} ip {} ch{} {}dBm{} a{}",
            self.associate_ms.min(99_999),
            self.dhcp_ms.min(99_999),
            self.channel.min(99),
            self.rssi.clamp(-99, 0),
            match self.hint {
                HintUse::None => "",
                HintUse::Joined => " hint",
                HintUse::Failed => " hx",
            },
            self.attempts.min(9),
        );
        if self.attempts > 1 {
            let _ = write!(s, " e{}", self.last_reason.min(999));
        }
        let _ = write!(
            s,
            " m{} w{}{} f{}/{}",
            self.heap_min_kib.min(999),
            match self.wake {
                Wake::Reset => 'R',
                Wake::Timer => 'T',
                Wake::Button => 'K',
            },
            match self.recorder {
                Recorder::Absent => 0,
                Recorder::Idle => 1,
                Recorder::Recorded => 2,
            },
            self.tx.min(99),
            self.rx.min(99),
        );
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLOW: JoinReport = JoinReport {
        associate_ms: 6_120,
        dhcp_ms: 4_100,
        channel: 6,
        rssi: -50,
        hint: HintUse::Failed,
        attempts: 3,
        last_reason: 205,
        heap_min_kib: 41,
        wake: Wake::Button,
        recorder: Recorder::Recorded,
        tx: 4,
        rx: 9,
    };

    #[test]
    fn shows_a_troubled_and_a_clean_join() {
        assert_eq!(
            SLOW.header(),
            "join 6120 ip 4100 ch6 -50dBm hx a3 e205 m41 wK2 f4/9"
        );
        let clean = JoinReport {
            associate_ms: 812,
            dhcp_ms: 100,
            hint: HintUse::Joined,
            attempts: 1,
            wake: Wake::Timer,
            recorder: Recorder::Absent,
            tx: 2,
            rx: 3,
            ..SLOW
        };
        assert_eq!(
            clean.header(),
            "join 812 ip 100 ch6 -50dBm hint a1 m41 wT0 f2/3"
        );
    }

    #[test]
    fn extreme_values_are_never_cut() {
        for hint in [HintUse::None, HintUse::Joined, HintUse::Failed] {
            let h = JoinReport {
                associate_ms: u32::MAX,
                dhcp_ms: u32::MAX,
                channel: u8::MAX,
                rssi: i32::MIN,
                hint,
                attempts: u8::MAX,
                last_reason: u16::MAX,
                heap_min_kib: usize::MAX,
                tx: u32::MAX,
                rx: u32::MAX,
                ..SLOW
            }
            .header();
            assert!(h.len() <= NET_MAX && h.ends_with(" f99/99"), "{h}");
        }
    }
}

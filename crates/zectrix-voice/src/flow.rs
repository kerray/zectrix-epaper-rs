//! The request's time limits, and what follows a failure.

use zectrix_net::exchange::Phase;

/// Tries per question, as long as nothing of the request was sent.
pub const ATTEMPTS: u32 = 3;
/// DNS, connect and TLS of one try.
pub const CONNECT_MS: u64 = 30_000;
/// The upload: 1.28 MB at most, so this needs about 15 KB/s.
pub const UPLOAD_MS: u64 = 90_000;
/// The answer, from the end of the upload. The server usually needs 9 to 12 s.
pub const ANSWER_MS: u64 = 90_000;
/// If the connection is lost while the server may still be working, the last answer is
/// asked for this long after the loss, so it is this question's and not the previous one's.
pub const SETTLE_MS: u64 = 15_000;

/// The parts of a request with their own time limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Connecting,
    Uploading,
    /// Everything was sent and acknowledged; the server works on the answer.
    Waiting,
}

impl From<Phase> for Stage {
    fn from(p: Phase) -> Self {
        match p {
            p if p.before_request() => Stage::Connecting,
            Phase::Request => Stage::Uploading,
            _ => Stage::Waiting,
        }
    }
}

/// Tells when the current stage has taken too long. Each stage gets its own time.
#[derive(Clone, Copy, Debug)]
pub struct Watchdog {
    stage: Stage,
    since: u64,
}

impl Watchdog {
    pub fn new(now: u64) -> Self {
        Self {
            stage: Stage::Connecting,
            since: now,
        }
    }

    /// Report the stage at `now` (often: a stage starts when it is first seen here).
    pub fn expired(&mut self, stage: Stage, now: u64) -> bool {
        if stage != self.stage {
            self.stage = stage;
            self.since = now;
        }
        let limit = match stage {
            Stage::Connecting => CONNECT_MS,
            Stage::Uploading => UPLOAD_MS,
            Stage::Waiting => ANSWER_MS,
        };
        now.saturating_sub(self.since) >= limit
    }
}

/// What to do after a try that brought no usable answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    /// Nothing was sent: try again.
    Retry,
    /// Nothing was sent and the tries are used up: say so.
    GiveUp,
    /// The server may have acted on the question. Never send it again; after `wait_ms`
    /// fetch the last answer, which shows how it ended.
    LastAnswer { wait_ms: u64 },
}

/// `phase`: how far the try got. `attempt` counts from 1. `timed_out`: the watchdog ended
/// it, so the server has had its time already.
pub fn after_failure(phase: Phase, attempt: u32, timed_out: bool) -> Next {
    match Stage::from(phase) {
        Stage::Connecting if attempt < ATTEMPTS => Next::Retry,
        Stage::Connecting => Next::GiveUp,
        Stage::Waiting if timed_out => Next::LastAnswer { wait_ms: 0 },
        _ => Next::LastAnswer { wait_ms: SETTLE_MS },
    }
}

/// The on-screen reason for a status other than 200 (at most 38 characters fit a line),
/// `None` for one without its own text.
pub fn status_message(status: u16) -> Option<&'static str> {
    Some(match status {
        400 => "recording not accepted (400)",
        401 => "server: key rejected (401)",
        404 => "no voice on this server (404)",
        413 => "question too long (413)",
        415 => "format not accepted (415)",
        429 => "too many questions, wait a bit (429)",
        503 => "the server could not answer (503)",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Phase; 8] = [
        Phase::Idle,
        Phase::Dns,
        Phase::Connect,
        Phase::Handshake,
        Phase::Request,
        Phase::Head,
        Phase::Body,
        Phase::Done,
    ];

    #[test]
    fn never_repeated_once_something_was_sent() {
        for phase in ALL {
            for attempt in 1..=ATTEMPTS {
                for timed_out in [false, true] {
                    let next = after_failure(phase, attempt, timed_out);
                    if phase.before_request() {
                        let last = attempt == ATTEMPTS;
                        assert_eq!(next, if last { Next::GiveUp } else { Next::Retry });
                    } else {
                        assert!(matches!(next, Next::LastAnswer { .. }), "{phase:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn waits_for_a_server_that_may_still_work() {
        assert_eq!(
            after_failure(Phase::Head, 1, false),
            Next::LastAnswer { wait_ms: SETTLE_MS }
        );
        assert_eq!(
            after_failure(Phase::Head, 1, true),
            Next::LastAnswer { wait_ms: 0 }
        );
        // The upload stalled: the end of it may have arrived just now.
        assert_eq!(
            after_failure(Phase::Request, 1, true),
            Next::LastAnswer { wait_ms: SETTLE_MS }
        );
    }

    #[test]
    fn the_answer_time_starts_after_the_upload() {
        let mut w = Watchdog::new(1_000);
        assert!(!w.expired(Stage::Connecting, 30_999));
        assert!(w.expired(Stage::Connecting, 31_000));
        assert!(!w.expired(Stage::Uploading, 31_000));
        assert!(!w.expired(Stage::Uploading, 120_999));
        assert!(!w.expired(Stage::Waiting, 121_000));
        assert!(!w.expired(Stage::Waiting, 210_999));
        assert!(w.expired(Stage::Waiting, 211_000));
    }

    #[test]
    fn messages_fit_a_line() {
        for status in 100..600 {
            if let Some(m) = status_message(status) {
                assert!(m.len() <= 38, "{m}");
                assert!(m.contains(&status.to_string()));
            }
        }
        assert_eq!(status_message(500), None);
    }
}

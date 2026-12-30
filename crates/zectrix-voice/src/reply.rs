//! The answer to a question asked with `reply=audio` (docs/VOICE_ONLY.md, "Protocol").

use zectrix_net::http::ResponseHead;

use crate::flow::Next;

/// Longest answer: 40 s of mono PCM16 at 16 kHz.
pub const MAX_ANSWER_BYTES: usize = 1_280_000;

/// How a question ended, as far as the device can tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply {
    /// An answer to play.
    Audio,
    /// The server handled the question (it may also not have understood it), but could not
    /// make speech.
    NoSpeech,
    /// Nothing was done.
    Refused,
    /// It may have been done or not.
    Unknown,
}

/// The length of the audio that a response with this head carries, `None` if it is not an
/// answer that can be played.
pub fn audio_len(head: &ResponseHead) -> Option<usize> {
    let len = head.content_length?;
    let valid = head.status == 200
        && head.octet_stream
        && (1..=MAX_ANSWER_BYTES).contains(&len)
        && len.is_multiple_of(2);
    valid.then_some(len)
}

/// What a response means, of whose body `body_len` bytes arrived.
pub fn reply(head: &ResponseHead, body_len: usize) -> Reply {
    match head.status {
        200 if audio_len(head) == Some(body_len) => Reply::Audio,
        204 => Reply::NoSpeech,
        // Not taken by the server, or (3xx) sent somewhere else, where the device does not go.
        300..=499 | 503 => Reply::Refused,
        // A damaged or cut answer, or a proxy that lost the server.
        _ => Reply::Unknown,
    }
}

/// What it means that there was no response at all.
pub fn no_reply(next: Next) -> Reply {
    match next {
        Next::Retry | Next::GiveUp => Reply::Refused,
        Next::LastAnswer { .. } => Reply::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(status: u16, len: Option<usize>, octet_stream: bool) -> ResponseHead {
        ResponseHead {
            status,
            content_length: len,
            octet_stream,
            ..ResponseHead::default()
        }
    }

    #[test]
    fn plays_only_what_the_contract_allows() {
        for (len, ok) in [
            (None, false),
            (Some(0), false),
            (Some(1), false),
            (Some(2), true),
            (Some(MAX_ANSWER_BYTES), true),
            (Some(MAX_ANSWER_BYTES + 2), false),
        ] {
            assert_eq!(audio_len(&head(200, len, true)).is_some(), ok, "{len:?}");
        }
        assert_eq!(audio_len(&head(200, Some(2), false)), None);
        assert_eq!(audio_len(&head(503, Some(2), true)), None);
    }

    #[test]
    fn every_status_has_its_sound() {
        assert_eq!(reply(&head(200, Some(100), true), 100), Reply::Audio);
        assert_eq!(reply(&head(200, Some(100), true), 98), Reply::Unknown);
        assert_eq!(reply(&head(200, None, true), 100), Reply::Unknown);
        assert_eq!(reply(&head(204, None, false), 0), Reply::NoSpeech);
        for status in [400, 401, 404, 413, 415, 429, 503] {
            let r = reply(&head(status, Some(20), false), 20);
            assert_eq!(r, Reply::Refused, "{status}");
        }
        for status in [500, 502, 504] {
            assert_eq!(reply(&head(status, None, false), 0), Reply::Unknown);
        }
    }

    #[test]
    fn unknown_once_something_was_sent() {
        assert_eq!(no_reply(Next::GiveUp), Reply::Refused);
        assert_eq!(no_reply(Next::LastAnswer { wait_ms: 0 }), Reply::Unknown);
    }
}

//! One HTTP request and its response over an open connection, whatever carries it: the
//! TLS session on the device, a mock in the tests.

use core::sync::atomic::{AtomicU8, AtomicU32, Ordering};

use embedded_io_async::{Read, Write};

use crate::http::{self, HeadError, ResponseHead};

/// The body is handed to the connection in pieces of this size (on TLS: one record each).
pub const CHUNK: usize = 4096;

/// How far the current (or last) fetch got. Global, like [`crate::counting`], so a caller
/// whose timeout cancelled a fetch can still say where it stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Phase {
    Idle = 0,
    Dns,
    Connect,
    Handshake,
    Request,
    Head,
    Body,
    Done,
}

impl Phase {
    /// The request had not been sent yet, so repeating it cannot act twice.
    pub fn before_request(self) -> bool {
        matches!(
            self,
            Phase::Idle | Phase::Dns | Phase::Connect | Phase::Handshake
        )
    }
}

static PHASE: AtomicU8 = AtomicU8::new(Phase::Idle as u8);
static SENT: AtomicU32 = AtomicU32::new(0);
static RECEIVED: AtomicU32 = AtomicU32::new(0);

/// The phase the current or last fetch reached.
pub fn phase() -> Phase {
    match PHASE.load(Ordering::Relaxed) {
        1 => Phase::Dns,
        2 => Phase::Connect,
        3 => Phase::Handshake,
        4 => Phase::Request,
        5 => Phase::Head,
        6 => Phase::Body,
        7 => Phase::Done,
        _ => Phase::Idle,
    }
}

/// Request body bytes the current or last fetch handed to the connection.
pub fn sent() -> u32 {
    SENT.load(Ordering::Relaxed)
}

/// Response bytes (head and body) the current or last fetch received.
pub fn received() -> u32 {
    RECEIVED.load(Ordering::Relaxed)
}

/// Start counting for a new fetch.
pub fn begin() {
    SENT.store(0, Ordering::Relaxed);
    RECEIVED.store(0, Ordering::Relaxed);
    enter(Phase::Dns);
}

/// Record that the fetch reached `p`.
pub fn enter(p: Phase) {
    PHASE.store(p as u8, Ordering::Relaxed);
}

fn received_more(n: usize) {
    RECEIVED.fetch_add(n as u32, Ordering::Relaxed);
}

/// A request body produced while it is sent, so it never has to exist as a whole.
pub trait RequestBody {
    /// The exact number of bytes [`fill`](Self::fill) produces in total, for
    /// `Content-Length`.
    fn total_len(&self) -> usize;

    /// Write the next bytes into `buf` ([`CHUNK`] bytes or fewer at the end) and return how
    /// many; 0 when the body is complete.
    fn fill(&mut self, buf: &mut [u8]) -> usize;
}

/// No request body.
pub struct NoBody;

impl RequestBody for NoBody {
    fn total_len(&self) -> usize {
        0
    }

    fn fill(&mut self, _: &mut [u8]) -> usize {
        0
    }
}

/// Where a response body goes. The buffer is handed out piece by piece, so an implementation
/// may let another task use the part that was filled already.
pub trait ResponseBody {
    /// The head of the response, before its body.
    fn head(&mut self, _: &ResponseHead) {}

    /// All the room that is left; empty when full.
    fn space(&mut self) -> &mut [u8];

    /// The first `n` bytes of [`space`](Self::space) are filled.
    fn filled(&mut self, n: usize);
}

/// A response body in a plain buffer.
pub struct Buffer<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl<'a> Buffer<'a> {
    pub fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, len: 0 }
    }
}

impl ResponseBody for Buffer<'_> {
    fn space(&mut self) -> &mut [u8] {
        &mut self.buf[self.len..]
    }

    fn filled(&mut self, n: usize) {
        self.len += n;
    }
}

/// Where an exchange failed. `E` is the connection's error.
#[derive(Debug, PartialEq, Eq)]
pub enum ExchangeError<E> {
    Io(E),
    /// The body source did not produce `total_len` bytes.
    Request,
    Head(HeadError),
    /// The connection closed before the response head was complete.
    Truncated,
    /// The response body is larger than the buffer.
    BodyTooLarge,
}

/// Send the finished request head `request` and `body`, then read the response into
/// `response`. Returns the response head and the length of its body.
///
/// The phase is [`Phase::Request`] from the first byte sent, and [`Phase::Head`] once a
/// request with a body was acknowledged by the peer (`flush`).
///
/// If sending the body fails, the response is still read if there is one: a server may
/// refuse a request early (wrong key, too large) and close without reading the rest.
pub async fn exchange<S: Read + Write>(
    conn: &mut S,
    request: &[u8],
    body: &mut dyn RequestBody,
    response: &mut dyn ResponseBody,
) -> Result<(ResponseHead, usize), ExchangeError<S::Error>> {
    enter(Phase::Request);
    write_all(conn, request).await?;
    let total = body.total_len();
    if total > 0
        && let Err(e) = send_body(conn, body, total).await
    {
        return match e {
            ExchangeError::Io(_) => read_response(conn, response).await.map_err(|_| e),
            e => Err(e),
        };
    }
    enter(Phase::Head);
    read_response(conn, response).await
}

async fn write_all<S: Write>(conn: &mut S, mut data: &[u8]) -> Result<(), ExchangeError<S::Error>> {
    while !data.is_empty() {
        match conn.write(data).await.map_err(ExchangeError::Io)? {
            0 => return Err(ExchangeError::Truncated),
            n => data = &data[n..],
        }
    }
    Ok(())
}

async fn send_body<S: Write>(
    conn: &mut S,
    body: &mut dyn RequestBody,
    total: usize,
) -> Result<(), ExchangeError<S::Error>> {
    let mut chunk = [0u8; CHUNK];
    let mut sent = 0;
    loop {
        let n = body.fill(&mut chunk);
        if n == 0 {
            break;
        }
        write_all(conn, &chunk[..n]).await?;
        sent += n;
        SENT.store(sent as u32, Ordering::Relaxed);
    }
    if sent != total {
        return Err(ExchangeError::Request);
    }
    conn.flush().await.map_err(ExchangeError::Io)
}

async fn read_response<S: Read>(
    conn: &mut S,
    body: &mut dyn ResponseBody,
) -> Result<(ResponseHead, usize), ExchangeError<S::Error>> {
    // Read until the end of the head; whatever follows it is the start of the body.
    let mut head_buf = [0u8; 1024];
    let mut filled = 0;
    let head_end = loop {
        if filled == head_buf.len() {
            return Err(ExchangeError::Head(HeadError::TooLarge));
        }
        let n = conn
            .read(&mut head_buf[filled..])
            .await
            .map_err(ExchangeError::Io)?;
        if n == 0 {
            return Err(ExchangeError::Truncated);
        }
        received_more(n);
        filled += n;
        if let Some(end) = http::head_len(&head_buf[..filled]) {
            break end;
        }
    };
    let head = http::parse_head(&head_buf[..head_end]).map_err(ExchangeError::Head)?;

    enter(Phase::Body);
    body.head(&head);
    let early = filled - head_end;
    let want = head.content_length;
    let space = body.space();
    if early.max(want.unwrap_or(0)) > space.len() {
        return Err(ExchangeError::BodyTooLarge);
    }
    space[..early].copy_from_slice(&head_buf[head_end..filled]);
    body.filled(early);
    let mut body_len = early;
    loop {
        if want.is_some_and(|w| body_len >= w) {
            break;
        }
        let space = body.space();
        if space.is_empty() {
            // Buffer full with no length given: anything more is too much.
            let mut probe = [0u8; 1];
            if conn.read(&mut probe).await.map_err(ExchangeError::Io)? != 0 {
                return Err(ExchangeError::BodyTooLarge);
            }
            break;
        }
        let n = conn.read(space).await.map_err(ExchangeError::Io)?;
        if n == 0 {
            break;
        }
        received_more(n);
        body.filled(n);
        body_len += n;
    }
    Ok((head, body_len))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    use embassy_futures::block_on;
    use embedded_io_async::ErrorKind;

    /// The phase and counters are global, so the tests take turns.
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Takes at most a varying number of bytes per write and hands out the response in
    /// small pieces. Fails writing after `fail_after` bytes.
    struct Mock {
        written: Vec<u8>,
        writes: usize,
        flushed_at: Option<usize>,
        fail_after: Option<usize>,
        response: Vec<u8>,
        read: usize,
        /// The phase at the first read.
        read_phase: Option<Phase>,
    }

    impl Mock {
        fn new(response: &[u8]) -> Self {
            Self {
                written: Vec::new(),
                writes: 0,
                flushed_at: None,
                fail_after: None,
                response: response.to_vec(),
                read: 0,
                read_phase: None,
            }
        }
    }

    impl embedded_io_async::ErrorType for Mock {
        type Error = ErrorKind;
    }

    impl Read for Mock {
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, ErrorKind> {
            self.read_phase.get_or_insert(phase());
            let n = buf.len().min(7).min(self.response.len() - self.read);
            buf[..n].copy_from_slice(&self.response[self.read..][..n]);
            self.read += n;
            Ok(n)
        }
    }

    impl Write for Mock {
        async fn write(&mut self, buf: &[u8]) -> Result<usize, ErrorKind> {
            if self.fail_after.is_some_and(|n| self.written.len() >= n) {
                return Err(ErrorKind::ConnectionReset);
            }
            self.writes += 1;
            let n = buf.len().min(1 + self.writes * 37 % 1461);
            self.written.extend_from_slice(&buf[..n]);
            Ok(n)
        }

        async fn flush(&mut self) -> Result<(), ErrorKind> {
            self.flushed_at = Some(self.written.len());
            Ok(())
        }
    }

    /// `len` bytes of a pattern that shows lost, repeated or reordered pieces.
    struct Pattern {
        len: usize,
        pos: usize,
        claim: usize,
    }

    fn pattern(i: usize) -> u8 {
        (i ^ (i >> 8) ^ (i >> 16)) as u8
    }

    impl RequestBody for Pattern {
        fn total_len(&self) -> usize {
            self.claim
        }

        fn fill(&mut self, buf: &mut [u8]) -> usize {
            // Not always a full buffer.
            let n = buf.len().min(4000).min(self.len - self.pos);
            for (k, b) in buf[..n].iter_mut().enumerate() {
                *b = pattern(self.pos + k);
            }
            self.pos += n;
            n
        }
    }

    /// [`super::exchange`] into a plain buffer.
    async fn exchange(
        conn: &mut Mock,
        request: &[u8],
        body: &mut dyn RequestBody,
        response: &mut [u8],
    ) -> Result<(ResponseHead, usize), ExchangeError<ErrorKind>> {
        super::exchange(conn, request, body, &mut Buffer::new(response)).await
    }

    const OK: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\nhello world";

    #[test]
    fn large_body_survives_partial_writes() {
        let _turn = TURN.lock().unwrap();
        let len = 1_280_000;
        let mut conn = Mock::new(OK);
        let mut body = Pattern {
            len,
            pos: 0,
            claim: len,
        };
        let mut out = [0u8; 32];
        begin();
        let head = b"POST /voice HTTP/1.0\r\n\r\n";
        let (resp, n) = block_on(exchange(&mut conn, head, &mut body, &mut out)).unwrap();
        assert_eq!((resp.status, &out[..n]), (200, &b"hello world"[..]));
        assert_eq!(conn.written.len(), head.len() + len);
        assert!(conn.written.starts_with(head));
        assert!(
            conn.written[head.len()..]
                .iter()
                .enumerate()
                .all(|(i, &b)| b == pattern(i))
        );
        // Flushed once everything was written, and only then waiting for the answer.
        assert_eq!(conn.flushed_at, Some(head.len() + len));
        assert_eq!(conn.read_phase, Some(Phase::Head));
        assert_eq!(sent() as usize, len);
        assert_eq!(received() as usize, OK.len());
    }

    #[test]
    fn get_sends_only_the_head() {
        let _turn = TURN.lock().unwrap();
        let mut conn = Mock::new(OK);
        let mut out = [0u8; 32];
        let r = block_on(exchange(
            &mut conn,
            b"GET / HTTP/1.0\r\n\r\n",
            &mut NoBody,
            &mut out,
        ));
        assert_eq!(r.unwrap().1, 11);
        assert_eq!(conn.written, b"GET / HTTP/1.0\r\n\r\n");
        assert_eq!(conn.flushed_at, None);
    }

    #[test]
    fn a_lost_connection_is_past_the_point_of_repeating() {
        let _turn = TURN.lock().unwrap();
        let mut body = Pattern {
            len: 50_000,
            pos: 0,
            claim: 50_000,
        };
        let mut conn = Mock::new(b"");
        conn.fail_after = Some(20_000);
        let r = block_on(exchange(&mut conn, b"POST", &mut body, &mut [0u8; 32]));
        assert_eq!(r, Err(ExchangeError::Io(ErrorKind::ConnectionReset)));
        assert_eq!(phase(), Phase::Request);
        assert!(!phase().before_request());

        // Even when the very first write fails: some of it may have left.
        let mut conn = Mock::new(b"");
        conn.fail_after = Some(0);
        begin();
        assert!(phase().before_request());
        let _ = block_on(exchange(&mut conn, b"POST", &mut NoBody, &mut [0u8; 32]));
        assert!(!phase().before_request());
    }

    #[test]
    fn an_early_refusal_is_reported() {
        let _turn = TURN.lock().unwrap();
        let mut body = Pattern {
            len: 50_000,
            pos: 0,
            claim: 50_000,
        };
        let mut conn = Mock::new(b"HTTP/1.1 413 Too Large\r\nContent-Length: 2\r\n\r\n{}");
        conn.fail_after = Some(20_000);
        let (head, _) = block_on(exchange(&mut conn, b"POST", &mut body, &mut [0u8; 32])).unwrap();
        assert_eq!(head.status, 413);
    }

    #[test]
    fn a_body_arrives_piece_by_piece_after_its_head() {
        let _turn = TURN.lock().unwrap();
        #[derive(Default)]
        struct Steps {
            status: u16,
            space: Vec<u8>,
            seen: Vec<usize>,
        }
        impl ResponseBody for Steps {
            fn head(&mut self, head: &ResponseHead) {
                assert!(self.seen.is_empty());
                self.status = head.status;
                self.space = std::vec![0; head.content_length.unwrap()];
            }
            fn space(&mut self) -> &mut [u8] {
                assert_eq!(self.status, 200);
                let at = self.seen.iter().sum();
                &mut self.space[at..]
            }
            fn filled(&mut self, n: usize) {
                self.seen.push(n);
            }
        }
        let mut conn = Mock::new(OK);
        let mut out = Steps::default();
        let r = block_on(super::exchange(&mut conn, b"GET", &mut NoBody, &mut out));
        assert_eq!(r.unwrap().1, 11);
        assert_eq!(out.space, b"hello world");
        assert!(out.seen.len() > 1 && out.seen.iter().sum::<usize>() == 11);
    }

    #[test]
    fn wrong_length_and_short_answers() {
        let _turn = TURN.lock().unwrap();
        let mut body = Pattern {
            len: 10,
            pos: 0,
            claim: 11,
        };
        let mut conn = Mock::new(OK);
        let r = block_on(exchange(&mut conn, b"POST", &mut body, &mut [0u8; 32]));
        assert_eq!(r, Err(ExchangeError::Request));

        let mut conn = Mock::new(b"HTTP/1.1 200 OK\r\n");
        let r = block_on(exchange(&mut conn, b"GET", &mut NoBody, &mut [0u8; 32]));
        assert_eq!(r, Err(ExchangeError::Truncated));

        let mut conn = Mock::new(OK);
        let r = block_on(exchange(&mut conn, b"GET", &mut NoBody, &mut [0u8; 5]));
        assert_eq!(r, Err(ExchangeError::BodyTooLarge));
    }
}

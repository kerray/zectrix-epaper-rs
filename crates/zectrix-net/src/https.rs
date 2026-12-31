//! HTTPS GET or POST of one resource per connection, over mbedtls-rs and an embassy-net
//! socket.

use core::ffi::CStr;

use embassy_net::{IpAddress, Stack, dns::DnsQueryType, tcp::TcpSocket};
use embassy_time::{Duration, Instant, with_timeout};
use log::info;
use mbedtls_rs::{
    Certificate, ClientSessionConfig, Session, SessionConfig, SessionError, TlsReference, X509,
};

use crate::exchange::{self, Buffer, ExchangeError, NoBody, RequestBody, ResponseBody, enter};
use crate::http::{self, HeadError, ResponseHead};

pub use crate::exchange::{Phase, phase, received, sent};

/// Socket idle timeout. The whole fetch is bounded by the caller.
const SOCKET_TIMEOUT: Duration = Duration::from_secs(30);
/// How long DNS may take before [`Endpoint::known_ip`] is used instead.
const DNS_PATIENCE: Duration = Duration::from_secs(3);
/// Longest wait for the TLS close after the body is complete.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// What to fetch and whom to trust.
#[derive(Clone, Copy, Debug)]
pub struct Endpoint<'a> {
    /// Host name, used for DNS, SNI, certificate verification and the `Host` header.
    pub host: &'a CStr,
    pub port: u16,
    /// Path plus query, starting with `/`.
    pub path: &'a str,
    /// PEM trust anchor(s) for the server certificate, e.g. [`crate::ISRG_ROOT_X1_PEM`].
    pub ca_pem: &'a CStr,
    /// The host's address from an earlier [`Response::ip`], used when DNS does not answer.
    /// A wrong one is harmless: the certificate is still checked against `host`.
    pub known_ip: Option<IpAddress>,
}

/// A completed fetch. The body is in the caller's buffer, `body[..body_len]`. `body_len` is
/// less than `head.content_length` if the connection closed early.
#[derive(Debug)]
pub struct Response {
    pub head: ResponseHead,
    pub body_len: usize,
    /// The address that answered.
    pub ip: IpAddress,
    pub dns_ms: u32,
    pub connect_ms: u32,
    pub tls_ms: u32,
    pub total_ms: u32,
}

/// Where a fetch failed.
#[derive(Debug)]
pub enum FetchError {
    BadHost,
    Dns,
    Connect,
    /// Building the CA chain or the TLS session failed (out of memory, bad certificate).
    TlsSetup(SessionError),
    /// The TLS handshake failed: certificate not trusted, name mismatch, protocol error.
    Handshake(SessionError),
    Io(SessionError),
    /// The request head did not fit the request buffer, or the body source was short.
    Request,
    Head(HeadError),
    /// The connection closed before the response head was complete.
    Truncated,
    /// The body is larger than the buffer.
    BodyTooLarge,
}

impl From<ExchangeError<SessionError>> for FetchError {
    fn from(e: ExchangeError<SessionError>) -> Self {
        match e {
            ExchangeError::Io(e) => FetchError::Io(e),
            ExchangeError::Request => FetchError::Request,
            ExchangeError::Head(e) => FetchError::Head(e),
            ExchangeError::Truncated => FetchError::Truncated,
            ExchangeError::BodyTooLarge => FetchError::BodyTooLarge,
        }
    }
}

/// [`send`] with `GET`.
pub async fn get(
    stack: Stack<'_>,
    tls: TlsReference<'_>,
    ep: Endpoint<'_>,
    extra: &[(&str, &str)],
    body: &mut [u8],
) -> Result<Response, FetchError> {
    send(http::Method::Get, stack, tls, ep, extra, body).await
}

/// `{method} https://{host}:{port}{path}`; the response goes to `body`. The server is verified against `ep.ca_pem`.
///
/// `extra` headers are sent as is (e.g. `If-None-Match`, `Authorization`); they must not
/// contain CR or LF (see [`http::write_request`]). The whole request must fit
/// [`http::REQUEST_MAX`] bytes, or the fetch fails with [`FetchError::Request`].
pub async fn send(
    method: http::Method,
    stack: Stack<'_>,
    tls: TlsReference<'_>,
    ep: Endpoint<'_>,
    extra: &[(&str, &str)],
    body: &mut [u8],
) -> Result<Response, FetchError> {
    let mut tx = [0u8; 1024];
    let upload = Upload {
        body: &mut NoBody,
        tx: &mut tx,
        quiet: SOCKET_TIMEOUT,
    };
    let mut body = Buffer::new(body);
    send_body(method, stack, tls, ep, extra, upload, &mut body).await
}

/// A request body and what sending it needs.
pub struct Upload<'a> {
    pub body: &'a mut dyn RequestBody,
    /// The TCP send buffer. At most this much is on its way at once, so it sets the upload
    /// speed (buffer size per round trip). It may be in PSRAM.
    pub tx: &'a mut [u8],
    /// How long the server may stay silent, also while it works on the answer.
    pub quiet: Duration,
}

/// [`send`] with a request body, and the response wherever `body` puts it.
pub async fn send_body(
    method: http::Method,
    stack: Stack<'_>,
    tls: TlsReference<'_>,
    ep: Endpoint<'_>,
    extra: &[(&str, &str)],
    upload: Upload<'_>,
    body: &mut dyn ResponseBody,
) -> Result<Response, FetchError> {
    let Upload {
        body: send,
        tx,
        quiet,
    } = upload;
    let t0 = Instant::now();
    exchange::begin();
    let host = ep.host;
    let host_str = host.to_str().map_err(|_| FetchError::BadHost)?;

    let lookup = async {
        let addrs = stack.dns_query(host_str, DnsQueryType::A).await.ok()?;
        addrs.first().copied()
    };
    let ip = match ep.known_ip {
        Some(known) => with_timeout(DNS_PATIENCE, lookup)
            .await
            .ok()
            .flatten()
            .unwrap_or(known),
        None => lookup.await.ok_or(FetchError::Dns)?,
    };
    let dns_ms = t0.elapsed().as_millis() as u32;

    let mut rx = [0u8; 4096];
    let mut socket = TcpSocket::new(stack, &mut rx, tx);
    socket.set_timeout(Some(quiet));
    enter(Phase::Connect);
    socket
        .connect((ip, ep.port))
        .await
        .map_err(|_| FetchError::Connect)?;
    let connect_ms = t0.elapsed().as_millis() as u32 - dns_ms;

    let ca = Certificate::new(X509::PEM(ep.ca_pem)).map_err(|e| FetchError::TlsSetup(e.into()))?;
    let config = SessionConfig::Client(ClientSessionConfig {
        ca_chain: Some(ca),
        server_name: Some(host),
        ..ClientSessionConfig::new()
    });
    let mut session = Session::new(tls, &mut socket, &config).map_err(FetchError::TlsSetup)?;
    let t_tls = Instant::now();
    enter(Phase::Handshake);
    session.connect().await.map_err(FetchError::Handshake)?;
    let tls_ms = t_tls.elapsed().as_millis() as u32;

    let mut request: heapless::String<{ http::REQUEST_MAX }> = heapless::String::new();
    http::write_request(
        &mut request,
        method,
        host_str,
        ep.port,
        ep.path,
        send.total_len(),
        extra,
    )
    .map_err(|_| FetchError::Request)?;
    let (head, body_len) = exchange::exchange(&mut session, request.as_bytes(), send, body)
        .await
        .map_err(FetchError::from)?;
    enter(Phase::Done);
    // Best effort and bounded: the body is complete, and a peer that never answers the
    // close must not turn a finished fetch into a caller's timeout.
    let _ = with_timeout(CLOSE_TIMEOUT, session.close()).await;

    let total_ms = t0.elapsed().as_millis() as u32;
    info!(
        "https: {host_str}{} -> {} ({body_len} B) dns {dns_ms} tcp {connect_ms} tls {tls_ms} total {total_ms} ms",
        ep.path, head.status
    );
    Ok(Response {
        head,
        body_len,
        ip,
        dns_ms,
        connect_ms,
        tls_ms,
        total_ms,
    })
}

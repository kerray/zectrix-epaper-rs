//! Sending a question to the server (feature `hal`).

use embassy_futures::select::{Either, select};
use embassy_net::Stack;
use embassy_time::{Duration, Instant, Timer};
use esp_radio::wifi::WifiController;
use mbedtls_rs::TlsReference;
use zectrix_net::exchange::ResponseBody;
use zectrix_net::http::Method;
use zectrix_net::https::{self, Endpoint, FetchError, Response, Upload};
use zectrix_net::wifi;

use crate::{Base64Pcm, Next, Stage, Watchdog, after_failure};

const RECONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// The server is silent while it works on an answer; the socket must outlast the
/// watchdog's limit ([`crate::flow::ANSWER_MS`]).
const QUIET: Duration = Duration::from_millis(crate::flow::ANSWER_MS + 10_000);

/// A recorded question: one `slot` of the stereo `frames`.
#[derive(Clone, Copy)]
pub struct Question<'a> {
    pub frames: &'a [u32],
    pub slot: usize,
}

/// Why a try brought no response; `None` is a timeout.
pub type Failure = Option<FetchError>;

/// `POST` a question to `server` and wait for the response in `body`. `tx` is the TCP send
/// buffer.
///
/// Tried again only while nothing of the request was sent; see [`after_failure`].
/// `server.known_ip` is used by the first try only: the address may have moved, so later
/// ones ask DNS alone. `failed` sees every try that failed, before Wi-Fi is joined again; it
/// is also told which try it was.
#[allow(
    clippy::too_many_arguments,
    reason = "the connection, the request and the response, each in parts with their own lifetime"
)]
pub async fn ask(
    stack: Stack<'static>,
    controller: &mut WifiController<'static>,
    tls: TlsReference<'_>,
    mut server: Endpoint<'_>,
    headers: &[(&str, &str)],
    question: Question<'_>,
    tx: &mut [u8],
    body: &mut dyn ResponseBody,
    failed: &mut dyn FnMut(&WifiController<'static>, &Failure, u32),
) -> Result<Response, Next> {
    let mut attempt = 1;
    loop {
        let mut encoded = Base64Pcm::new(question.frames, question.slot);
        let upload = Upload {
            body: &mut encoded,
            tx: &mut *tx,
            quiet: QUIET,
        };
        let overdue = async {
            let mut watchdog = Watchdog::new(Instant::now().as_millis());
            while !watchdog.expired(Stage::from(https::phase()), Instant::now().as_millis()) {
                Timer::after_millis(200).await;
            }
        };
        let send = https::send_body(
            Method::Post,
            stack,
            tls,
            server,
            headers,
            upload,
            &mut *body,
        );
        let failure = match select(send, overdue).await {
            Either::First(Ok(resp)) => return Ok(resp),
            Either::First(Err(e)) => Some(e),
            Either::Second(()) => None,
        };
        let next = after_failure(https::phase(), attempt, failure.is_none());
        failed(controller, &failure, attempt);
        if next != Next::Retry {
            return Err(next);
        }
        attempt += 1;
        server.known_ip = None;
        if !wifi::reconnect(stack, controller, RECONNECT_TIMEOUT).await {
            return Err(Next::GiveUp);
        }
    }
}

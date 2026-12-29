//! Server screens: fetching screen bundles over HTTPS (docs/INTERACTIVE.md, "Protocol").
//!
//! Built only with `cfg(screen_server)` (build.rs: `SCREEN_URL` is set). [`start`] joins
//! Wi-Fi and sets up TLS; the app runs it in the background from boot, so the network is
//! usually up by the time a server screen opens. It stays up until the device sleeps.

use core::fmt::Write as _;

use embassy_executor::Spawner;
use embassy_futures::select::{Either, select};
use embassy_time::{Duration, Instant, Timer, with_timeout};
use esp_hal::peripherals::{AES, RSA, SHA, WIFI};
use esp_hal::rng::Trng;
use log::info;
use mbedtls_rs::Tls;
use mbedtls_rs::sys::hook::backend::esp::{EspAccel, EspAccelQueue, EspHooksGuard};
use static_cell::StaticCell;
use zectrix_net::http::Method;
use zectrix_net::report::{JoinReport, NET_MAX, Wake};
use zectrix_net::{counting, https, wifi};
use zectrix_screen::{Layout, view::Label};
use zectrix_voice::{Base64Pcm, Next, Stage, Watchdog, after_failure, status_message};

// Set by build.rs from the environment or `.env`.
const WIFI_SSID: &str = env!("WIFI_SSID");
const WIFI_PASSWORD: &str = env!("WIFI_PASSWORD");
const SCREEN_KEY: &str = env!("SCREEN_KEY");
const SCREEN_AUTH: &str = concat!("Bearer ", env!("SCREEN_KEY"));
const SCREEN_HOST: &core::ffi::CStr =
    match core::ffi::CStr::from_bytes_with_nul(concat!(env!("SCREEN_HOST"), "\0").as_bytes()) {
        Ok(host) => host,
        Err(_) => panic!("SCREEN_HOST contains a NUL"),
    };
const SCREEN_PORT: u16 = match u16::from_str_radix(env!("SCREEN_PORT"), 10) {
    Ok(port) => port,
    Err(_) => panic!("SCREEN_PORT is not a port number"),
};
/// `SCREEN_URL`'s path and query, then `?` or `&` before `screen=<id>`.
const SCREEN_PATH: &str = env!("SCREEN_PATH");
const SCREEN_SEP: &str = env!("SCREEN_SEP");
/// Where spoken questions go, on the same host.
const VOICE_PATH: &str = env!("VOICE_PATH");

#[cfg(screen_custom_ca)]
const SCREEN_CA_PEM: &core::ffi::CStr = match core::ffi::CStr::from_bytes_with_nul(
    concat!(include_str!(env!("SCREEN_CA_FILE")), "\0").as_bytes(),
) {
    Ok(pem) => pem,
    Err(_) => panic!("SCREEN_CA_PEM contains a NUL"),
};
#[cfg(not(screen_custom_ca))]
const SCREEN_CA_PEM: &core::ffi::CStr = zectrix_net::ISRG_ROOT_X1_PEM;

/// Longest screen id; build.rs sizes the request for it (keep in sync).
pub const SCREEN_ID_MAX: usize = zectrix_net::http::SCREEN_ID_MAX;

const WIFI_TIMEOUT: Duration = Duration::from_secs(20);
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);
/// Tries per fetch, as long as the request was not sent.
const ATTEMPTS: u32 = 3;
const RECONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// The server is silent while it works on an answer; the socket must outlast the
/// watchdog's limit (`zectrix_voice::flow::ANSWER_MS`).
const VOICE_QUIET: Duration = Duration::from_millis(zectrix_voice::flow::ANSWER_MS + 10_000);

// The access point of the last wake, kept in RTC fast memory through deep sleep
// (arbitrary after power-up: `HINT_MAGIC` tells a real one apart).
const HINT_MAGIC: u32 = 0x4e34_4831; // "N4H1"
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut S_HINT_MAGIC: u32 = 0;
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut S_HINT_CHANNEL: u32 = 0;
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut S_HINT_BSSID: [u8; 6] = [0; 6];

fn load_hint() -> Option<wifi::Hint> {
    // SAFETY: single core, read before the network tasks run.
    let (magic, channel, bssid) = unsafe { (S_HINT_MAGIC, S_HINT_CHANNEL, S_HINT_BSSID) };
    (magic == HINT_MAGIC && (1..=14).contains(&channel)).then_some(wifi::Hint {
        channel: channel as u8,
        bssid,
    })
}

fn store_hint(hint: Option<wifi::Hint>) {
    // SAFETY: as in load_hint; written once after the join.
    unsafe {
        match hint {
            Some(h) => {
                S_HINT_CHANNEL = h.channel.into();
                S_HINT_BSSID = h.bssid;
                S_HINT_MAGIC = HINT_MAGIC;
            }
            None => S_HINT_MAGIC = 0,
        }
    }
}

// The last battery reading, kept the same way. It is sent with later fetches because the
// ADC must not be touched before or during the Wi-Fi start (docs/ROADMAP.md).
const BATTERY_MAGIC: u32 = 0x4e34_4231; // "N4B1"; bump when the layout or meaning changes
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut S_BATTERY_MAGIC: u32 = 0;
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut S_BATTERY_MV: u32 = 0;

/// Digits of `X-Battery-mV` (a `u32`); build.rs sizes the request for it (keep in sync).
const BATTERY_MAX: usize = 10;

/// The last battery reading, usually the previous wake's; `None` after power-up.
fn load_battery() -> Option<u32> {
    // SAFETY: single core; only the main task calls load_battery and store_battery.
    let (magic, mv) = unsafe { (S_BATTERY_MAGIC, S_BATTERY_MV) };
    if magic != BATTERY_MAGIC {
        return None;
    }
    zectrix_board::battery::validate(mv)
}

/// Keep a battery reading for the next fetches (`None`: the ADC gave no plausible value).
pub fn store_battery(mv: Option<u32>) {
    // SAFETY: as in load_battery.
    unsafe {
        S_BATTERY_MV = mv.unwrap_or(0);
        S_BATTERY_MAGIC = BATTERY_MAGIC;
    }
}

static TRNG: StaticCell<Trng> = StaticCell::new();
static ACCEL: StaticCell<EspAccel<'static>> = StaticCell::new();
static QUEUE: StaticCell<EspAccelQueue<'static, 'static>> = StaticCell::new();

/// The peripherals networking needs, kept until the first fetch.
pub struct Parts {
    pub wifi: WIFI<'static>,
    pub sha: SHA<'static>,
    pub rsa: RSA<'static>,
    pub aes: AES<'static>,
}

/// A screen bundle in the caller's buffer.
#[derive(Clone, Debug)]
pub struct Fetched {
    pub len: usize,
    /// `X-Next-Refresh`: when the server wants this screen fetched again.
    pub next_refresh_s: Option<u32>,
    /// `X-Screen`: the id to press rows of, when the screen has any to press.
    pub screen: Option<heapless::String<SCREEN_ID_MAX>>,
}

pub struct Net {
    stack: embassy_net::Stack<'static>,
    controller: &'static mut esp_radio::wifi::WifiController<'static>,
    tls: Tls<'static>,
    _hooks: EspHooksGuard<'static>,
    /// Where the server was last reached, for when DNS does not answer.
    server_ip: Option<embassy_net::IpAddress>,
    /// For the Network screen: the link, and the last fetch's timings.
    pub link: Label,
    pub last_fetch: Label,
    /// After a failed fetch: where it stopped and the Wi-Fi state then.
    pub detail: Label,
    /// `X-Net`, sent with every fetch: how the join went, for the server's log.
    net_header: heapless::String<NET_MAX>,
}

impl Net {
    /// Fetch screen `id` into `body`. Returns the bundle length and the server's
    /// `X-Next-Refresh` (seconds), or a one-line reason.
    ///
    /// With `row`, press that row of the screen instead (a `POST`); the answer is the
    /// resulting screen. It is never repeated after a failure: it may have taken effect.
    pub async fn fetch(
        &mut self,
        id: &str,
        row: Option<usize>,
        body: &mut [u8],
    ) -> Result<Fetched, Label> {
        let mut path: heapless::String<{ zectrix_net::http::REQUEST_MAX }> =
            heapless::String::new();
        if write!(path, "{SCREEN_PATH}{SCREEN_SEP}screen={id}").is_err() || id.len() > SCREEN_ID_MAX
        {
            return Err(reason(format_args!("screen id too long")));
        }
        let method = match row {
            Some(row) => {
                if write!(path, "&row={row}").is_err() {
                    return Err(reason(format_args!("screen path too long")));
                }
                Method::Post
            }
            None => Method::Get,
        };
        let ep = https::Endpoint {
            host: SCREEN_HOST,
            port: SCREEN_PORT,
            path: &path,
            ca_pem: SCREEN_CA_PEM,
            known_ip: None, // set per attempt
        };
        let net_header = self.net_header.clone();
        let mut battery = heapless::String::new();
        let headers = headers(&net_header, &mut battery);
        let t = Instant::now();
        let rx0 = zectrix_net::counting::rx_frames();
        self.detail.clear();
        let mut attempt = 1;
        let resp = loop {
            let ep = https::Endpoint {
                known_ip: self.server_ip,
                ..ep
            };
            let result = with_timeout(
                FETCH_TIMEOUT,
                https::send(
                    method,
                    self.stack,
                    self.tls.reference(),
                    ep,
                    &headers,
                    &mut *body,
                ),
            )
            .await;
            let why = match result {
                Ok(Ok(resp)) => break resp,
                Ok(Err(e)) => reason(format_args!("fetch: {e:?}")),
                Err(_) => reason(format_args!("fetch: timeout")),
            };
            self.diagnose(t, rx0);
            // Only while nothing was sent: a press must never act twice.
            if attempt == ATTEMPTS || !https::phase().before_request() {
                return Err(why);
            }
            attempt += 1;
            self.server_ip = None; // it may have moved: ask DNS alone next time
            log::warn!("{why}; attempt {attempt}");
            if !wifi::reconnect(self.stack, self.controller, RECONNECT_TIMEOUT).await {
                return Err(why);
            }
        };
        self.detail.clear();
        self.server_ip = Some(resp.ip);
        info!(
            "screen {id}: {} {} B in {} ms",
            resp.head.status,
            resp.body_len,
            t.elapsed().as_millis()
        );
        self.last_fetch.clear();
        let _ = write!(
            self.last_fetch,
            "dns {} tcp {} tls {} all {} ms",
            resp.dns_ms, resp.connect_ms, resp.tls_ms, resp.total_ms
        );
        match resp.head.status {
            // A Back row: no screen, go back to the menu.
            204 => Ok(Fetched {
                len: 0,
                next_refresh_s: None,
                screen: None,
            }),
            200 => Ok(Fetched {
                len: resp.body_len,
                next_refresh_s: resp.head.next_refresh_s,
                screen: resp.head.screen,
            }),
            400 => Err(reason(format_args!("not on the server yet (400)"))),
            401 => Err(reason(format_args!("server: key rejected (401)"))),
            status => Err(reason(format_args!("server: HTTP {status}"))),
        }
    }
}

/// Why a question got no answer.
pub struct AskError {
    pub why: Label,
    /// The server may have acted on the question: fetch the last answer after this many
    /// milliseconds to see how it ended.
    pub last_answer_after_ms: Option<u64>,
}

impl Net {
    /// Send a recorded question (one `slot` of the stereo `frames`) and wait for the
    /// answer's screen in `body`. `tx` is the TCP send buffer.
    ///
    /// Tried again only while nothing of the request was sent; see
    /// [`zectrix_voice::after_failure`].
    pub async fn ask(
        &mut self,
        frames: &[u32],
        slot: usize,
        tx: &mut [u8],
        body: &mut [u8],
    ) -> Result<Fetched, AskError> {
        let net_header = self.net_header.clone();
        let mut battery = heapless::String::new();
        let mut headers = headers(&net_header, &mut battery);
        let _ = headers.push(("Content-Type", "text/plain"));
        let t = Instant::now();
        let rx0 = zectrix_net::counting::rx_frames();
        let mut attempt = 1;
        let resp = loop {
            let ep = https::Endpoint {
                host: SCREEN_HOST,
                port: SCREEN_PORT,
                path: VOICE_PATH,
                ca_pem: SCREEN_CA_PEM,
                known_ip: self.server_ip,
            };
            let mut question = Base64Pcm::new(frames, slot);
            let upload = https::Upload {
                body: &mut question,
                tx: &mut *tx,
                quiet: VOICE_QUIET,
            };
            let overdue = async {
                let mut watchdog = Watchdog::new(t_ms());
                while !watchdog.expired(Stage::from(https::phase()), t_ms()) {
                    Timer::after_millis(200).await;
                }
            };
            let send = https::send_body(
                Method::Post,
                self.stack,
                self.tls.reference(),
                ep,
                &headers,
                upload,
                &mut *body,
            );
            let (why, timed_out) = match select(send, overdue).await {
                Either::First(Ok(resp)) => break resp,
                Either::First(Err(e)) => (reason(format_args!("voice: {e:?}")), false),
                Either::Second(()) => (reason(format_args!("voice: timeout")), true),
            };
            self.diagnose(t, rx0);
            let last_answer_after_ms = match after_failure(https::phase(), attempt, timed_out) {
                Next::Retry => {
                    attempt += 1;
                    self.server_ip = None;
                    log::warn!("{why}; attempt {attempt}");
                    if wifi::reconnect(self.stack, self.controller, RECONNECT_TIMEOUT).await {
                        continue;
                    }
                    None
                }
                Next::GiveUp => None,
                Next::LastAnswer { wait_ms } => Some(wait_ms),
            };
            return Err(AskError {
                why,
                last_answer_after_ms,
            });
        };
        self.detail.clear();
        self.server_ip = Some(resp.ip);
        info!(
            "voice: {} frames, {} B in {} ms",
            frames.len(),
            resp.body_len,
            t.elapsed().as_millis()
        );
        self.last_fetch.clear();
        let _ = write!(
            self.last_fetch,
            "voice tcp {} tls {} all {} ms",
            resp.connect_ms, resp.tls_ms, resp.total_ms
        );
        let status = resp.head.status;
        if status != 200 {
            if status == 503 {
                let _ = self.detail.push_str("See Last answer before asking again.");
            }
            return Err(AskError {
                why: match status_message(status) {
                    Some(m) => reason(format_args!("{m}")),
                    None => reason(format_args!("server: HTTP {status}")),
                },
                last_answer_after_ms: None,
            });
        }
        // The question was answered; if the screen arrived damaged, get it again.
        if let Err(e) = Layout::parse(&body[..resp.body_len]) {
            return Err(AskError {
                why: reason(format_args!("bad screen: {e:?}")),
                last_answer_after_ms: Some(0),
            });
        }
        Ok(Fetched {
            len: resp.body_len,
            next_refresh_s: resp.head.next_refresh_s,
            screen: resp.head.screen,
        })
    }
}

impl Net {
    /// Leave the access point, before deep sleep. No networking afterwards.
    pub async fn leave(&mut self) {
        wifi::leave(self.controller).await;
    }

    /// Fill `detail` after a failure: the phase the fetch reached, response bytes, radio
    /// frames received during it, and whether the station is still associated.
    fn diagnose(&mut self, t: Instant, rx0: u32) {
        self.detail.clear();
        let frames = zectrix_net::counting::rx_frames().wrapping_sub(rx0);
        let assoc = if self.controller.is_connected() {
            "assoc"
        } else {
            "NOT assoc"
        };
        let rssi = self.controller.rssi().unwrap_or(0);
        let _ = write!(
            self.detail,
            "{:?} {}B rx{} {}s {} {}dBm",
            https::phase(),
            https::received(),
            frames,
            t.elapsed().as_secs(),
            assoc,
            rssi
        );
        log::warn!("fetch failed: {}", self.detail);
    }
}

fn t_ms() -> u64 {
    Instant::now().as_millis()
}

/// The headers of every request. Capacity: these three and `Content-Type`. build.rs checks
/// that they fit the request buffer (keep in sync).
fn headers<'a>(
    net: &'a str,
    battery: &'a mut heapless::String<BATTERY_MAX>,
) -> heapless::Vec<(&'static str, &'a str), 4> {
    let mut h = heapless::Vec::new();
    let _ = h.push(("X-Net", net));
    if let Some(mv) = load_battery() {
        let _ = write!(battery, "{mv}");
        let _ = h.push(("X-Battery-mV", battery.as_str()));
    }
    if !SCREEN_KEY.is_empty() {
        let _ = h.push(("Authorization", SCREEN_AUTH));
    }
    h
}

/// Join Wi-Fi and set up TLS. Wi-Fi can be started once per boot, so a failure is final
/// until the next wake.
pub async fn start(spawner: Spawner, parts: Parts, wake: Wake) -> Result<Net, Label> {
    let hint = load_hint();
    let link = wifi::connect(
        spawner,
        parts.wifi,
        WIFI_SSID,
        WIFI_PASSWORD,
        WIFI_TIMEOUT,
        hint,
    )
    .await
    .map_err(|e| {
        store_hint(None);
        match e {
            wifi::WifiError::Associate(sv) => match (sv.best, sv.last_reason) {
                (Some((ch, rssi, _)), Some(why)) => {
                    reason(format_args!("Wi-Fi ch{ch} {rssi}dBm: {why:?}"))
                }
                (Some((ch, rssi, _)), None) => reason(format_args!(
                    "Wi-Fi ch{ch} {rssi}dBm: no join x{}",
                    sv.attempts
                )),
                (None, _) if sv.scan_failed => reason(format_args!("Wi-Fi: scan failed")),
                (None, _) => reason(format_args!("Wi-Fi: SSID not seen ({} APs)", sv.total)),
            },
            wifi::WifiError::Dhcp(sv) => reason(format_args!(
                "Wi-Fi: no DHCP ({} dBm, link {})",
                sv.rssi.unwrap_or(0),
                sv.link_up
            )),
            e => reason(format_args!("Wi-Fi: {e:?}")),
        }
    })?;
    let heap = esp_alloc::HEAP.stats();
    let net_header = JoinReport {
        associate_ms: link.associate_ms,
        dhcp_ms: link.dhcp_ms,
        channel: link.channel,
        rssi: link.rssi.unwrap_or(0),
        hint: link.hint,
        attempts: link.attempts,
        last_reason: link.last_reason,
        heap_min_kib: heap.size.saturating_sub(heap.max_usage) / 1024,
        wake,
        recorder: crate::voice::recorder(),
        tx: counting::tx_frames(),
        rx: counting::rx_frames(),
    }
    .header();
    info!("wifi: {net_header}");
    store_hint(Some(wifi::Hint {
        channel: link.channel,
        bssid: link.bssid,
    }));
    info!(
        "wifi: {} ch{} {} dBm, assoc {} ms, dhcp {} ms",
        link.ip,
        link.channel,
        link.rssi.unwrap_or(0),
        link.associate_ms,
        link.dhcp_ms
    );
    // The running radio is the entropy source (no ADC TrngSource, see wifi::connect).
    let trng = Trng::try_new().map_err(|_| reason(format_args!("TRNG: no entropy")))?;
    let tls = Tls::new(TRNG.init(trng)).map_err(|e| reason(format_args!("TLS: {e:?}")))?;
    // Hardware SHA/RSA/AES, as on the NOTE4C (software RSA-4096 stalls TCP).
    let accel = ACCEL.init(
        EspAccel::new()
            .with_sha(parts.sha)
            .with_rsa(parts.rsa)
            .with_aes(parts.aes),
    );
    let queue = QUEUE.init(accel.start());
    // SAFETY: the queue is 'static, so it outlives every TLS session.
    let hooks = unsafe { queue.hook() };
    let mut summary = Label::new();
    let _ = write!(
        summary,
        "ch{} {} dBm, join {} ms, ip {} ms",
        link.channel,
        link.rssi.unwrap_or(0),
        link.associate_ms,
        link.dhcp_ms
    );
    Ok(Net {
        stack: link.stack,
        controller: link.controller,
        tls,
        _hooks: hooks,
        server_ip: None,
        link: summary,
        last_fetch: Label::new(),
        detail: Label::new(),
        net_header,
    })
}

fn reason(args: core::fmt::Arguments<'_>) -> Label {
    let mut l = Label::new();
    let _ = l.write_fmt(args);
    l
}

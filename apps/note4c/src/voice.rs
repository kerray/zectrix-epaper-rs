//! Voice without the panel (docs/VOICE_ONLY.md): OK held asks a question, the answer comes
//! from the speaker.
//!
//! Built only with `cfg(voice_server)` (build.rs: `VOICE_URL` is set). The audio thread is
//! `zectrix_voice::recorder`; this module decides between a question and a redraw, and moves
//! the data. Nothing here touches the panel or the frame's state.

use core::future::Future;
use core::pin::Pin;

use embassy_futures::select::{Either, select};
use embassy_futures::yield_now;
use embassy_time::{Instant, Timer};
use esp_hal::{
    gpio::{Input, Output},
    peripherals::{AES, PSRAM, RSA, SHA},
    psram::{Psram, PsramConfig, PsramMode},
    rng::Trng,
};
use esp_radio::wifi::WifiController;
use log::{error, info, warn};
use mbedtls_rs::Tls;
use mbedtls_rs::sys::hook::backend::esp::{EspAccel, EspAccelQueue, EspHooksGuard};
use static_cell::StaticCell;
use zectrix_net::report::{JoinReport, NET_MAX, Wake};
use zectrix_net::{counting, https, wifi};
use zectrix_screen::Session;
use zectrix_voice::recorder::{self, Cue, Fault, Recording};
use zectrix_voice::reply::{self, MAX_ANSWER_BYTES};
use zectrix_voice::upload::{self, Failure, Question};
use zectrix_voice::{MAX_FRAMES, MIN_FRAMES, Reply};

const VOICE_KEY: &str = env!("VOICE_KEY");
const VOICE_AUTH: &str = concat!("Bearer ", env!("VOICE_KEY"));
const SERVER: https::Endpoint<'static> = https::Endpoint {
    host: match core::ffi::CStr::from_bytes_with_nul(concat!(env!("VOICE_HOST"), "\0").as_bytes()) {
        Ok(host) => host,
        Err(_) => panic!("VOICE_HOST contains a NUL"),
    },
    port: match u16::from_str_radix(env!("VOICE_PORT"), 10) {
        Ok(port) => port,
        Err(_) => panic!("VOICE_PORT is not a port number"),
    },
    path: env!("VOICE_PATH"),
    ca_pem: crate::FRAME_CA_PEM,
    known_ip: None, // set per question
};

/// No sound lasts this long after a question: one that seems to must not keep the device awake.
const SOUND_MAX_MS: u64 = 120_000;
/// How long to listen for another question after the last sound.
const FOLLOW_UP_MS: u64 = 20_000;
const POLL_MS: u64 = 10;
/// Longest wait for the recorder to notice that OK is held. It needs 0.4 s from the wake.
const DECIDE_MS: u64 = 3_000;
/// TCP send buffer for the question. A small one would allow one segment per round trip.
const UPLOAD_TX: usize = 32 * 1024;

static TRNG: StaticCell<Trng> = StaticCell::new();
static ACCEL: StaticCell<EspAccel<'static>> = StaticCell::new();
static QUEUE: StaticCell<EspAccelQueue<'static, 'static>> = StaticCell::new();

fn now_ms() -> u64 {
    Instant::now().as_millis()
}

/// The buffers in the 8 MB PSRAM. It is not added to the heap: Wi-Fi, TLS and atomics must
/// stay in internal RAM.
pub struct Buffers {
    pub recording: &'static mut [u32],
    pub answer: &'static mut [u8],
    pub upload_tx: &'static mut [u8],
}

impl Buffers {
    /// `None` if the PSRAM does not answer.
    pub fn new(psram: PSRAM<'static>) -> Option<Self> {
        let psram = Psram::new(
            psram,
            PsramConfig {
                mode: PsramMode::OctalSpi,
                ..PsramConfig::default()
            },
        );
        let (base, size) = psram.raw_parts();
        let recording = MAX_FRAMES * size_of::<u32>();
        if size < recording + MAX_ANSWER_BYTES + UPLOAD_TX {
            error!("PSRAM {size} B: no voice");
            return None;
        }
        // SAFETY: mapped RAM that nothing else uses, handed out once (PSRAM is a singleton)
        // in three parts that do not overlap; the frames come first, so they are aligned.
        // Any contents are valid for these types.
        unsafe {
            Some(Self {
                recording: core::slice::from_raw_parts_mut(base.cast(), MAX_FRAMES),
                answer: core::slice::from_raw_parts_mut(base.add(recording), MAX_ANSWER_BYTES),
                upload_tx: core::slice::from_raw_parts_mut(
                    base.add(recording + MAX_ANSWER_BYTES),
                    UPLOAD_TX,
                ),
            })
        }
    }
}

type Joined = Result<wifi::Link, wifi::WifiError>;

/// The Wi-Fi start, which goes on while something else is waited for.
pub struct Join<'a, F> {
    future: Pin<&'a mut F>,
    running: bool,
    failed: bool,
    output: Option<Joined>,
}

impl<'a, F: Future<Output = Joined>> Join<'a, F> {
    /// The first poll starts and calibrates the radio, which must not see the audio rail
    /// switch on (docs/ROADMAP.md, "Lessons").
    pub async fn start(future: Pin<&'a mut F>) -> Self {
        let mut join = Self {
            future,
            running: true,
            failed: false,
            output: None,
        };
        // yield_now finishes on its second poll.
        if let Either::First(r) = select(join.future.as_mut(), yield_now()).await {
            join.done(r);
        }
        recorder::radio_started();
        join
    }

    fn done(&mut self, output: Joined) {
        self.running = false;
        self.failed = output.is_err();
        self.output = Some(output);
    }

    /// Wait a moment; the network tasks run meanwhile.
    async fn tick(&mut self) {
        let pause = Timer::after_millis(POLL_MS);
        if !self.running {
            pause.await;
        } else if let Either::Second(r) = select(pause, self.future.as_mut()).await {
            self.done(r);
        }
    }

    /// The result, for the frame client. Not after a [`session`].
    pub async fn finish(mut self) -> Joined {
        match self.output.take() {
            Some(output) => output,
            None => self.future.await,
        }
    }
}

/// OK woke the device: is it held for a question? If not, the recorder is off afterwards.
pub async fn asked<F: Future<Output = Joined>>(join: &mut Join<'_, F>, ok: &Input<'_>) -> bool {
    let start = now_ms();
    while ok.is_low() && !recorder::active() && now_ms() - start < DECIDE_MS {
        join.tick().await;
    }
    // Fails if a recording started just now.
    !recorder::disarm()
}

struct Net {
    link: wifi::Link,
    tls: Tls<'static>,
    _hooks: EspHooksGuard<'static>,
    header: heapless::String<NET_MAX>,
    server_ip: Option<embassy_net::IpAddress>,
}

pub type Crypto = (SHA<'static>, RSA<'static>, AES<'static>);

impl Net {
    fn new(link: wifi::Link, (sha, rsa, aes): Crypto) -> Option<Self> {
        let heap = esp_alloc::HEAP.stats();
        let header = JoinReport {
            associate_ms: link.associate_ms,
            dhcp_ms: link.dhcp_ms,
            channel: link.channel,
            rssi: link.rssi.unwrap_or(0),
            hint: link.hint,
            attempts: link.attempts,
            last_reason: link.last_reason,
            heap_min_kib: heap.size.saturating_sub(heap.max_usage) / 1024,
            wake: Wake::Button,
            recorder: recorder::recorder(),
            tx: counting::tx_frames(),
            rx: counting::rx_frames(),
        }
        .header();
        info!("wifi: {header}");
        // The running radio is the entropy source (no ADC TrngSource, see wifi::connect).
        let trng = Trng::try_new().ok()?;
        let tls = Tls::new(TRNG.init(trng))
            .inspect_err(|e| error!("TLS: {e:?}"))
            .ok()?;
        // Hardware SHA/RSA/AES, as for the frame.
        let accel = ACCEL.init(EspAccel::new().with_sha(sha).with_rsa(rsa).with_aes(aes));
        let queue = QUEUE.init(accel.start());
        // SAFETY: the queue is 'static, so it outlives every TLS session.
        let hooks = unsafe { queue.hook() };
        Some(Self {
            link,
            tls,
            _hooks: hooks,
            header,
            server_ip: None,
        })
    }

    /// Send a question. The answer plays while it arrives. `None`: OK stopped it.
    async fn ask(&mut self, rec: &Recording, tx: &mut [u8], battery: &str) -> Option<Reply> {
        let Some(mut answer) = recorder::answer() else {
            error!("no buffer for the answer");
            return Some(Reply::Refused);
        };
        // Room for all four; build.rs sizes the request for the same set.
        let mut headers: heapless::Vec<(&str, &str), 4> = heapless::Vec::new();
        let _ = headers.push(("X-Net", &self.header));
        let _ = headers.push(("Content-Type", "text/plain"));
        if !battery.is_empty() {
            let _ = headers.push(("X-Battery-mV", battery));
        }
        if !VOICE_KEY.is_empty() {
            let _ = headers.push(("Authorization", VOICE_AUTH));
        }
        let server = https::Endpoint {
            known_ip: self.server_ip,
            ..SERVER
        };
        let question = Question {
            frames: rec.frames(),
            slot: rec.slot(),
        };
        let mut failed = |wifi: &WifiController<'static>, failure: &Failure, attempt: u32| {
            warn!(
                "voice: {failure:?} in {:?}, attempt {attempt}, associated {}",
                https::phase(),
                wifi.is_connected()
            );
        };
        let ask = upload::ask(
            self.link.stack,
            self.link.controller,
            self.tls.reference(),
            server,
            &headers,
            question,
            tx,
            &mut answer,
            &mut failed,
        );
        // Pressed OK means that nobody listens to the rest.
        let stopped = async {
            while !recorder::answer_stopped() {
                Timer::after_millis(POLL_MS).await;
            }
        };
        match select(ask, stopped).await {
            Either::First(Ok(resp)) => {
                self.server_ip = Some(resp.ip);
                Some(reply::reply(&resp.head, resp.body_len))
            }
            Either::First(Err(next)) => Some(reply::no_reply(next)),
            Either::Second(()) => None,
        }
        // `answer` is dropped here: the player knows that no more will come.
    }
}

/// Questions and answers until nobody has asked for [`FOLLOW_UP_MS`]. Returns with the
/// audio path off and the access point left. `battery` is the last reading in mV, or empty.
pub async fn session<F: Future<Output = Joined>>(
    mut join: Join<'_, F>,
    crypto: Crypto,
    upload_tx: &mut [u8],
    battery: &str,
    led: &mut Output<'_>,
) {
    let mut crypto = Some(crypto);
    let mut net: Option<Net> = None;
    let mut window = Session::new(now_ms(), FOLLOW_UP_MS);
    let mut last_question = now_ms();
    loop {
        if recorder::active() {
            while recorder::recording() {
                join.tick().await;
                // Wi-Fi starts once per wake: do not let them talk to nobody.
                if join.failed {
                    recorder::cancel();
                }
            }
            match recorder::take() {
                // The recorder sounded the error, or could not make a sound at all.
                Some(Err(Fault::Stalled)) | None => {}
                Some(Err(Fault::Codec)) => blink(led).await,
                Some(Ok(_)) if join.failed => recorder::cue(Cue::Error),
                Some(Ok(rec)) if rec.frames().len() < MIN_FRAMES => {}
                Some(Ok(rec)) => {
                    while join.running {
                        join.tick().await;
                    }
                    if let Some(Ok(link)) = join.output.take_if(|r| r.is_ok())
                        && let Some(crypto) = crypto.take()
                    {
                        net = Net::new(link, crypto);
                    }
                    let reply = match &mut net {
                        Some(net) => net.ask(&rec, upload_tx, battery).await,
                        None => Some(Reply::Refused),
                    };
                    // The next question may start.
                    drop(rec);
                    info!("voice: {reply:?}");
                    match reply {
                        None | Some(Reply::Audio) => {}
                        Some(Reply::NoSpeech) => recorder::cue(Cue::NoSpeech),
                        Some(Reply::Refused) => recorder::cue(Cue::Error),
                        Some(Reply::Unknown) => recorder::cue(Cue::Unknown),
                    }
                }
            }
            last_question = now_ms();
            window.touch(last_question);
        }
        let quiet = recorder::quiet() || now_ms() - last_question > SOUND_MAX_MS;
        if !quiet {
            window.touch(now_ms());
        }
        // Without Wi-Fi another question cannot be answered in this wake. A question started
        // at the last moment wins over the sleep.
        let over = window.should_sleep(now_ms()) || (join.failed && quiet);
        if over && recorder::disarm() {
            break;
        }
        join.tick().await;
    }
    recorder::shut_down().await;
    if let Some(net) = &mut net {
        wifi::leave(net.link.controller).await;
    } else if let Some(Ok(link)) = &mut join.output {
        wifi::leave(link.controller).await;
    }
}

/// The codec does not answer, so there is no sound to say it.
async fn blink(led: &mut Output<'_>) {
    for _ in 0..10 {
        led.toggle();
        Timer::after_millis(100).await;
    }
    led.set_low(); // on
}

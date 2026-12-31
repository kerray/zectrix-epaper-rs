//! Push-to-talk: the audio thread (feature `hal`; docs/INTERACTIVE.md, "Push-to-talk").
//!
//! The recorder is its own thread, above the main task and below Wi-Fi: a panel refresh
//! (~0.8 s), a TLS handshake or a fetch in the main task blocks for longer than the 128 ms
//! the audio DMA rings hold. It watches the OK button itself, so a held OK starts a
//! recording at once whatever the main task is doing:
//!
//! 1. OK held 0.4 s: audio rail, codec and I2S on, start beep, LED blinks. Frames after the
//!    beep go to PSRAM.
//! 2. OK released (or 30 s, or [`cancel`]): the recording is handed to the main task, which
//!    uploads it while the end beep still plays.
//! 3. Amplifier, codec and rail off again.
//!
//! [`STATE`] says who owns the recording buffer. It is the recorder's while `RECORDING`
//! and the main task's while `DONE`; no recording starts until the main task is through
//! with the last one, and then there is no beep either.
//!
//! With [`start_conversation`] (docs/VOICE_ONLY.md) the audio path stays on after the first
//! question, until [`disarm`]: the thread also plays the spoken [`answer`] while it arrives,
//! the main task's [`cue`]s and a waiting tick, and reads Up and Down for the volume. The
//! main task only moves data, so it may block for as long as TLS needs.

use core::cell::Cell;
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};

use critical_section::Mutex;
use embassy_time::Timer;
use es8311::{Config as CodecConfig, Es8311, MicGain};
use esp_hal::{
    dma::{DmaRxStreamBuf, DmaTxStreamBuf},
    dma_rx_stream_buffer, dma_tx_stream_buffer,
    gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull},
    i2c::master::{Config as I2cConfig, I2c},
    peripherals::{
        DMA_CH0, GPIO0, GPIO3, GPIO14, GPIO15, GPIO16, GPIO18, GPIO38, GPIO39, GPIO42, GPIO45,
        GPIO46, GPIO47, GPIO48, I2C0, I2S0,
    },
    time::{Duration, Instant, Rate},
};
use esp_rtos::CurrentThreadHandle;
use log::{error, info, warn};
use static_cell::StaticCell;
use zectrix_board::audio::{
    DMA_BYTES, DMA_CHUNK, FRAME_BYTES, Playout, SAMPLE_RATE, TX_LATENCY_FRAMES, Tone, beeps, frame,
};
use zectrix_board::audio_hal::{self, I2sParts, Streams};
use zectrix_board::pins;
use zectrix_board::power::{self, AudioPower};
use zectrix_net::exchange::ResponseBody;
use zectrix_net::http::ResponseHead;
use zectrix_net::report::Recorder as Activity;
use zectrix_screen::{Button, ButtonConfig, Buttons, Event};

use crate::Take;
use crate::playback::Playback;
use crate::reply::audio_len;
use crate::talk::{DEFAULT_VOLUME, Situation, Talk, Ticker, step_volume, valid_volume};

/// Not listening to OK (before [`start`], in the NOTE4's lab, on the way to sleep).
const OFF: u8 = 0;
/// OK held starts a recording.
const ARMED: u8 = 1;
const RECORDING: u8 = 2;
/// A finished recording waits for, or is used by, the main task.
const DONE: u8 = 3;

static STATE: AtomicU8 = AtomicU8::new(OFF);
static CANCEL: AtomicBool = AtomicBool::new(false);
/// The audio rail is on (also while the end beep plays, after `RECORDING`).
static POWERED: AtomicBool = AtomicBool::new(false);
/// The thread exists; the audio rail was on at least once. For the join report.
static STARTED: AtomicBool = AtomicBool::new(false);
static USED: AtomicBool = AtomicBool::new(false);
/// The radio is calibrated (or will not be started now), see [`radio_started`].
static RADIO_STARTED: AtomicBool = AtomicBool::new(false);
static RESULT: Mutex<Cell<Outcome>> = Mutex::new(Cell::new(Err(Fault::Codec)));
static CONTEXT: StaticCell<Recorder> = StaticCell::new();

static VOLUME: AtomicU8 = AtomicU8::new(DEFAULT_VOLUME);
/// The [`Cue`] to play next, 0 for none.
static CUE: AtomicU8 = AtomicU8::new(0);
/// Something still comes out of the speaker.
static SOUNDING: AtomicBool = AtomicBool::new(false);
/// The thread plays the answer. Set when the answer starts to arrive, cleared by the thread
/// at the end or when OK stops it. While it is set, the thread reads the first [`ARRIVED`]
/// bytes of the answer buffer.
static PLAYING: AtomicBool = AtomicBool::new(false);
/// This answer was [`PLAYING`] at some time.
static PLAYED: AtomicBool = AtomicBool::new(false);
static ARRIVED: AtomicUsize = AtomicUsize::new(0);
/// No more bytes of the answer will arrive.
static COMPLETE: AtomicBool = AtomicBool::new(false);

/// Recorded frames and the microphone's slot.
type Outcome = Result<(usize, usize), Fault>;

/// Why a recording failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// The codec did not answer.
    Codec,
    /// The audio stream stopped, so speech is missing.
    Stalled,
}

impl Fault {
    pub fn message(self) -> &'static str {
        match self {
            Fault::Codec => "microphone does not answer",
            Fault::Stalled => "recording was interrupted, ask again",
        }
    }
}

/// Above the main task (0) and below everything of Wi-Fi: esp-rtos runs the driver's timers
/// at 2 (its default), the driver itself runs at 29. At 2 the recorder would share time
/// slices of 10 ms with the timers.
const PRIORITY: u32 = 1;
/// Interrupts also run on the current thread's stack.
const STACK_BYTES: usize = 8 * 1024;
/// Button sampling while nothing is recorded.
const IDLE_POLL: Duration = Duration::from_millis(10);
/// Ring service while audio runs; a ring holds 128 ms.
const AUDIO_POLL: Duration = Duration::from_millis(5);
/// The codec rail needs a moment before the first I2C transfer.
const RAIL_SETTLE: Duration = Duration::from_millis(20);
/// No microphone data for this long: a ring ran over (or dry) and the stream stopped.
const STALL: Duration = Duration::from_millis(250);
/// The same while a question is recorded: go on quickly, because speech is being lost. The
/// microphone's data comes in pieces of 16 ms at most.
const GAP: Duration = Duration::from_millis(60);
/// So many gaps in one recording mean that the audio path does not work.
const MAX_GAPS: u32 = 20;
/// Longest wait for the radio's calibration before the audio rail goes on.
const RADIO_WAIT: Duration = Duration::from_millis(1_000);
/// Longest wait for the end beep to leave the speaker.
const TAIL: Duration = Duration::from_millis(1_500);
/// As in `apps/audio`, where it was tried on the NOTE4, like [`DEFAULT_VOLUME`].
const MIC_GAIN: MicGain = MicGain::Db36;
/// The LED is on while the device is awake, so recording blinks it.
const BLINK_MS: u64 = 125;

/// The peripherals of the audio path. Built into drivers for each recording and released
/// after it, so nothing drives the codec while its rail is off.
pub struct Parts {
    pub i2c: I2C0<'static>,
    pub sda: GPIO47<'static>,
    pub scl: GPIO48<'static>,
    pub i2s: I2S0<'static>,
    pub dma: DMA_CH0<'static>,
    pub mclk: GPIO14<'static>,
    pub bclk: GPIO15<'static>,
    pub ws: GPIO38<'static>,
    pub dout: GPIO45<'static>,
    pub din: GPIO16<'static>,
    pub rail: GPIO42<'static>,
    pub amp: GPIO46<'static>,
}

struct Recorder {
    parts: Parts,
    rings: Option<(DmaRxStreamBuf, DmaTxStreamBuf)>,
    /// The recording buffer. Only touched here while `RECORDING`.
    buffer: *mut [u32],
    /// OK is also read by the main task, and the LED also set by it at sleep. Both are
    /// plain register accesses.
    pin: Input<'static>,
    led: Output<'static>,
    buttons: Buttons,
    talkback: Option<Talkback>,
}

/// Buttons that only a conversation reads here.
struct Talkback {
    up: Input<'static>,
    down: Input<'static>,
}

/// A sound the main task asks for in a conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Cue {
    /// Nothing was done.
    Error = 1,
    /// It may have been done or not.
    Unknown,
    /// Handled, but there is no speech. It says nothing about whether something was done.
    NoSpeech,
}

/// Where the recording buffer is, for [`take`].
static BUFFER: Mutex<Cell<(usize, usize)>> = Mutex::new(Cell::new((0, 0)));
/// Where the answer buffer is.
static ANSWER: Mutex<Cell<(usize, usize)>> = Mutex::new(Cell::new((0, 0)));

/// Start the recorder. Call once, after `esp_rtos::start`. With `woke_by_ok`, an OK that is
/// still down counts as held since the chip woke; otherwise it must be released first.
pub fn start(parts: Parts, buffer: &'static mut [u32], woke_by_ok: bool) {
    spawn(parts, buffer, woke_by_ok, None);
}

/// Like [`start`], for a device that answers with speech: `answer` is where answers go.
/// Up and Down change the volume, which starts at `volume` percent.
pub fn start_conversation(
    parts: Parts,
    buffer: &'static mut [u32],
    woke_by_ok: bool,
    (up, down): (GPIO39<'static>, GPIO18<'static>),
    answer: &'static mut [u8],
    volume: u8,
) {
    VOLUME.store(valid_volume(volume), Ordering::Release);
    critical_section::with(|cs| {
        ANSWER
            .borrow(cs)
            .set((answer.as_mut_ptr() as usize, answer.len()));
    });
    let pull_up = InputConfig::default().with_pull(Pull::Up);
    let talkback = Talkback {
        up: Input::new(up, pull_up),
        down: Input::new(down, pull_up),
    };
    spawn(parts, buffer, woke_by_ok, Some(talkback));
}

fn spawn(parts: Parts, buffer: &'static mut [u32], woke_by_ok: bool, talkback: Option<Talkback>) {
    // SAFETY: see `Recorder::pin`; the main task drives the LED only at start and at sleep.
    let (pin, led) = unsafe { (GPIO0::steal(), GPIO3::steal()) };
    let pin = Input::new(pin, InputConfig::default().with_pull(Pull::Up));
    let mut buttons = Buttons::new(ButtonConfig::default());
    if pin.is_low() {
        if woke_by_ok {
            buttons.input(Button::Ok, true, 0);
        } else {
            buttons.ignore_until_release(Button::Ok, now_ms());
        }
    }
    critical_section::with(|cs| {
        BUFFER
            .borrow(cs)
            .set((buffer.as_mut_ptr() as usize, buffer.len()));
    });
    let context = CONTEXT.init(Recorder {
        parts,
        rings: Some((
            dma_rx_stream_buffer!(DMA_BYTES, DMA_CHUNK),
            dma_tx_stream_buffer!(DMA_BYTES, DMA_CHUNK),
        )),
        buffer,
        pin,
        led: Output::new(led, Level::Low, OutputConfig::default()), // on
        buttons,
        talkback,
    });
    STATE.store(ARMED, Ordering::Release);
    STARTED.store(true, Ordering::Release);
    // SAFETY: the context is 'static and used by this one thread only. Everything in it may
    // move to another thread: owned peripherals, DMA rings and a pointer to a buffer whose
    // owner STATE names.
    unsafe {
        esp_radio_rtos_driver::task_create(
            "recorder",
            run,
            core::ptr::from_mut(context).cast(),
            PRIORITY,
            Some(0),
            STACK_BYTES,
        );
    }
}

/// Call once the radio has started, or when it is not started early. Its calibration must not
/// see the audio rail and the amplifier switch on (compare the ADC in docs/ROADMAP.md,
/// "Lessons"), so a recording started by the OK that woke the device waits for this. Nothing
/// is lost: the start beep comes after it.
pub fn radio_started() {
    RADIO_STARTED.store(true, Ordering::Release);
}

/// What the recorder did so far, for the join report.
pub fn recorder() -> Activity {
    match (
        STARTED.load(Ordering::Acquire),
        USED.load(Ordering::Acquire),
    ) {
        (_, true) => Activity::Recorded,
        (true, false) => Activity::Idle,
        (false, false) => Activity::Absent,
    }
}

/// OK is held for a question, or a recorded one waits for the main task.
pub fn active() -> bool {
    matches!(STATE.load(Ordering::Acquire), RECORDING | DONE)
}

pub fn recording() -> bool {
    STATE.load(Ordering::Acquire) == RECORDING
}

/// An answer plays, or is about to.
pub fn playing() -> bool {
    PLAYING.load(Ordering::Acquire)
}

/// End the recording and throw it away.
pub fn cancel() {
    CANCEL.store(true, Ordering::Release);
}

/// Stop listening to OK. False if a recording is running or waiting: deal with it first.
pub fn disarm() -> bool {
    STATE
        .compare_exchange(ARMED, OFF, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
        || STATE.load(Ordering::Acquire) == OFF
}

/// Listen to OK again after [`disarm`].
pub fn arm() {
    let _ = STATE.compare_exchange(OFF, ARMED, Ordering::AcqRel, Ordering::Acquire);
}

/// Before deep sleep or power-off: stop listening, end anything that runs, and return only
/// when amplifier, codec and audio rail are off.
pub async fn shut_down() {
    for _ in 0..300 {
        if !disarm() {
            cancel();
            drop(take());
        } else if !POWERED.load(Ordering::Acquire) {
            return;
        }
        Timer::after_millis(10).await;
    }
    error!("the recorder does not stop, cutting the audio rail");
    power::audio_off_after_panic();
}

/// The volume now, in percent; keep it for the next [`start_conversation`].
pub fn volume() -> u8 {
    VOLUME.load(Ordering::Acquire)
}

/// Play `cue` after what plays now. Pressing OK to stop an answer also drops it.
pub fn cue(cue: Cue) {
    CUE.store(cue as u8, Ordering::Release);
}

/// Nothing plays or is about to. Also true when the audio path is off.
pub fn quiet() -> bool {
    !POWERED.load(Ordering::Acquire)
        || !(PLAYING.load(Ordering::Acquire)
            || CUE.load(Ordering::Acquire) != 0
            || SOUNDING.load(Ordering::Acquire))
}

/// OK stopped the answer that is arriving, so the rest is not needed.
pub fn answer_stopped() -> bool {
    PLAYED.load(Ordering::Acquire) && !PLAYING.load(Ordering::Acquire)
}

/// Receives an answer into the answer buffer. If its head says that it can be played,
/// playback starts while the body is still arriving. Drop it when no more will come.
pub struct Answer {
    base: *mut u8,
    /// All of the buffer, or the length of the audio.
    room: usize,
    len: usize,
    playable: bool,
}

/// `None` while an answer still plays (never during a question), or without a buffer.
pub fn answer() -> Option<Answer> {
    let (at, room) = critical_section::with(|cs| ANSWER.borrow(cs).get());
    if room == 0 || PLAYING.load(Ordering::Acquire) {
        return None;
    }
    PLAYED.store(false, Ordering::Release);
    Some(Answer {
        base: at as *mut u8,
        room,
        len: 0,
        playable: false,
    })
}

impl ResponseBody for Answer {
    fn head(&mut self, head: &ResponseHead) {
        if let Some(len) = audio_len(head).filter(|&len| len <= self.room) {
            self.room = len;
            self.playable = true;
            ARRIVED.store(0, Ordering::Release);
            COMPLETE.store(false, Ordering::Release);
            PLAYING.store(true, Ordering::Release);
            PLAYED.store(true, Ordering::Release);
        }
    }

    fn space(&mut self) -> &mut [u8] {
        // SAFETY: `start_conversation` got this buffer for good. Only the one `Answer` of
        // this question writes to it, and the audio thread only reads the `len` bytes before
        // this part (ARRIVED), so nothing else refers to it.
        unsafe { core::slice::from_raw_parts_mut(self.base.add(self.len), self.room - self.len) }
    }

    fn filled(&mut self, n: usize) {
        self.len += n;
        if self.playable {
            ARRIVED.store(self.len, Ordering::Release);
        }
    }
}

impl Drop for Answer {
    fn drop(&mut self) {
        COMPLETE.store(true, Ordering::Release);
    }
}

/// What has arrived of the answer, and whether that is all.
fn arrived() -> (&'static [u8], bool) {
    let (at, room) = critical_section::with(|cs| ANSWER.borrow(cs).get());
    // In this order: once it is complete, ARRIVED is final.
    let complete = COMPLETE.load(Ordering::Acquire);
    let len = ARRIVED.load(Ordering::Acquire).min(room);
    // SAFETY: these bytes are written, and stay as they are while PLAYING is set.
    let pcm = unsafe { core::slice::from_raw_parts(at as *const u8, len) };
    (pcm, complete)
}

/// A finished recording. The next one can start when this is dropped.
pub struct Recording {
    frames: &'static [u32],
    slot: usize,
}

impl Recording {
    /// Raw stereo frames; empty after [`cancel`].
    pub fn frames(&self) -> &[u32] {
        self.frames
    }

    /// The slot with the microphone.
    pub fn slot(&self) -> usize {
        self.slot
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        STATE.store(ARMED, Ordering::Release);
    }
}

/// The finished recording, if there is one.
pub fn take() -> Option<Result<Recording, Fault>> {
    if STATE.load(Ordering::Acquire) != DONE {
        return None;
    }
    let (result, (at, capacity)) =
        critical_section::with(|cs| (RESULT.borrow(cs).get(), BUFFER.borrow(cs).get()));
    Some(match result {
        Ok((len, slot)) => Ok(Recording {
            // SAFETY: `start` got this buffer for good, and the recorder keeps off it until
            // the returned value is dropped (STATE is DONE).
            frames: unsafe { core::slice::from_raw_parts(at as *const u32, len.min(capacity)) },
            slot,
        }),
        Err(fault) => {
            STATE.store(ARMED, Ordering::Release);
            Err(fault)
        }
    })
}

fn now_ms() -> u64 {
    Instant::now().duration_since_epoch().as_millis()
}

fn sleep(d: Duration) {
    CurrentThreadHandle::get().delay(d);
}

extern "C" fn run(context: *mut c_void) {
    // SAFETY: `start` passes its 'static context to this thread only.
    let r = unsafe { &mut *context.cast::<Recorder>() };
    loop {
        sleep(IDLE_POLL);
        while let Some(event) = r.poll_buttons() {
            if event == Event::TalkStart
                && STATE
                    .compare_exchange(ARMED, RECORDING, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                r.session();
            }
        }
    }
}

impl Recorder {
    fn poll_buttons(&mut self) -> Option<Event> {
        let t = now_ms();
        self.buttons.input(Button::Ok, self.pin.is_low(), t);
        if let Some(b) = &self.talkback {
            self.buttons.input(Button::Up, b.up.is_low(), t);
            self.buttons.input(Button::Down, b.down.is_low(), t);
        }
        self.buttons.poll(t)
    }

    /// One recording with everything around it: power up, record, hand over, end beep, (in a
    /// conversation: answers and more questions,) power down.
    fn session(&mut self) {
        CANCEL.store(false, Ordering::Release);
        let t = Instant::now();
        while !RADIO_STARTED.load(Ordering::Acquire) && t.elapsed() < RADIO_WAIT {
            sleep(AUDIO_POLL);
        }
        POWERED.store(true, Ordering::Release);
        USED.store(true, Ordering::Release);
        // SAFETY: `self` owns the peripherals, and these copies are gone at the end of this
        // function, before the next ones are made.
        let p = unsafe {
            Parts {
                i2c: self.parts.i2c.clone_unchecked(),
                sda: self.parts.sda.clone_unchecked(),
                scl: self.parts.scl.clone_unchecked(),
                i2s: self.parts.i2s.clone_unchecked(),
                dma: self.parts.dma.clone_unchecked(),
                mclk: self.parts.mclk.clone_unchecked(),
                bclk: self.parts.bclk.clone_unchecked(),
                ws: self.parts.ws.clone_unchecked(),
                dout: self.parts.dout.clone_unchecked(),
                din: self.parts.din.clone_unchecked(),
                rail: self.parts.rail.clone_unchecked(),
                amp: self.parts.amp.clone_unchecked(),
            }
        };
        // The same order as apps/audio: rail, I2S clocks, codec, amplifier.
        let mut power = AudioPower::on(p.rail, p.amp);
        sleep(RAIL_SETTLE);
        let (rx, tx) = audio_hal::i2s_bus(I2sParts {
            i2s: p.i2s,
            dma: p.dma,
            mclk: p.mclk,
            bclk: p.bclk,
            ws: p.ws,
            dout: p.dout,
            din: p.din,
        });
        let (rx_ring, tx_ring) = self.rings.take().expect("rings");
        let mut streams = Streams::start(rx, tx, rx_ring, tx_ring);
        let i2c = I2c::new(
            p.i2c,
            I2cConfig::default().with_frequency(Rate::from_khz(100)),
        )
        .expect("I2C config")
        .with_sda(p.sda)
        .with_scl(p.scl);
        let mut codec = Es8311::new(i2c, pins::I2C_ADDR_CODEC);
        let config = CodecConfig {
            volume: volume(),
            mic_gain: MIC_GAIN,
            ..CodecConfig::default()
        };
        match codec.init(&config) {
            Ok(()) => {
                // The rings ran unattended during the setup.
                streams.restart();
                let mut out = Playout::new();
                self.question(&mut streams, &mut power, &mut out);
                if self.talkback.is_some() {
                    self.converse(&mut streams, &mut power, &mut out, &mut codec);
                }
                let t = Instant::now();
                while !out.drained() && t.elapsed() < TAIL {
                    sleep(AUDIO_POLL);
                    drain(&mut streams, |_| {});
                    feed(&mut streams, &mut out);
                }
            }
            Err(e) => {
                error!("ES8311 init: {e:?}");
                hand_over(Err(Fault::Codec));
            }
        }

        let (rx, tx, rx_ring, tx_ring) = streams.stop();
        self.rings = Some((rx_ring, tx_ring));
        power.set_speaker(false);
        if let Err(e) = codec.power_down() {
            warn!("codec power down: {e:?}");
        }
        drop((codec, rx, tx));
        self.park_pins();
        power.off_for_sleep();
        POWERED.store(false, Ordering::Release);
    }

    /// Record a question, hand it over and start the end beep.
    fn question(&mut self, streams: &mut Streams, power: &mut AudioPower<'_>, out: &mut Playout) {
        let result = self.record(streams, power, out);
        self.led.set_low(); // on, as before
        if result.is_err() {
            streams.restart();
        }
        power.set_speaker(true);
        out.queue(match result {
            Ok(_) => beeps::STOP,
            Err(_) => beeps::ERROR,
        });
        hand_over(result);
    }

    /// Start beep, then record until OK is released, the time is up or it is cancelled.
    fn record(
        &mut self,
        streams: &mut Streams,
        power: &mut AudioPower<'_>,
        out: &mut Playout,
    ) -> Outcome {
        // SAFETY: STATE is RECORDING, so the buffer is ours until `hand_over`.
        let buffer = unsafe { &mut *self.buffer };
        let beep: u32 = beeps::RECORD.iter().map(Tone::frames).sum();
        // Drop what the mic hears until the beep has left the speaker, plus 20 ms.
        let skip = beep + TX_LATENCY_FRAMES + SAMPLE_RATE / 50;
        power.set_speaker(true);
        out.queue(beeps::RECORD);
        let mut take = Take::new(skip);
        let mut gaps = 0;
        let mut last_rx = Instant::now();
        info!("recording");
        loop {
            sleep(AUDIO_POLL);
            if drain(streams, |f| take.push(buffer, f)) > 0 {
                last_rx = Instant::now();
            } else if last_rx.elapsed() > GAP {
                // Joining Wi-Fi can keep this thread waiting for longer than the rings last,
                // and then the stream stops for good.
                gaps += 1;
                warn!("I2S stopped after {} frames, gap {gaps}", take.len());
                if gaps > MAX_GAPS {
                    return Err(Fault::Stalled);
                }
                streams.restart();
                if take.is_empty() {
                    // Still in the beep, so nobody has spoken: start over.
                    *out = Playout::new();
                    power.set_speaker(true);
                    out.queue(beeps::RECORD);
                    take = Take::new(skip);
                }
                // Otherwise go on: a short gap is better than a lost question.
                last_rx = Instant::now();
            }
            feed(streams, out);
            // Off while recording: the amplifier hisses into the microphone.
            if power.speaker_is_on() && out.drained() {
                power.set_speaker(false);
            }
            self.led
                .set_level(if (now_ms() / BLINK_MS).is_multiple_of(2) {
                    Level::High
                } else {
                    Level::Low
                });
            if CANCEL.load(Ordering::Acquire) {
                info!("recording cancelled");
                return Ok((0, 0));
            }
            let mut released = false;
            while let Some(event) = self.poll_buttons() {
                match event {
                    Event::TalkEnd => released = true,
                    // Up or Down (read here only in a conversation) cancels, as on the NOTE4.
                    Event::Up | Event::Down | Event::Back | Event::Off => cancel(),
                    Event::TalkStart | Event::Select => {}
                }
            }
            if released || take.is_full(buffer) {
                let levels = take.levels();
                info!(
                    "recorded {} ms; peaks slot0 {} slot1 {}",
                    take.len() as u64 * 1000 / u64::from(SAMPLE_RATE),
                    levels.peak[0],
                    levels.peak[1]
                );
                return Ok((take.len(), levels.mic_slot()));
            }
        }
    }

    /// After the first question of a conversation: play what the main task sends and take
    /// further questions, until [`disarm`].
    fn converse(
        &mut self,
        streams: &mut Streams,
        power: &mut AudioPower<'_>,
        out: &mut Playout,
        codec: &mut Es8311<I2c<'_, esp_hal::Blocking>>,
    ) {
        let (mut talk, mut ticker) = (Talk::default(), Ticker::default());
        let mut play: Option<Playback> = None;
        // After a stop or a stall the ring still holds old sound: the amplifier stays off
        // until `out.pushed` is past this.
        let mut mute: Option<u32> = None;
        let mut last_rx = Instant::now();
        CUE.store(0, Ordering::Release);
        SOUNDING.store(true, Ordering::Release); // the end beep
        loop {
            sleep(AUDIO_POLL);
            let state = STATE.load(Ordering::Acquire);
            if state == OFF {
                break;
            }
            if drain(streams, |_| {}) > 0 {
                last_rx = Instant::now();
            } else if last_rx.elapsed() > STALL {
                warn!("I2S stalled, starting it again");
                power.set_speaker(false);
                streams.restart();
                mute = Some(out.pushed.wrapping_add(TX_LATENCY_FRAMES));
                last_rx = Instant::now();
            }

            let situation = if PLAYING.load(Ordering::Acquire) {
                Situation::Playing
            } else if state == DONE {
                Situation::Busy
            } else {
                Situation::Idle
            };
            while let Some(event) = self.poll_buttons() {
                talk.event(event, situation);
                // On release, and only of a short press: Down is also the power key.
                if let Event::Up | Event::Down = event {
                    let v = step_volume(volume(), event == Event::Up);
                    VOLUME.store(v, Ordering::Release);
                    info!("volume {v} %");
                    if let Err(e) = codec.set_volume(v) {
                        warn!("volume: {e:?}");
                    }
                    // An answer is heard at the new volume anyway.
                    if situation != Situation::Playing {
                        out.queue(beeps::TICK);
                    }
                }
            }
            if talk.level(self.buttons.is_down(Button::Ok), situation) {
                info!("answer stopped");
                power.set_speaker(false);
                mute = Some(out.pushed.wrapping_add(TX_LATENCY_FRAMES));
                play = None;
                CUE.store(0, Ordering::Release);
                PLAYING.store(false, Ordering::Release);
            }
            if talk.wanted()
                && STATE
                    .compare_exchange(ARMED, RECORDING, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                CANCEL.store(false, Ordering::Release);
                CUE.store(0, Ordering::Release);
                talk.started();
                // The start beep must be the next sound: the recording skips its length.
                *out = Playout::new();
                mute = None;
                self.question(streams, power, out);
                last_rx = Instant::now();
                continue;
            }

            if ticker.poll(situation == Situation::Busy, now_ms()) {
                out.queue(beeps::WAIT);
            }
            let playing = PLAYING.load(Ordering::Acquire);
            if !playing && CUE.load(Ordering::Acquire) != 0 {
                // Before the cue is taken, so that `quiet` never sees neither.
                SOUNDING.store(true, Ordering::Release);
                match CUE.swap(0, Ordering::AcqRel) {
                    c if c == Cue::Error as u8 => out.queue(beeps::ERROR),
                    c if c == Cue::Unknown as u8 => out.queue(beeps::UNKNOWN),
                    c if c == Cue::NoSpeech as u8 => out.queue(beeps::NO_SPEECH),
                    _ => {}
                }
            }
            if playing {
                let player = play.get_or_insert_default();
                let (pcm, complete) = arrived();
                let mut ended = false;
                feed_with(streams, out, || {
                    player.next(pcm, complete).unwrap_or_else(|| {
                        ended = true;
                        0
                    })
                });
                if ended {
                    info!("played {} B, {} gaps", player.position(), player.gaps());
                    play = None;
                    SOUNDING.store(true, Ordering::Release);
                    PLAYING.store(false, Ordering::Release);
                }
            } else {
                feed(streams, out);
            }

            let sounding = playing || !out.drained();
            SOUNDING.store(sounding, Ordering::Release);
            if mute.is_some_and(|until| out.pushed.wrapping_sub(until).cast_signed() > 0) {
                mute = None;
            }
            let on = sounding && mute.is_none();
            if on != power.speaker_is_on() {
                power.set_speaker(on);
            }
        }
        PLAYING.store(false, Ordering::Release);
    }

    /// The codec is about to lose its supply: leave its bus lines low or floating, or they
    /// would feed it through its inputs.
    fn park_pins(&mut self) {
        let low = OutputConfig::default();
        let float = InputConfig::default();
        let p = &mut self.parts;
        let _ = Output::new(p.mclk.reborrow(), Level::Low, low);
        let _ = Output::new(p.bclk.reborrow(), Level::Low, low);
        let _ = Output::new(p.ws.reborrow(), Level::Low, low);
        let _ = Output::new(p.dout.reborrow(), Level::Low, low);
        let _ = Input::new(p.din.reborrow(), float);
        let _ = Input::new(p.sda.reborrow(), float);
        let _ = Input::new(p.scl.reborrow(), float);
    }
}

/// Give the recording to the main task.
fn hand_over(result: Outcome) {
    critical_section::with(|cs| RESULT.borrow(cs).set(result));
    STATE.store(DONE, Ordering::Release);
}

/// Empty the RX ring. Returns the bytes received.
fn drain(streams: &mut Streams, mut each: impl FnMut([u8; FRAME_BYTES])) -> usize {
    let mut scratch = [0u8; 256];
    let mut got = 0;
    loop {
        match streams.pop_frames(&mut scratch, &mut each) {
            0 => return got,
            n => got += n,
        }
    }
}

/// Fill the TX ring with beeps or silence. TX makes the clocks, so it must never run dry.
fn feed(streams: &mut Streams, out: &mut Playout) {
    feed_with(streams, out, || 0);
}

/// The same with something to play when no beep does.
fn feed_with(streams: &mut Streams, out: &mut Playout, mut other: impl FnMut() -> i16) {
    while streams.tx().push_with(|buf| {
        let usable = buf.len() - buf.len() % FRAME_BYTES;
        for f in buf[..usable].chunks_exact_mut(FRAME_BYTES) {
            let s = out.next_tone().unwrap_or_else(&mut other);
            out.pushed = out.pushed.wrapping_add(1);
            if s != 0 {
                out.last_sound = out.pushed;
            }
            f.copy_from_slice(&frame(s, s));
        }
        usable
    }) > 0
    {}
}

//! Push-to-talk: the recorder thread (docs/INTERACTIVE.md, "Push-to-talk").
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

use core::cell::Cell;
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use critical_section::Mutex;
use embassy_time::Timer;
use es8311::{Config as CodecConfig, Es8311, MicGain};
use esp_hal::{
    dma::{DmaRxStreamBuf, DmaTxStreamBuf},
    dma_rx_stream_buffer, dma_tx_stream_buffer,
    gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull},
    i2c::master::{Config as I2cConfig, I2c},
    peripherals::{
        DMA_CH0, GPIO0, GPIO3, GPIO14, GPIO15, GPIO16, GPIO38, GPIO42, GPIO45, GPIO46, GPIO47,
        GPIO48, I2C0, I2S0,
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
use zectrix_net::report::Recorder as Activity;
use zectrix_screen::{Button, ButtonConfig, Buttons, Event};
use zectrix_voice::Take;

use crate::input::now_ms;

/// Not listening to OK (before [`start`], in the lab, on the way to sleep).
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
/// Longest wait for the radio's calibration before the audio rail goes on.
const RADIO_WAIT: Duration = Duration::from_millis(1_000);
/// Longest wait for the end beep to leave the speaker.
const TAIL: Duration = Duration::from_millis(1_500);
/// As in `apps/audio`, where both were tried on the NOTE4.
const VOLUME: u8 = 70;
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
    ok: Buttons,
}

/// Where the recording buffer is, for [`take`].
static BUFFER: Mutex<Cell<(usize, usize)>> = Mutex::new(Cell::new((0, 0)));

/// Start the recorder. Call once, after `esp_rtos::start`. With `woke_by_ok`, an OK that is
/// still down counts as held since the chip woke; otherwise it must be released first.
/// Without `listen` the thread runs but never records, until [`arm`].
pub fn start(parts: Parts, buffer: &'static mut [u32], woke_by_ok: bool, listen: bool) {
    // SAFETY: see `Recorder::pin`; the main task drives the LED only at start and at sleep.
    let (pin, led) = unsafe { (GPIO0::steal(), GPIO3::steal()) };
    let pin = Input::new(pin, InputConfig::default().with_pull(Pull::Up));
    let mut ok = Buttons::new(ButtonConfig::default());
    if pin.is_low() {
        if woke_by_ok {
            ok.input(Button::Ok, true, 0);
        } else {
            ok.ignore_until_release(Button::Ok, now_ms());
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
        ok,
    });
    if listen {
        STATE.store(ARMED, Ordering::Release);
    }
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

fn sleep(d: Duration) {
    CurrentThreadHandle::get().delay(d);
}

extern "C" fn run(context: *mut c_void) {
    // SAFETY: `start` passes its 'static context to this thread only.
    let r = unsafe { &mut *context.cast::<Recorder>() };
    loop {
        sleep(IDLE_POLL);
        while let Some(event) = r.poll_ok() {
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
    fn poll_ok(&mut self) -> Option<Event> {
        let t = now_ms();
        self.ok.input(Button::Ok, self.pin.is_low(), t);
        self.ok.poll(t)
    }

    /// One recording with everything around it: power up, record, hand over, end beep,
    /// power down.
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
            volume: VOLUME,
            mic_gain: MIC_GAIN,
            ..CodecConfig::default()
        };
        match codec.init(&config) {
            Ok(()) => {
                // The rings ran unattended during the setup.
                streams.restart();
                let mut out = Playout::new();
                let result = self.record(&mut streams, &mut power, &mut out);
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
        let mut early_stalls = 0;
        let mut last_rx = Instant::now();
        info!("recording");
        loop {
            sleep(AUDIO_POLL);
            if drain(streams, |f| take.push(buffer, f)) > 0 {
                last_rx = Instant::now();
            } else if last_rx.elapsed() > STALL {
                error!("I2S stalled after {} frames", take.len());
                early_stalls += 1;
                if !take.is_empty() || early_stalls > 3 {
                    return Err(Fault::Stalled);
                }
                // Still in the beep, so nobody has spoken: start over. The radio's
                // calibration after a wake can hold everything up for this long.
                streams.restart();
                *out = Playout::new();
                power.set_speaker(true);
                out.queue(beeps::RECORD);
                take = Take::new(skip);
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
            while let Some(event) = self.poll_ok() {
                released |= event == Event::TalkEnd;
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
    while streams.tx().push_with(|buf| {
        let usable = buf.len() - buf.len() % FRAME_BYTES;
        for f in buf[..usable].chunks_exact_mut(FRAME_BYTES) {
            let s = out.next_tone().unwrap_or(0);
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

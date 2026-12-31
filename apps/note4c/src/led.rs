//! Drives the LED while the main task waits ([`Signal`]). TLS holds the executor for
//! moments, so a blink may be late.

use core::sync::atomic::{AtomicU8, Ordering};

use embassy_executor::Spawner;
use embassy_time::{Instant, Timer};
use esp_hal::{
    gpio::{Level, Output, OutputConfig},
    peripherals::GPIO3,
};
use zectrix_board::led::Signal;

static SIGNAL: AtomicU8 = AtomicU8::new(Signal::Awake as u8);
const POLL_MS: u64 = 20;

/// Show `signal` from now on. [`Signal::Awake`] is on at once, because a panel refresh, which
/// holds the executor, may follow.
pub fn show(signal: Signal) {
    SIGNAL.store(signal as u8, Ordering::Release);
    if signal == Signal::Awake {
        set(true);
    }
}

/// Active low.
fn set(lit: bool) {
    // SAFETY: a plain register write. The main task owns the pin and sets it only at start,
    // at sleep, and to report a dead codec, with nothing else to show.
    let pin = unsafe { GPIO3::steal() };
    let level = if lit { Level::Low } else { Level::High };
    let _ = Output::new(pin, level, OutputConfig::default());
}

pub fn start(spawner: Spawner) {
    if let Ok(task) = run() {
        spawner.spawn(task);
    }
}

#[embassy_executor::task]
async fn run() {
    let mut last = None;
    loop {
        Timer::after_millis(POLL_MS).await;
        let signal = Signal::from_u8(SIGNAL.load(Ordering::Acquire));
        // Recording blinks by itself; an answer that plays is not waited for any more.
        #[cfg(voice_server)]
        let signal = if zectrix_voice::recorder::recording() {
            last = None;
            continue;
        } else if signal == Signal::Waiting && zectrix_voice::recorder::playing() {
            Signal::Awake
        } else {
            signal
        };
        let lit = signal.lit(Instant::now().as_millis());
        // Awake is left alone once shown, so that the main task can blink an error.
        if last != Some((signal, lit)) {
            set(lit);
            last = Some((signal, lit));
        }
    }
}

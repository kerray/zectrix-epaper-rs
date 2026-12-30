//! Push-to-talk without the hardware (`docs/INTERACTIVE.md`, "Push-to-talk"):
//!
//! * [`take`]: one recording: drops the start beep, stops at 30 s, finds the microphone
//!   slot, says whether it is long enough to send.
//! * [`body`]: the recording as base64 text, encoded while it is sent.
//! * [`flow`]: how long each part of the request may take, and what to do when it fails.
//!   A question is never sent twice: it may have added a calendar event.
//! * [`reply`], [`playback`], [`talk`]: for a spoken answer (`docs/VOICE_ONLY.md`): what the
//!   response means, playing it while it arrives, the buttons and the volume.
//!
//! The `hal` feature adds the ESP32-S3 parts: `recorder` (the audio thread) and `upload`.

#![cfg_attr(not(test), no_std)]

pub mod body;
pub mod flow;
pub mod playback;
pub mod reply;
pub mod take;
pub mod talk;

#[cfg(feature = "hal")]
pub mod recorder;
#[cfg(feature = "hal")]
pub mod upload;

pub use body::Base64Pcm;
pub use flow::{Next, Stage, Watchdog, after_failure, status_message};
pub use reply::Reply;
pub use take::{MAX_FRAMES, MIN_FRAMES, Take};

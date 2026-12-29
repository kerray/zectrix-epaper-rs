//! Push-to-talk without the hardware (`docs/INTERACTIVE.md`, "Push-to-talk"):
//!
//! * [`take`]: one recording: drops the start beep, stops at 30 s, finds the microphone
//!   slot, says whether it is long enough to send.
//! * [`body`]: the recording as base64 text, encoded while it is sent.
//! * [`flow`]: how long each part of the request may take, and what to do when it fails.
//!   A question is never sent twice: it may have added a calendar event.
//!
//! The recorder thread, the codec and the screens are in `apps/note4`.

#![cfg_attr(not(test), no_std)]

pub mod body;
pub mod flow;
pub mod take;

pub use body::Base64Pcm;
pub use flow::{Next, Stage, Watchdog, after_failure, status_message};
pub use take::{MAX_FRAMES, MIN_FRAMES, Take};

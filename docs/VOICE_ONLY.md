# Voice without the screen (NOTE4C)

Hold OK, speak after the beep, release: the answer comes from the speaker. The four-colour
panel needs 10–25 s for a refresh, so it is not used at all. The frame client
([FRAME_PROTOCOL.md](FRAME_PROTOCOL.md)) works as before.

Built into `apps/note4c` when `VOICE_URL` is set (README, "Configuration"). Tried on a
NOTE4C: questions, spoken answers and follow-up questions work. The recorder and the upload
are the ones that run on the NOTE4 ([INTERACTIVE.md](INTERACTIVE.md), "Push-to-talk").

If a question never arrives, try another place first: next to a computer the Wi-Fi was found
to lose most of its packets, or to see no access point at all, even with a strong signal.

## Buttons

| When | Button | What happens |
| --- | --- | --- |
| Asleep | OK, short | fetches and redraws the frame, as before |
| Asleep | OK, held > 0.4 s | wakes and records; Wi-Fi joins meanwhile. No frame is fetched |
| Recording | OK released, or 30 s passed | the question is sent |
| Recording | Up or Down | cancels; nothing is sent (also when shorter than 0.5 s) |
| Answer plays | OK | stops it at once; kept held, it starts a new question |
| Answer plays, or waiting | Up / Down, short | volume ±10 %, from 30 to 90 % (first 70 %); kept through deep sleep |
| 20 s after the last sound | OK, held | another question, without waking and joining again |
| 20 s after the last sound | OK, short | nothing |

Down is also the power key. It changes the volume only on release of a press under 1 s, so
holding it does nothing here, and the power latch is never touched.

**No beep means not listening:** while a question is on its way, and in every wake that fetches
a frame (timer, OK short, reset), including its 10–25 s refresh. A refresh is never aborted.
If OK is still held when the device goes to sleep after it, it wakes again at once and
records then.

## Sounds

| Sound | Meaning |
| --- | --- |
| one high note | speak now |
| two low notes | recording ended |
| quiet tick every 3 s | the question is on its way or the server works on it |
| falling buzz | nothing was done: no Wi-Fi, server not reached, or it refused (400, 401, 413, 415, 429, 503, …) |
| falling buzz, twice | unknown: the connection was lost or timed out after sending, or the answer was cut or damaged. It may have been done |
| two notes and a higher one | no speech: the server handled the question but could not make speech. It does not say that something was done, or that the question was understood |

The green LED tells the same silently (every wake, also without a question):

| LED | Meaning |
| --- | --- |
| slow, even blinking | looking for Wi-Fi |
| fast blinking | recording |
| two short flashes, pause | waiting for the answer |
| on | awake: an answer plays, a frame is fetched or drawn, or ready for another question |

If the codec does not answer there is no sound; the LED then blinks fast for a second.

## The refresh plan

A question does not change when the frame is refreshed next, nor the ETag or the failure
counters. Before every sleep the frame client stores the planned time as a count of the RTC
timer, which runs through deep sleep. After a question the device sleeps for the rest
(`zectrix_board::schedule`, host-tested). If the time has passed meanwhile, it sleeps 2 s
and the timer wake after that does the normal refresh, with the ETag.

## Protocol

```
POST <path and query of VOICE_URL> HTTP/1.0
Authorization: Bearer <VOICE_KEY>          (only when VOICE_KEY is set)
Content-Type: text/plain
X-Net: …                                    (INTERACTIVE.md, "Device report")
X-Battery-mV: 3912                          (absent without a reading)
```

`VOICE_URL` is for example `https://frames.example.com/voice?device=note4c&reply=audio`. The
body is the same as on the NOTE4: base64 of mono PCM16 LE at 16 kHz, at most 30 s
([INTERACTIVE.md](INTERACTIVE.md#voice-request)). `FRAME_KEY` is never sent here.

| Status | Body | Device |
| --- | --- | --- |
| `200` | `application/octet-stream`: raw mono PCM16 LE at 16 kHz, no header. `Content-Length` required: even, 2 to 1,280,000 bytes (40 s) | plays it |
| `204` | none | "no speech" sound |
| 3xx, 4xx, `503` | ignored | buzz; the server must not have done anything |
| anything else | ignored | buzz twice |

Something that was not understood is best answered with `200` and a spoken sentence. The
device waits 90 s for the answer. It repeats a request (three tries) only while no byte of it
has left.

## How it works

- The audio thread (`zectrix_voice::recorder`) runs above the main task and below Wi-Fi. It
  owns the codec, the I2S rings and all three buttons, so TLS may block the main task without a
  gap in the sound or a missed press.
- The answer goes to PSRAM and plays once 0.5 s of it is there. If it runs dry, the sound
  fades out and goes on in the same place after another 0.5 s (`playback`). The log line
  `played … B, … gaps` says how often.
- The audio rail is switched on after the radio's calibration, and stays on until the 20 s are
  over; the amplifier is on only while something sounds. Amplifier, codec and rail are off
  before deep sleep, and the panic handler cuts them. The battery is read after Wi-Fi.
- If Wi-Fi cannot be joined, the recording ends, the buzz sounds and the device sleeps: Wi-Fi
  can be started once per wake.

## Memory

- **PSRAM** (not part of the heap): recording 1,920,000 B, answer 1,280,000 B, TCP send buffer
  32 KB.
- **Internal RAM:** 16 KB DMA rings, and a heap of 188 KB instead of 176 KB, which includes the
  thread's 8 KB stack. About 63 KB are left for the main stack (99 KB without voice; the
  NOTE4 app runs with 45 KB and the same heap). The least free heap during the join is `m…` in
  `X-Net`.
